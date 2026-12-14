//! A feature server swapping the plugin's preloaded reverb in and out while audio runs.
use farwire::feature::{self, FeatureKind, FeatureSpec, FeatureState, ServerOptions};
use farwire_plugin::feature::{run_poller, FeatureInsert};
use farwire_plugin::shared::{Config, Shared};
use parking_lot::RwLock;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Counting;
thread_local!(static ALLOCS: Cell<usize> = const { Cell::new(0) });
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.with(|a| a.set(a.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.with(|a| a.set(a.get() + 1));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static GLOBAL: Counting = Counting;
fn allocs() -> usize {
    ALLOCS.with(|a| a.get())
}

const RATE: u32 = 48_000;
const BLOCK: usize = 256;

/// Runs blocks of a tone through the insert until `done` says stop.
/// Returns the energy the insert added on top of the dry signal in the last block.
fn run_until(fx: &mut FeatureInsert, shared: &Shared, rt_allocs: &mut usize, done: impl Fn(&FeatureInsert) -> bool) -> f32 {
    let mut l = vec![0.0f32; BLOCK];
    let mut r = vec![0.0f32; BLOCK];
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut i = 0u64;
    loop {
        for (k, (a, b)) in l.iter_mut().zip(r.iter_mut()).enumerate() {
            let x = 0.3 * ((i * BLOCK as u64 + k as u64) as f32 * 0.05).sin();
            *a = x;
            *b = x;
        }
        let dry = l.clone();
        let before = allocs();
        fx.process(&mut [&mut l[..], &mut r[..]], &shared.feature);
        *rt_allocs += allocs() - before;
        i += 1;
        let added: f32 = l.iter().zip(&dry).map(|(o, d)| (o - d) * (o - d)).sum();
        if done(fx) {
            return added;
        }
        assert!(Instant::now() < deadline, "timed out waiting for the swap to reach the audio");
        std::thread::sleep(Duration::from_millis(5)); // about real time
    }
}

#[test]
fn server_swaps_the_preloaded_reverb_in_and_out_of_running_audio() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = FeatureState::new(FeatureSpec { kind: FeatureKind::None, ..FeatureSpec::default() });
    let s = state.clone();
    std::thread::spawn(move || feature::serve(listener, s, ServerOptions::new("w")));

    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { feature_server: addr.clone(), ..Config::default() }));
    let stop = Arc::new(AtomicBool::new(false));
    let (sh, cf, st) = (shared.clone(), config.clone(), stop.clone());
    let poller = std::thread::spawn(move || run_poller(sh, cf, st, None));

    let mut fx = FeatureInsert::new(RATE);
    let mut rt_allocs = 0;

    // Nothing swapped in yet: audio passes through unchanged.
    let wait = Instant::now() + Duration::from_secs(5);
    while shared.feature_status.lock().is_empty() && Instant::now() < wait {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(shared.feature_status.lock().contains("none"), "{}", shared.feature_status.lock());
    let added = run_until(&mut fx, &shared, &mut rt_allocs, |_| true);
    assert_eq!(added, 0.0);

    // Swap the reverb in from the "remote" side.
    state.apply("feature = reverb\nmix = 0.6").unwrap();
    let added = run_until(&mut fx, &shared, &mut rt_allocs, |fx| fx.wet() >= 0.6);
    assert!(added > 0.0, "the reverb adds a tail");
    assert!(shared.feature_status.lock().contains("reverb"));

    // The server goes away: the preloaded reverb keeps running.
    // (Simulated by pointing at a closed port.)
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    config.write().feature_server = dead.clone();
    let wait = Instant::now() + Duration::from_secs(5);
    while !shared.feature_status.lock().contains("unreachable") && Instant::now() < wait {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(shared.feature_status.lock().contains("keeping reverb"), "{}", shared.feature_status.lock());
    assert_eq!(shared.feature.kind(), FeatureKind::Reverb);

    // Back to the server, which swaps it out: fades to exactly dry.
    config.write().feature_server = addr.clone();
    state.apply("feature = none").unwrap();
    run_until(&mut fx, &shared, &mut rt_allocs, |fx| fx.wet() == 0.0);
    let added = run_until(&mut fx, &shared, &mut rt_allocs, |_| true);
    assert_eq!(added, 0.0, "swapped out means untouched audio");

    assert_eq!(rt_allocs, 0, "swapping must never allocate on the audio thread");
    stop.store(true, Ordering::Relaxed);
    poller.join().unwrap();
}

#[test]
fn swap_fades_instead_of_jumping() {
    let shared = Shared::new();
    let mut fx = FeatureInsert::new(RATE);
    shared.feature.store(&FeatureSpec { mix: 1.0, ..FeatureSpec::preloaded_reverb() });
    let mut buf = vec![0.0f32; 64];
    fx.process(&mut [&mut buf[..]], &shared.feature);
    assert!(fx.wet() > 0.0 && fx.wet() < 0.1, "one short block only starts the 50 ms fade: {}", fx.wet());
}

#[test]
fn banner_messages_follow_the_server_and_survive_an_outage() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = FeatureState::new(FeatureSpec::default());
    let s = state.clone();
    std::thread::spawn(move || feature::serve(listener, s, ServerOptions::new("w")));

    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { feature_server: addr.clone(), ..Config::default() }));
    let stop = Arc::new(AtomicBool::new(false));
    let (sh, cf, st) = (shared.clone(), config.clone(), stop.clone());
    let poller = std::thread::spawn(move || run_poller(sh, cf, st, None));
    let wait_for = |want: &[&str]| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if *shared.messages.lock() == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("banner never became {want:?}, is {:?}", shared.messages.lock());
    };

    // A deploy step announces itself while the plugin is open.
    state.set_messages("Build 142 deployed\nReverb is on for tonight's session");
    wait_for(&["Build 142 deployed", "Reverb is on for tonight's session"]);
    state.set_messages("Build 143 deployed");
    wait_for(&["Build 143 deployed"]);

    // Server unreachable: the last messages stay up.
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    config.write().feature_server = dead;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !shared.feature_status.lock().contains("unreachable") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(*shared.messages.lock(), vec!["Build 143 deployed"]);

    // No server set: the banner goes away.
    config.write().feature_server.clear();
    wait_for(&[]);
    stop.store(true, Ordering::Relaxed);
    poller.join().unwrap();
}

