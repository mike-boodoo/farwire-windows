//! The feature server: serving, swapping over HTTP and by file, and the preloaded reverb.
use farwire::feature::{self, Endpoint, FeatureKind, FeatureSpec, FeatureState, ServerOptions};
use farwire::reverb::Reverb;
use std::net::TcpListener;
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(3);

const WRITE: &str = "test-write-token";

/// A server on a free port, and an endpoint for it that holds the write token.
fn start_with(initial: FeatureSpec, opts: ServerOptions) -> (Endpoint, FeatureState) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let scheme = if opts.tls.is_some() { "https" } else { "http" };
    let url = format!("{scheme}://{}", listener.local_addr().unwrap());
    let state = FeatureState::new(initial);
    let s = state.clone();
    std::thread::spawn(move || feature::serve(listener, s, opts));
    (Endpoint::new(url).with_token(WRITE), state)
}

fn start(initial: FeatureSpec) -> (Endpoint, FeatureState) {
    start_with(initial, ServerOptions::new(WRITE))
}

fn at(ep: &Endpoint, suffix: &str) -> Endpoint {
    Endpoint { url: format!("{}{suffix}", ep.url), ..ep.clone() }
}

#[test]
fn serves_the_preloaded_reverb_and_swaps_in_and_out() {
    let (addr, _) = start(FeatureSpec::preloaded_reverb());
    let spec = feature::fetch(&addr, T).unwrap();
    assert_eq!(spec.kind, FeatureKind::Reverb);
    assert_eq!(spec.version, 0);

    let off = feature::push(&addr, "feature=none", T).unwrap();
    assert_eq!(off.kind, FeatureKind::None);
    assert_eq!(off.version, 1);
    assert_eq!(feature::fetch(&at(&addr, "/"), T).unwrap(), off);

    let on = feature::push(&addr, "feature=reverb mix=0.5 room=0.9", T).unwrap();
    assert_eq!((on.kind, on.mix, on.reverb.room, on.version), (FeatureKind::Reverb, 0.5, 0.9, 2));
    // Settings not mentioned are kept.
    assert_eq!(on.reverb.damp, FeatureSpec::default().reverb.damp);
    assert_eq!(feature::fetch(&at(&addr, "/feature"), T).unwrap(), on);
}

#[test]
fn bad_swaps_are_refused_and_change_nothing() {
    let (addr, _) = start(FeatureSpec::preloaded_reverb());
    let err = feature::push(&addr, "feature=chorus", T).unwrap_err();
    assert!(err.contains("400") && err.contains("preloaded features: none, reverb"), "{err}");
    assert!(feature::push(&addr, "mix=loud", T).is_err());
    assert!(feature::push(&addr, "speed=2", T).is_err());
    let spec = feature::fetch(&addr, T).unwrap();
    assert_eq!((spec.kind, spec.version), (FeatureKind::Reverb, 0));
    assert!(feature::fetch(&Endpoint::new("ftp://example.invalid"), T).unwrap_err().contains("http"));
}

#[test]
fn text_round_trips_and_values_are_clamped() {
    let spec = FeatureSpec::parse("feature = reverb\nmix = 7 # too much\nroom: 0.25\n\nversion = 9").unwrap();
    assert_eq!((spec.mix, spec.reverb.room, spec.version), (1.0, 0.25, 9));
    assert_eq!(FeatureSpec::parse(&spec.to_text()).unwrap(), spec);
}

