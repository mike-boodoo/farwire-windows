//! The feature server: serving, swapping over HTTP and by file, and the preloaded reverb.
use farwire::feature::{self, FeatureKind, FeatureSpec, FeatureState};
use farwire::reverb::Reverb;
use std::net::TcpListener;
use std::time::{Duration, Instant};

const T: Duration = Duration::from_secs(3);

fn start(initial: FeatureSpec) -> (String, FeatureState) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let state = FeatureState::new(initial);
    let s = state.clone();
    std::thread::spawn(move || feature::serve(listener, s, false));
    (addr, state)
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
    assert_eq!(feature::fetch(&format!("http://{addr}"), T).unwrap(), off);

    let on = feature::push(&addr, "feature=reverb mix=0.5 room=0.9", T).unwrap();
    assert_eq!((on.kind, on.mix, on.reverb.room, on.version), (FeatureKind::Reverb, 0.5, 0.9, 2));
    // Settings not mentioned are kept.
    assert_eq!(on.reverb.damp, FeatureSpec::default().reverb.damp);
    assert_eq!(feature::fetch(&format!("http://{addr}/feature"), T).unwrap(), on);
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
    assert!(feature::fetch("https://example.invalid", T).unwrap_err().contains("https"));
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
    assert_eq!(feature::fetch_messages(&format!("http://{addr}/feature"), T).unwrap(), set);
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
