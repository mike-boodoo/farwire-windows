//! Code that changes in place: a running plugin swaps to each newer signed
//! WebAssembly module the feature server publishes, without a reinstall.
use farwire::feature::{self, Endpoint, FeatureKind, FeatureSpec, FeatureState, ServerOptions};
use farwire::module::{generate_signing_key, ModuleBundle};
use farwire_plugin::feature::{module_link, run_poller, FeatureInsert};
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

/// An ABI-1 module whose `fx_process` runs `body` over every sample (an f32 on the stack).
fn wat_module(body: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module
          (memory (export "memory") 3)
          (func (export "fx_abi_version") (result i32) i32.const 1)
          (func (export "fx_init") (param f32 i32) (result i32) i32.const 0)
          (func (export "fx_buffer") (param i32) (result i32)
            (i32.add (i32.const 1024) (i32.mul (local.get 0) (i32.const 65536))))
          (func (export "fx_set_param") (param i32 f32))
          (func $fx (param f32) (result f32) local.get 0 {body})
          (func (export "fx_process") (param $n i32) (local $i i32) (local $a i32)
            (loop $l
              (if (i32.lt_u (local.get $i) (local.get $n)) (then
                (local.set $a (i32.add (i32.const 1024) (i32.shl (local.get $i) (i32.const 2))))
                (f32.store (local.get $a) (call $fx (f32.load (local.get $a))))
                (local.set $a (i32.add (local.get $a) (i32.const 65536)))
                (f32.store (local.get $a) (call $fx (f32.load (local.get $a))))
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br $l))))))"#
    ))
    .unwrap()
}

struct Rig {
    fx: FeatureInsert,
    shared: Arc<Shared>,
    block: u64,
    rt_allocs: usize,
}

impl Rig {
    /// One block of a 0.3 tone; returns (input, output) of the left channel.
    fn block(&mut self) -> (Vec<f32>, Vec<f32>) {
        let input: Vec<f32> = (0..BLOCK).map(|k| 0.3 * ((self.block * BLOCK as u64 + k as u64) as f32 * 0.05).sin()).collect();
        let (mut l, mut r) = (input.clone(), input.clone());
        let before = allocs();
        self.fx.process(&mut [&mut l[..], &mut r[..]], &self.shared.feature);
        self.rt_allocs += allocs() - before;
        self.block += 1;
        (input, l)
    }