#[test]
fn editing_the_watched_file_swaps_the_feature() {
    let dir = std::env::temp_dir().join(format!("farwire-feature-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("feature.txt");
    std::fs::write(&path, "feature = none\n").unwrap();
    let (addr, state) = start(FeatureSpec::preloaded_reverb());
    feature::watch_file(path.clone(), state, false);
    let wait_for = |kind: FeatureKind| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if feature::fetch(&addr, T).unwrap().kind == kind {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("feature never became {kind:?}");
    };
    wait_for(FeatureKind::None);
    std::thread::sleep(Duration::from_millis(1100)); // coarse mtime on some filesystems
    std::fs::write(&path, "feature = reverb\nmix = 0.4\n").unwrap();
    wait_for(FeatureKind::Reverb);
    assert_eq!(feature::fetch(&addr, T).unwrap().mix, 0.4);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reverb_rings_on_after_the_input_stops_and_is_deterministic() {
    let render = || {
        let mut r = Reverb::new(48_000);
        let mut out = Vec::new();
        for i in 0..48_000 {
            let x = if i == 0 { 1.0 } else { 0.0 };
            out.push(r.tick(x, x));
        }
        out
    };
    let a = render();
    assert_eq!(a, render());
    let energy = |s: &[(f32, f32)]| s.iter().map(|(l, r)| l * l + r * r).sum::<f32>();
    assert!(energy(&a[4_800..9_600]) > 1e-6, "a tail 100-200 ms after the impulse");
    assert!(energy(&a[..48]) == 0.0, "no output before the shortest delay line");
    assert!(a.iter().all(|(l, r)| l.is_finite() && r.is_finite() && l.abs() < 1.0 && r.abs() < 1.0));
}

#[test]
fn banner_messages_are_served_replaced_and_cleared() {
    let (addr, state) = start(FeatureSpec::default());
    assert!(feature::fetch_messages(&addr, T).unwrap().is_empty());

    let set = feature::push_messages(&addr, &["Build 142 deployed".into(), "  ".into(), "Session at 8pm".into()], T).unwrap();
    assert_eq!(set, vec!["Build 142 deployed", "Session at 8pm"], "blank lines are dropped");
    assert_eq!(feature::fetch_messages(&at(&addr, "/feature"), T).unwrap(), set);
    assert_eq!(state.messages().0, 1);

    // Messages don't touch the feature, and vice versa.
    assert_eq!(feature::fetch(&addr, T).unwrap().version, 0);
    feature::push(&addr, "feature=reverb", T).unwrap();
    assert_eq!(feature::fetch_messages(&addr, T).unwrap(), set);

    assert!(feature::push_messages(&addr, &[], T).unwrap().is_empty());
    assert!(feature::fetch_messages(&addr, T).unwrap().is_empty());
}

#[test]
fn banner_messages_are_capped_and_stripped() {
    let long = "x".repeat(500);
    let text = format!("# a comment\n{long}\nbell\x07here\n{}", (0..40).map(|i| format!("m{i}")).collect::<Vec<_>>().join("\n"));
    let list = feature::parse_messages(&text);
    assert_eq!(list.len(), feature::MAX_MESSAGES);
    assert_eq!(list[0].chars().count(), feature::MAX_MESSAGE_CHARS);
    assert_eq!(list[1], "bellhere");
}

#[test]
fn editing_the_messages_file_changes_the_banner() {
    let dir = std::env::temp_dir().join(format!("farwire-messages-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("messages.txt");
    std::fs::write(&path, "first\n").unwrap();
    let (addr, state) = start(FeatureSpec::default());
    feature::watch_messages_file(path.clone(), state, false);
    let wait_for = |want: &[&str]| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if feature::fetch_messages(&addr, T).unwrap() == want {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("banner never became {want:?}");
    };
    wait_for(&["first"]);
    std::thread::sleep(Duration::from_millis(1100));
    std::fs::write(&path, "second\nthird\n").unwrap();
    wait_for(&["second", "third"]);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- tokens and https ----

#[test]
fn changes_need_the_write_token() {
    let (addr, state) = start(FeatureSpec::preloaded_reverb());
    let anonymous = Endpoint::new(addr.url.clone());
    let wrong = anonymous.clone().with_token("guess");
    for ep in [&anonymous, &wrong] {
        let err = feature::push(ep, "feature=none", T).unwrap_err();
        assert!(err.contains("401"), "{err}");
        assert!(feature::push_messages(ep, &["hi".into()], T).unwrap_err().contains("401"));
    }
    assert_eq!(state.get().version, 0, "refused changes change nothing");
    assert!(state.messages().1.is_empty());
    // Reading needs no token unless the server asks for one.
    assert_eq!(feature::fetch(&anonymous, T).unwrap().kind, FeatureKind::Reverb);
    // The right token works.
    assert_eq!(feature::push(&addr, "feature=none", T).unwrap().version, 1);
}

#[test]
fn a_read_token_guards_reads_and_cannot_write() {
    let opts = ServerOptions { read_token: Some("listen".into()), ..ServerOptions::new(WRITE) };
    let (addr, _) = start_with(FeatureSpec::preloaded_reverb(), opts);
    let anonymous = Endpoint::new(addr.url.clone());
    let reader = anonymous.clone().with_token("listen");
    assert!(feature::fetch(&anonymous, T).unwrap_err().contains("401"));
    assert!(feature::fetch_messages(&anonymous, T).unwrap_err().contains("401"));
    assert_eq!(feature::fetch(&reader, T).unwrap().kind, FeatureKind::Reverb);
    assert_eq!(feature::fetch(&addr, T).unwrap().kind, FeatureKind::Reverb, "the write token reads too");
    assert!(feature::push(&reader, "feature=none", T).unwrap_err().contains("401"));
}

#[test]
fn generated_tokens_are_long_and_different() {
    let (a, b) = (feature::generate_token(), feature::generate_token());
    assert_eq!(a.len(), 32);
    assert_ne!(a, b);
}

fn self_signed_server() -> (Endpoint, std::path::PathBuf) {
    let (tls, pem) = feature::tls_self_signed(&["localhost".into(), "127.0.0.1".into()]).unwrap();
    let dir = std::env::temp_dir().join(format!("farwire-tls-{}-{}", std::process::id(), feature::generate_token()));
    std::fs::create_dir_all(&dir).unwrap();
    let ca = dir.join("cert.pem");
    std::fs::write(&ca, pem).unwrap();
    let (addr, _) = start_with(FeatureSpec::preloaded_reverb(), ServerOptions { tls: Some(tls), ..ServerOptions::new(WRITE) });
    (addr.with_ca_file(&ca), ca)
}

#[test]
fn https_with_a_trusted_self_signed_certificate() {
    let (addr, _ca) = self_signed_server();
    assert!(addr.url.starts_with("https://127.0.0.1:"));
    assert_eq!(feature::fetch(&addr, T).unwrap().kind, FeatureKind::Reverb);
    assert_eq!(feature::push(&addr, "feature=none", T).unwrap().kind, FeatureKind::None);
    assert_eq!(feature::push_messages(&addr, &["over tls".into()], T).unwrap(), vec!["over tls"]);
    // By host name too: the certificate covers localhost.
    let port = addr.url.rsplit(':').next().unwrap();
    let by_name = Endpoint { url: format!("https://localhost:{port}"), ..addr.clone() };
    assert_eq!(feature::fetch_messages(&by_name, T).unwrap(), vec!["over tls"]);
    // The token is still required over https.
    let anonymous = Endpoint { token: String::new(), ..addr.clone() };
    assert!(feature::push(&anonymous, "feature=reverb", T).unwrap_err().contains("401"));
}

#[test]
fn https_refuses_an_untrusted_certificate_and_mixed_schemes_fail() {
    let (addr, _ca) = self_signed_server();
    let untrusted = Endpoint { ca_file: None, ..addr.clone() };
    let err = feature::fetch(&untrusted, T).unwrap_err();
    assert!(err.to_lowercase().contains("certificate"), "{err}");
    // Plain http to a TLS server, and https to a plain server, both fail cleanly.
    let plain_to_tls = Endpoint { url: addr.url.replace("https://", "http://"), ..addr.clone() };
    assert!(feature::fetch(&plain_to_tls, T).is_err());
    let (plain, _) = start(FeatureSpec::default());
    let tls_to_plain = Endpoint { url: plain.url.replace("http://", "https://"), ..addr.clone() };
    assert!(feature::fetch(&tls_to_plain, T).is_err());
    // A CA file that isn't there is reported, not ignored.
    let missing = addr.clone().with_ca_file("/nonexistent/cert.pem");
    assert!(feature::fetch(&missing, T).unwrap_err().contains("can't read"));
}
