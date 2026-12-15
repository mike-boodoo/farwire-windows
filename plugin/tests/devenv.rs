//! The development environment the plugin starts in the DAW: a local relay, the
//! virtual mixer on localhost, and a virtual DAW in the same session as your instances.

use farwire::crdt::Identity;
use farwire_plugin::host::Running;
use farwire_plugin::shared::{Config, Mode, Shared};
use parking_lot::RwLock;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An instance as a DAW starts it from a fresh project: no relay, no session.
fn fresh_instance(name: &str, mode: Mode) -> (Arc<Shared>, Arc<RwLock<Config>>, Running) {
    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { display_name: name.into(), ..Config::default() }));
    let running = Running::start(shared.clone(), config.clone(), Box::new(move || mode), Identity::generate(), 48_000, 256).expect("network thread");
    (shared, config, running)
}

fn http_get(url: &str, path: &str) -> String {
    let addr = url.trim_start_matches("http://").trim_end_matches('/');
    let mut s = std::net::TcpStream::connect(addr).expect("virtual mixer is listening");
    write!(s, "GET {path} HTTP/1.0\r\nHost: {addr}\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn a_fresh_instance_lands_in_the_dev_session_with_a_virtual_daw() {
    let dev = farwire_plugin::devenv::get().expect("the dev environment starts");
    assert!(dev.url.starts_with("http://127.0.0.1:"));

    let (a, a_cfg, _a_run) = fresh_instance("Ana", Mode::Send);
    let (b, _b_cfg, _b_run) = fresh_instance("Ana", Mode::ReceiveMidi);
    dev.register(&a, &a_cfg, false);
    dev.register(&b, &_b_cfg, false);

    wait("Ana is in the dev session on the local relay, with the virtual DAW", 30, || {
        let snap = a.snapshot.lock();
        snap.room.as_ref().map_or(false, |r| {
            r.is_member && r.name == farwire_plugin::devenv::SESSION_NAME && r.members.iter().any(|m| m.name == "Virtual producer")
        })
    });
    assert!(dev.is_local(&a_cfg.read().relay), "the session is on the local relay");

    wait("the second instance joined the same session", 20, || {
        let (sa, sb) = (a.snapshot.lock(), b.snapshot.lock());
        matches!((&sa.room, &sb.room), (Some(x), Some(y)) if y.is_member && x.short_id == y.short_id)
    });

    // The virtual DAW's audio receiver follows Ana's channel once she has one.
    a.send(farwire_plugin::shared::Cmd::NewOwnChannel);
    let daw = dev.virtual_daw().expect("a virtual DAW");
    wait("the virtual DAW plays Ana's channel", 20, || {
        daw.mixer.lock().tracks.iter().flat_map(|t| t.plugins.iter()).any(|p| p.params.mode() == Mode::Receive && p.config.read().receive_in_room().is_some())
    });

    let page = http_get(&dev.url, "/");
    assert!(page.starts_with("HTTP/1.") && page.contains("200"), "the mixer page is served");
    let state = http_get(&dev.url, "/api/state");
    assert!(state.contains("Virtual DAW"), "the mixer shows the virtual DAW: {state}");
}

/// An instance the project or the environment already pointed somewhere keeps its
/// session, even on a relay at the dev relay's address (the host tests run theirs
/// on 127.0.0.1:7447), and even before its join has gone through.
#[test]
fn an_instance_with_somewhere_to_be_stays_out_of_the_dev_session() {
    let dev = farwire_plugin::devenv::get().expect("the dev environment starts");

    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { relay: dev.relay.clone(), display_name: "Cleo".into(), ..Config::default() }));
    let _run = Running::start(shared.clone(), config.clone(), Box::new(|| Mode::Receive), Identity::generate(), 48_000, 256).expect("network thread");
    dev.register(&shared, &config, false);

    let joining = Shared::new();
    let joining_cfg = Arc::new(RwLock::new(Config { display_name: "Dev".into(), ..Config::default() }));
    let _run2 = Running::start(joining.clone(), joining_cfg.clone(), Box::new(|| Mode::Receive), Identity::generate(), 48_000, 256).expect("network thread");
    dev.register(&joining, &joining_cfg, true);

    // Long enough for the dev environment to have placed them, were it going to.
    std::thread::sleep(Duration::from_secs(2));
    assert!(config.read().room.is_empty(), "the instance with a relay of its own was put in the dev session");
    assert!(joining_cfg.read().room.is_empty(), "the joining instance was put in the dev session");
}