    /// Plays blocks, about in real time, until the output is `want(input)` for a whole block.
    fn until(&mut self, what: &str, want: impl Fn(f32) -> f32) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (i, o) = self.block();
            if i.iter().zip(&o).all(|(x, y)| *y == want(*x)) {
                return;
            }
            assert!(Instant::now() < deadline, "never heard {what}; status: {}", self.shared.feature_status.lock());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn status_has(&self, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.shared.feature_status.lock().contains(what) {
            assert!(Instant::now() < deadline, "status never said `{what}`: {}", self.shared.feature_status.lock());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn a_published_module_changes_the_running_plugins_code_in_place() {
    let (secret, public) = generate_signing_key();
    let (stranger, _) = generate_signing_key();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = FeatureState::new(FeatureSpec { kind: FeatureKind::Module, ..FeatureSpec::default() });
    let s = state.clone();
    std::thread::spawn(move || feature::serve(listener, s, ServerOptions::new("w")));
    let ci = Endpoint::new(addr.clone()).with_token("w");
    let publish = |b: &ModuleBundle| feature::publish_module(&ci, b, Duration::from_secs(5)).unwrap();

    // The plugin: started once, never reinstalled.
    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { feature_server: addr, ..Config::default() }));
    let (loader, side) = module_link(public, RATE, BLOCK);
    let stop = Arc::new(AtomicBool::new(false));
    let (sh, cf, st) = (shared.clone(), config.clone(), stop.clone());
    let poller = std::thread::spawn(move || run_poller(sh, cf, st, Some(loader)));
    let mut rig = Rig { fx: FeatureInsert::new(RATE).with_modules(side), shared: shared.clone(), block: 0, rt_allocs: 0 };

    // No module published yet: dry.
    rig.status_has("no module yet");
    rig.until("dry audio", |x| x);

    // CI publishes v1: half volume.
    publish(&ModuleBundle::sign(&secret, "fx", 1, wat_module("f32.const 0.5 f32.mul")).unwrap());
    rig.until("v1 (x * 0.5)", |x| x * 0.5);
    rig.status_has("module fx v1 (signed)");

    // A push changes the code, not a setting: v2 folds the wave. Crossfades, no reinstall.
    publish(&ModuleBundle::sign(&secret, "fx", 2, wat_module("f32.abs f32.const -1 f32.mul")).unwrap());
    rig.until("v2 (-|x|)", |x| -x.abs());
    rig.status_has("module fx v2 (signed)");
    assert_eq!(shared.feature.module_running.load(Ordering::Relaxed), 2);

    // Someone without the signing key publishes v3: the plugin refuses it and keeps v2.
    publish(&ModuleBundle::sign(&stranger, "fx", 3, wat_module("f32.const 8 f32.mul")).unwrap());
    rig.status_has("v3 not used");
    assert!(shared.feature_status.lock().contains("signature"), "{}", shared.feature_status.lock());
    for _ in 0..20 {
        let (i, o) = rig.block();
        assert!(i.iter().zip(&o).all(|(x, y)| *y == -x.abs()), "still v2");
    }

    // Turned off remotely: back to exactly dry.
    state.apply("feature = none").unwrap();
    rig.until("dry after feature=none", |x| x);
    assert_eq!(rig.fx.module_amount(), 0.0);

    // ...and on again: v2 comes back without downloading anything.
    state.apply("feature = module").unwrap();
    rig.until("v2 again", |x| -x.abs());

    assert_eq!(rig.rt_allocs, 0, "modules, swaps and fades must not allocate on the audio thread");

    // v4 crashes on loud input (fine on the silent warm-up): switched off, track plays dry.
    publish(&ModuleBundle::sign(&secret, "fx", 4, wat_module("(if (f32.gt (local.get 0) (f32.const 0.1)) (then unreachable))")).unwrap());
    rig.until("dry after v4 crashed", |x| x);
    rig.status_has("module fx v4 stopped");
    assert_eq!(shared.feature.module_faulted.load(Ordering::Relaxed), 4);

    // v5 fixes it.
    publish(&ModuleBundle::sign(&secret, "fx", 5, wat_module("f32.const 0.25 f32.mul")).unwrap());
    rig.until("v5 (x * 0.25)", |x| x * 0.25);
    rig.status_has("module fx v5 (signed)");

    stop.store(true, Ordering::Relaxed);
    poller.join().unwrap();
}

#[test]
fn a_module_that_never_returns_cannot_freeze_the_audio() {
    let (secret, public) = generate_signing_key();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = FeatureState::new(FeatureSpec { kind: FeatureKind::Module, ..FeatureSpec::default() });
    let s = state.clone();
    std::thread::spawn(move || feature::serve(listener, s, ServerOptions::new("w")));
    let ci = Endpoint::new(addr.clone()).with_token("w");
    // Loops forever, but only on loud input, so it passes the warm-up.
    let spin = wat_module("(if (f32.gt (local.get 0) (f32.const 0.1)) (then (loop $l (br $l))))");
    feature::publish_module(&ci, &ModuleBundle::sign(&secret, "spin", 1, spin).unwrap(), Duration::from_secs(5)).unwrap();

    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { feature_server: addr, ..Config::default() }));
    let (loader, side) = module_link(public, RATE, BLOCK);
    let stop = Arc::new(AtomicBool::new(false));
    let (sh, cf, st) = (shared.clone(), config.clone(), stop.clone());
    let poller = std::thread::spawn(move || run_poller(sh, cf, st, Some(loader)));
    let mut rig = Rig { fx: FeatureInsert::new(RATE).with_modules(side), shared: shared.clone(), block: 0, rt_allocs: 0 };

    rig.status_has("module spin v1");
    let mut worst = Duration::ZERO;
    let deadline = Instant::now() + Duration::from_secs(10);
    while shared.feature.module_faulted.load(Ordering::Relaxed) != 1 {
        let t = Instant::now();
        rig.block();
        worst = worst.max(t.elapsed());
        assert!(Instant::now() < deadline, "the module was never stopped");
    }
    // A 256-frame block lasts 5.3 ms. The fuel limit stops the module well within
    // a second even in a debug build; in release it's a few milliseconds.
    assert!(worst < Duration::from_secs(1), "a block took {worst:?}");
    rig.until("dry after the runaway module was stopped", |x| x);
    rig.status_has("stopped");

    stop.store(true, Ordering::Relaxed);
    poller.join().unwrap();
}
