//! Tests for the pieces the DAW plugin relies on.

use farwire::audio::{self, FxState, Resampler};
use farwire::crdt::{FxKind, Identity};
use farwire::net::{run_relay, Client};
use farwire::peer::{Frame, Peer};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

fn tone(n: usize, rate: u32, hz: f32) -> Vec<f32> {
    (0..n).map(|i| (2.0 * std::f32::consts::PI * hz * i as f32 / rate as f32).sin() * 0.5).collect()
}

fn deliver(from: &mut Peer, to: &mut Peer) {
    for f in from.outbox.drain(..) {
        to.handle(f);
    }
}

#[test]
fn block_processing_matches_whole_take_render() {
    let mut p = Peer::new();
    let ch = p.create_channel("x");
    let lp = p.add_fx(ch, FxKind::LowPass, 1.0).unwrap();
    p.set_fx_param(ch, lp, "cutoff_hz", 900.0).unwrap();
    let hp = p.add_fx(ch, FxKind::HighPass, 2.0).unwrap();
    p.set_fx_param(ch, hp, "cutoff_hz", 80.0).unwrap();
    let g = p.add_fx(ch, FxKind::Gain, 3.0).unwrap();
    p.set_fx_param(ch, g, "db", -3.0).unwrap();
    let chain = p.session.fx_chain(&ch);

    let dry = tone(44_100, 44_100, 440.0);
    let whole = audio::render_chain(&chain, &dry, 44_100);
    let mut state = FxState::new(&chain, 44_100);
    let mut blocks = Vec::new();
    for (i, block) in dry.chunks(97).enumerate() {
        let mut b = block.to_vec();
        state.process(&mut b);
        blocks.extend(b);
        let _ = i;
    }
    assert_eq!(whole, blocks);
}

#[test]
fn resampler_is_continuous_across_blocks_and_keeps_pitch() {
    let src = tone(48_000, 48_000, 1000.0);
    let whole = audio::resample(&src, 48_000, 44_100);
    let mut r = Resampler::new(48_000, 44_100);
    let mut blocks = Vec::new();
    for b in src.chunks(333) {
        r.process(b, &mut blocks);
    }
    assert_eq!(whole.len(), blocks.len());
    for (a, b) in whole.iter().zip(&blocks) {
        assert!((a - b).abs() < 1e-6);
    }
    // About one second of audio at the new rate.
    assert!((whole.len() as i64 - 44_100).abs() <= 2, "len {}", whole.len());
    // Pitch preserved: compare against an ideal 1 kHz tone at 44.1 kHz.
    let ideal = tone(whole.len(), 44_100, 1000.0);
    let err = whole.iter().zip(&ideal).map(|(a, b)| (a - b).abs()).fold(0.0f32, f32::max);
    assert!(err < 0.02, "max error {err}");
    assert!(Resampler::new(48_000, 48_000).is_passthrough());
}

#[test]
fn takes_keep_their_sample_rate_and_render_at_it() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("44k guitar");
    let take = a.start_take(ch, 441_000, 44_100).unwrap();
    a.push_audio(&tone(4410, 44_100, 220.0)).unwrap();
    a.end_take().unwrap();
    deliver(&mut a, &mut b);
    let t = &b.session.channels[&ch].takes[&take];
    assert_eq!((t.start_sample, t.sample_rate), (441_000, 44_100));
    assert_eq!(a.render_print(&take), b.render_print(&take));
}

#[test]
fn display_names_replicate() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    assert_eq!(b.session.name_of(&a.actor()).len(), 8, "short hex id before a name is set");
    a.set_profile("Mike").unwrap();
    deliver(&mut a, &mut b);
    assert_eq!(b.session.name_of(&a.actor()), "Mike");
}

#[test]
fn two_instances_with_the_same_key_never_collide() {
    let secret = Identity::generate().secret();
    let mut send_track = Peer::with_identity(Identity::from_secret(&secret));
    let mut return_track = Peer::with_identity(Identity::from_secret(&secret));
    assert_eq!(send_track.actor(), return_track.actor());
    // Both make an op at the same lamport time without seeing each other.
    let c1 = send_track.create_channel("one");
    let c2 = return_track.create_channel("two");
    assert_ne!(c1, c2);
    deliver(&mut send_track, &mut return_track);
    deliver(&mut return_track, &mut send_track);
    assert_eq!(send_track.session.channels.len(), 2);
    assert_eq!(send_track.session.channels, return_track.session.channels);
    // Either instance can record on the other's channel: same person.
    assert!(return_track.start_take(c1, 0, 48_000).is_ok());
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn relay_dedupes_resent_frames_and_survives_restart() {
    let dir = std::env::temp_dir().join(format!("farwire-relay-{}", rand::random::<u64>()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let d = dir.clone();
    thread::spawn(move || run_relay(listener, Some(d)));

    let mut a = Peer::new();
    let mut net = Client::connect(&addr, "room").unwrap();
    let ch = a.create_channel("drums");
    a.start_take(ch, 0, 48_000).unwrap();
    a.push_audio(&tone(4800, 48_000, 100.0)).unwrap();
    a.end_take().unwrap();
    net.sync(&mut a).unwrap();
    // Simulate a reconnect that resends everything authored, twice.
    for f in a.authored().to_vec() {
        net.send(&f).unwrap();
        net.send(&f).unwrap();
    }
    thread::sleep(Duration::from_millis(200));

    // A late joiner gets each op and blob exactly once.
    let late = Client::connect(&addr, "room").unwrap();
    let mut got = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if let Ok(f) = late.incoming.recv_timeout(Duration::from_millis(50)) {
            got.push(f);
        }
    }
    let kept = got.iter().filter(|f| matches!(f, Frame::Op(_) | Frame::Blob { .. })).count();
    assert_eq!(kept, a.authored().len());

    // A fresh relay on the same data dir serves the same session.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener.local_addr().unwrap().to_string();
    let d = dir.clone();
    thread::spawn(move || run_relay(listener, Some(d)));
    let mut b = Peer::new();
    let mut net_b = Client::connect(&addr2, "room").unwrap();
    wait_until(|| {
        net_b.sync(&mut b).unwrap();
        b.takes.values().any(|t| t.lossless)
    });
    assert_eq!(b.session.channels, a.session.channels);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn client_reports_a_dead_relay() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = thread::spawn(move || {
        let (s, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(100));
        drop(s);
    });
    let mut p = Peer::new();
    let mut net = Client::connect(&addr, "room").unwrap();
    server.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if net.sync(&mut p).is_err() {
            break;
        }
        assert!(Instant::now() < deadline, "disconnect was never reported");
        thread::sleep(Duration::from_millis(10));
    }
}