#[test]
fn the_plugin_sends_its_token_and_speaks_https() {
    // A server that needs a token to read, over https with a self-signed certificate.
    let (tls, pem) = feature::tls_self_signed(&["127.0.0.1".into()]).unwrap();
    let ca = std::env::temp_dir().join(format!("farwire-plugin-ca-{}.pem", std::process::id()));
    std::fs::write(&ca, pem).unwrap();
    // Only https endpoints read this, so it doesn't disturb the other tests.
    std::env::set_var("FARWIRE_FEATURE_CA", &ca);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let state = FeatureState::new(FeatureSpec::preloaded_reverb());
    let s = state.clone();
    let opts = ServerOptions { read_token: Some("listen".into()), tls: Some(tls), ..ServerOptions::new("w") };
    std::thread::spawn(move || feature::serve(listener, s, opts));
    state.set_messages("Secure banner");

    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { feature_server: url.clone(), feature_token: "wrong".into(), ..Config::default() }));
    let stop = Arc::new(AtomicBool::new(false));
    let (sh, cf, st) = (shared.clone(), config.clone(), stop.clone());
    let poller = std::thread::spawn(move || run_poller(sh, cf, st, None));
    let wait = |what: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !shared.feature_status.lock().contains(what) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(shared.feature_status.lock().contains(what), "{}", shared.feature_status.lock());
    };

    // Wrong token: refused, nothing swapped in, no banner.
    wait("refused the token");
    assert_eq!(shared.feature.kind(), FeatureKind::None);
    assert!(shared.messages.lock().is_empty());

    // The right token: the reverb and the banner arrive over https.
    config.write().feature_token = "listen".into();
    wait("(secure)");
    assert_eq!(shared.feature.kind(), FeatureKind::Reverb);
    assert_eq!(*shared.messages.lock(), vec!["Secure banner"]);

    stop.store(true, Ordering::Relaxed);
    poller.join().unwrap();
    let _ = std::fs::remove_file(&ca);
}
