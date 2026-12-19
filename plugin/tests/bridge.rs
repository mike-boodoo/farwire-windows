//! Two plugin instances (A in Send mode, B in Receive mode) wired through a real
//! relay, with the audio-thread side driven the way a DAW would drive it.

use farwire::crdt::{FxKind, Identity};
use farwire::net::run_relay;
use farwire_plugin::engine::{Engine, EngineIo};
use farwire_plugin::rt::{ring_sizes, BlockInfo, RtState};
use farwire_plugin::shared::{Cmd, Config, Mode, Shared};
use parking_lot::RwLock;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---- allocation counter, to prove the audio thread never allocates ----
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

const BLOCK: usize = 256;

struct Instance {
    shared: Arc<Shared>,
    config: Arc<RwLock<Config>>,
    mode: Arc<RwLock<Mode>>,
    rt: RtState,
    engine: Engine,
    rate: u32,
}

fn instance(relay: &str, rate: u32, mode: Mode, name: &str) -> Instance {
    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config {
        relay: relay.into(),
        display_name: name.into(),
        channel_name: format!("{name}: guitar"),
        ..Config::default()
    }));
    let mode = Arc::new(RwLock::new(mode));
    let (to_net_size, live_size) = ring_sizes(rate);
    let (to_net, from_rt) = rtrb::RingBuffer::new(to_net_size);
    let (live_tx, live_rx) = rtrb::RingBuffer::new(live_size);
    let (live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(farwire_plugin::rt::LIVE_MIDI_RING);
    let m = mode.clone();
    let engine = Engine::new(
        shared.clone(),
        config.clone(),
        Box::new(move || *m.read()),
        EngineIo { from_rt, live: live_tx, live_midi: live_midi_tx },
        rate,
        Identity::generate(),
    );
    Instance { rt: RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, rate, BLOCK), shared, config, mode, engine, rate }
}

fn source(n: usize, rate: u32) -> Vec<f32> {
    (0..n)
        .map(|i| {
            let t = i as f32 / rate as f32;
            0.4 * (2.0 * std::f32::consts::PI * 220.0 * t).sin() + 0.3 * (2.0 * std::f32::consts::PI * 5000.0 * t).sin()
        })
        .collect()
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|s| s * s).sum::<f32>() / x.len().max(1) as f32).sqrt()
}

fn tick_until(insts: &mut [&mut Instance], what: &str, mut done: impl FnMut(&[&mut Instance]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(insts) {
        for i in insts.iter_mut() {
            i.engine.tick();
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn send_and_receive_through_a_relay() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || run_relay(listener, None));

    // A runs at 48 kHz, B at 44.1 kHz. Ana starts a session; Ben joins with her link.
    let mut a = instance(&relay, 48_000, Mode::Send, "Ana");
    let mut b = instance(&relay, 44_100, Mode::Receive, "Ben");
    a.shared.send(Cmd::CreateRoom("late-night-session".into()));
    tick_until(&mut [&mut a], "Ana's session is up", |i| {
        i[0].engine.is_connected() && i[0].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.invite_link.is_some())
    });
    let link = a.shared.snapshot.lock().room.clone().unwrap().invite_link.unwrap();
    assert!(link.starts_with(&format!("farwire://{relay}/")));
    b.shared.send(Cmd::Join(link));
    tick_until(&mut [&mut a, &mut b], "Ben is in", |i| {
        i[1].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.members.len() == 2)
    });

    let gains = vec![1.0f32; BLOCK];
    let mut mo = farwire_plugin::host::new_midi_out();
    let dry = source(48_000 * 2, 48_000);
    let start_pos = 96_000i64; // A records from 2 s into the song
    let mut b_live = Vec::new();
    let mut selected = false;
    let mut fx_added = false;
    let mut rt_allocs = 0;

    for (k, block) in dry.chunks(BLOCK).enumerate() {
        // A's audio thread: stereo input, record armed, transport playing.
        let mut l = block.to_vec();
        let mut r = block.to_vec();
        let info = BlockInfo { mode: Mode::Send, record: true, playing: true, pos: Some(start_pos + (k * BLOCK) as i64), jitter_samples: 0, input_thru: false, preview: false };
        let before = allocs();
        a.rt.process(&mut [&mut l[..], &mut r[..]], &info, &gains[..block.len()], &[], &mut mo);
        rt_allocs += allocs() - before;
        assert_eq!(l, block, "Send mode passes the track through untouched");

        a.engine.tick();
        b.engine.tick();

        // B picks A's channel once it shows up, then adds a low-pass while A is still recording.
        if !selected {
            let ch = b.shared.snapshot.lock().channels.first().map(|c| c.id);
            if let Some(ch) = ch {
                let mut c = b.config.write();
                c.receive_channel = Some((c.room.clone(), ch));
                selected = true;
            }
        }
        if selected && !fx_added && b.shared.live_active.load(Ordering::Relaxed) {
            b.shared.send(Cmd::AddFx(FxKind::LowPass));
            fx_added = true;
        }

        // B's audio thread: transport stopped, so it plays the live stream.
        let bn = (BLOCK as f32 * 44_100.0 / 48_000.0) as usize;
        let mut out_l = vec![0.0f32; bn];
        let mut out_r = vec![0.0f32; bn];
        let info = BlockInfo { mode: Mode::Receive, record: false, playing: false, pos: None, jitter_samples: 441, input_thru: false, preview: false };
        let before = allocs();
        b.rt.process(&mut [&mut out_l[..], &mut out_r[..]], &info, &gains[..bn], &[], &mut mo);
        rt_allocs += allocs() - before;
        b_live.extend_from_slice(&out_l);
        std::thread::sleep(Duration::from_micros(300));
    }
    assert_eq!(rt_allocs, 0, "the audio thread must never allocate");

    // A stops recording (record param off).
    let mut l = vec![0.0f32; BLOCK];
    let info = BlockInfo { mode: Mode::Send, record: false, playing: true, pos: Some(0), jitter_samples: 0, input_thru: false, preview: false };
    a.rt.process(&mut [&mut l[..]], &info, &gains, &[], &mut mo);

    tick_until(&mut [&mut a, &mut b], "B has the finished take, lossless", |i| {
        let tl = farwire_plugin::engine::timeline_of(&i[1].shared);
        !i[1].shared.live_active.load(Ordering::Relaxed) && tl.clips.len() == 1 && i[1].engine.peer().takes.values().all(|t| t.lossless)
    });

    // B heard A live, through the low-pass B added mid-take.
    let heard = b_live.iter().filter(|s| s.abs() > 1e-4).count();
    assert!(heard > 44_100, "B should have heard over a second of A's take live, got {heard} samples");

    // Attribution: the channel and take belong to Ana, the effect to Ben.
    let snap = b.shared.snapshot.lock().clone();
    let focus = snap.focus.clone().unwrap();
    assert_eq!(focus.owner, "Ana");
    assert_eq!(snap.takes[0].author, "Ana");
    assert_eq!(snap.fx[0].author, "Ben");

    // The finished take sits at A's timeline position, converted to B's rate.
    let tl = farwire_plugin::engine::timeline_of(&b.shared);
    let clip = &tl.clips[0];
    assert_eq!(clip.start, (start_pos as f64 * 44_100.0 / 48_000.0).round() as i64);
    assert!((clip.samples.len() as i64 - 88_200).abs() < 300, "clip length {}", clip.samples.len());

    // Playing B's transport across the take plays it, filtered: the 5 kHz part is gone.
    let mut played = Vec::new();
    let mut pos = clip.start - 1000;
    while pos < clip.start + clip.samples.len() as i64 + 1000 {
        let mut out = vec![0.0f32; BLOCK];
        let info = BlockInfo { mode: Mode::Receive, record: false, playing: true, pos: Some(pos), jitter_samples: 441, input_thru: false, preview: false };
        let before = allocs();
        b.rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
        assert_eq!(allocs() - before, 0);
        played.extend(out);
        pos += BLOCK as i64;
    }
    assert!(played[..900].iter().all(|s| *s == 0.0), "silence before the take starts");
    let body = &played[2000..played.len() - 2000];
    let dry_rms = rms(&dry);
    assert!(rms(body) > 0.1 && rms(body) < dry_rms * 0.85, "filtered playback rms {} vs dry {}", rms(body), dry_rms);

    // A's own channel shows B's effect too, attributed to Ben, and A can remove it as owner.
    tick_until(&mut [&mut a, &mut b], "A sees Ben's effect", |i| i[0].shared.snapshot.lock().fx.len() == 1);
    let a_snap = a.shared.snapshot.lock().clone();
    assert_eq!(a_snap.fx[0].author, "Ben");
    assert!(a_snap.fx[0].can_remove, "the channel owner can remove any effect on it");
    let _ = (&a.mode, a.rate, b.rate);
}

#[test]
fn join_by_code_waits_for_the_host_then_gets_in() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || run_relay(listener, None));

    let mut host = instance(&relay, 48_000, Mode::Send, "Mike");
    let mut guest = instance(&relay, 48_000, Mode::Receive, "Ana");
    host.shared.send(Cmd::CreateRoom("demo".into()));
    tick_until(&mut [&mut host], "the code is claimed", |i| i[0].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.code.is_some()));
    let code = host.shared.snapshot.lock().room.clone().unwrap().code.unwrap();

    guest.shared.send(Cmd::Join(code.replace('-', " ")));
    tick_until(&mut [&mut host, &mut guest], "the host sees the knock", |i| !i[0].shared.snapshot.lock().room.as_ref().unwrap().knocks.is_empty());
    {
        let g = guest.shared.snapshot.lock().room.clone().unwrap();
        assert!(!g.is_member);
        assert_eq!(g.status, "waiting for the host to let you in");
        assert!(g.invite_link.is_none(), "joining by code never reveals the invite link");
    }
    let (who, name) = host.shared.snapshot.lock().room.clone().unwrap().knocks[0].clone();
    assert_eq!(name, "Ana");
    host.shared.send(Cmd::Admit(who));
    // Her name is published once she's in, so it can lag her admission by a moment.
    tick_until(&mut [&mut host, &mut guest], "Ana is in, under her name", |i| {
        i[1].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.members.iter().any(|m| m.is_me && m.name == "Ana"))
    });
    let members = guest.shared.snapshot.lock().room.clone().unwrap().members;
    assert!(members.iter().any(|m| m.name == "Mike" && m.via == "host"));
    assert!(members.iter().any(|m| m.name == "Ana" && m.via == "let in by host" && m.is_me));

    // The host removes her; she sees it.
    host.shared.send(Cmd::RemoveMember(who));
    tick_until(&mut [&mut host, &mut guest], "Ana sees she was removed", |i| {
        i[1].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.status == "the host removed you from this session")
    });

    // Leaving clears the session from the project.
    guest.shared.send(Cmd::Leave);
    tick_until(&mut [&mut guest], "Ana has left", |i| i[0].shared.snapshot.lock().room.is_none());
    assert!(guest.config.read().room.is_empty() && guest.config.read().secret.is_empty());
}

#[test]
fn a_public_session_is_found_and_joined_by_search() {
    use farwire::net::Client;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || run_relay(listener, None));

    let mut host = instance(&relay, 48_000, Mode::Send, "Mike");
    let mut guest = instance(&relay, 48_000, Mode::Receive, "Ana");
    host.shared.send(Cmd::CreateRoom("demo".into()));
    tick_until(&mut [&mut host], "the code is claimed", |i| i[0].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.code.is_some()));
    for _ in 0..50 {
        host.engine.tick();
    }
    assert!(Client::browse(&relay, "").unwrap().is_empty(), "sessions start private");
    assert!(host.shared.snapshot.lock().room.as_ref().unwrap().listing.is_empty());

    // The host makes it public with a title and tags.
    {
        let mut c = host.config.write();
        c.public = true;
        c.public_title = "Sunday beats".into();
        c.public_tags = "hip-hop, 90 BPM, looking for keys".into();
    }
    let found = |q: &str| Client::browse(&relay, q).unwrap();
    tick_until(&mut [&mut host], "the session is listed, and the window says so", |i| {
        !found("keys").is_empty() && i[0].shared.snapshot.lock().room.as_ref().unwrap().listing.starts_with("listed")
    });
    let s = found("sunday")[0].clone();
    assert_eq!((s.title.as_str(), s.host_name.as_str(), s.people), ("Sunday beats", "Mike", 1));
    assert_eq!(s.tags, vec!["hip-hop", "90 BPM", "looking for keys"]);

    // Someone finds it and asks to join, as the window's button does; the host lets them in.
    guest.shared.send(Cmd::Join(farwire::room::code_link(&relay, &s.code)));
    tick_until(&mut [&mut host, &mut guest], "the host sees the request", |i| !i[0].shared.snapshot.lock().room.as_ref().unwrap().knocks.is_empty());
    let (who, _) = host.shared.snapshot.lock().room.clone().unwrap().knocks[0].clone();
    host.shared.send(Cmd::Admit(who));
    tick_until(&mut [&mut host, &mut guest], "the listing counts two people", |_| found("").first().map_or(false, |s| s.people == 2));
    assert!(guest.shared.snapshot.lock().room.as_ref().unwrap().is_member);
    assert!(Client::browse(&relay, "").unwrap().len() == 1, "a guest never lists the session");

    // Private again: off the list.
    host.config.write().public = false;
    tick_until(&mut [&mut host, &mut guest], "the session is unlisted", |_| found("").is_empty());

    // A new session starts private, even after a public one.
    host.config.write().public = true;
    tick_until(&mut [&mut host], "listed again", |_| !found("").is_empty());
    host.shared.send(Cmd::CreateRoom("next".into()));
    tick_until(&mut [&mut host], "the new session is private", |i| !i[0].config.read().public && found("").is_empty());
}

#[test]
fn receive_mode_respects_monitor_gain_and_input_thru() {
    let shared = Shared::new();
    let (to_net, _from_rt) = rtrb::RingBuffer::new(64);
    let (mut live_tx, live_rx) = rtrb::RingBuffer::new(48_000);
    let (_live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(16);
    let mut rt = RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, 48_000, BLOCK);
    let mut mo = farwire_plugin::host::new_midi_out();
    shared.live_active.store(true, Ordering::Release);
    for _ in 0..1000 {
        live_tx.push(0.5).unwrap();
    }
    let gains = vec![0.5f32; BLOCK];
    let mut out = vec![0.25f32; BLOCK];
    let info = BlockInfo { mode: Mode::Receive, record: false, playing: false, pos: None, jitter_samples: 100, input_thru: true, preview: false };
    rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    // The live audio fades in over its first few milliseconds, then plays at full level.
    assert!(out[BLOCK - 1..].iter().all(|s| (*s - 0.5).abs() < 1e-6), "0.25 input + 0.5 live * 0.5 gain");
    assert!(out.windows(2).all(|w| w[1] >= w[0] - 1e-6), "fades in, never jumps down");
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0, "catching up after a burst must not underrun");

    // The take ends: leftover live audio is discarded, output goes quiet.
    shared.live_active.store(false, Ordering::Release);
    let mut out = vec![0.0f32; BLOCK];
    let info = BlockInfo { input_thru: false, ..info };
    rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    assert!(out.iter().all(|s| *s == 0.0));
}

#[test]
fn falling_behind_skips_to_the_live_edge() {
    let shared = Shared::new();
    let (to_net, _from_rt) = rtrb::RingBuffer::new(64);
    let (mut live_tx, live_rx) = rtrb::RingBuffer::new(48_000);
    let (_live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(16);
    let mut rt = RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, 48_000, BLOCK);
    let mut mo = farwire_plugin::host::new_midi_out();
    shared.live_active.store(true, Ordering::Release);
    let gains = vec![1.0f32; BLOCK];
    let target = 1000;
    let info = BlockInfo { mode: Mode::Receive, record: false, playing: false, pos: None, jitter_samples: target, input_thru: false, preview: false };
    // Each sample says how far into the stream it is.
    let mut next = 0u32;
    let push = |tx: &mut rtrb::Producer<f32>, next: &mut u32, count: usize| {
        for _ in 0..count {
            tx.push(*next as f32).unwrap();
            *next += 1;
        }
    };

    // Steady: the target is buffered, then a block arrives for each block played.
    push(&mut live_tx, &mut next, target);
    let mut out = vec![0.0f32; BLOCK];
    for _ in 0..8 {
        push(&mut live_tx, &mut next, BLOCK);
        rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    }
    assert_eq!(shared.live_catchups.load(Ordering::Relaxed), 0, "normal jitter is kept");
    assert_eq!(out[0], (7 * BLOCK) as f32, "nothing skipped while it keeps up");

    // A stall, then everything at once: 500 ms of audio arrives in one go.
    push(&mut live_tx, &mut next, 24_000);
    rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    assert_eq!(shared.live_catchups.load(Ordering::Relaxed), 1);
    let newest = next as usize;
    let fade = 192; // 4 ms at 48 kHz
    assert_eq!(out[fade], (newest - target - BLOCK + fade) as f32, "plays from the live edge, not the late audio");
    assert_eq!(rt_left(&out, newest), target, "only the jitter buffer is left waiting");
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0, "catching up must not underrun");

    // Within half the buffer over the target, it keeps the audio rather than skip.
    push(&mut live_tx, &mut next, BLOCK + target / 2 - 1);
    rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    assert_eq!(shared.live_catchups.load(Ordering::Relaxed), 1);
}

/// How many samples are still waiting after a block that ended at `out`'s last sample.
fn rt_left(out: &[f32], newest: usize) -> usize {
    newest - (*out.last().unwrap() as usize + 1)
}

#[test]
fn jitter_buffer_waits_then_recovers_from_underrun() {
    let shared = Shared::new();
    let (to_net, _from_rt) = rtrb::RingBuffer::new(64);
    let (mut live_tx, live_rx) = rtrb::RingBuffer::new(48_000);
    let (_live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(16);
    let mut rt = RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, 48_000, BLOCK);
    let mut mo = farwire_plugin::host::new_midi_out();
    shared.live_active.store(true, Ordering::Release);
    let gains = vec![1.0f32; BLOCK];
    let info = BlockInfo { mode: Mode::Receive, record: false, playing: false, pos: None, jitter_samples: 1000, input_thru: false, preview: false };

    for _ in 0..600 {
        live_tx.push(1.0).unwrap();
    }
    let mut out = vec![0.0f32; BLOCK];
    rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    assert!(out.iter().all(|s| *s == 0.0), "still priming below the jitter target");

    for _ in 0..600 {
        live_tx.push(1.0).unwrap();
    }
    rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    assert!(out[192..].iter().all(|s| *s == 1.0), "plays once the target is buffered, after a 4 ms fade-in");
    assert!(out[0] > 0.0 && out[0] < 0.01, "and fades in rather than starting at full level");

    // Drain it dry: an underrun is counted and it re-primes.
    for _ in 0..5 {
        rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut mo);
    }
    assert!(shared.underruns.load(Ordering::Relaxed) >= 1);
}

#[test]
fn recording_waits_for_the_transport_and_survives_a_full_ring() {
    let shared = Shared::new();
    let (to_net, mut from_rt) = rtrb::RingBuffer::new(4);
    let (_live_tx, live_rx) = rtrb::RingBuffer::new(1024);
    let (_live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(16);
    let mut rt = RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, 48_000, BLOCK);
    let mut mo = farwire_plugin::host::new_midi_out();
    let gains = vec![1.0f32; BLOCK];
    let mut buf = vec![0.1f32; BLOCK];

    // Armed but stopped: nothing is recorded.
    let info = BlockInfo { mode: Mode::Send, record: true, playing: false, pos: Some(0), jitter_samples: 0, input_thru: false, preview: false };
    rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut mo);
    assert!(from_rt.pop().is_err());

    // Playing: Start then audio, until the tiny ring is full.
    let info = BlockInfo { playing: true, ..info };
    for _ in 0..4 {
        rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut mo);
    }
    assert!(shared.dropped.load(Ordering::Relaxed) > 0, "overflow is counted, not fatal");

    // Stop while the ring is full: the Stop message is retried until it fits.
    let stopped = BlockInfo { record: false, ..info };
    rt.process(&mut [&mut buf[..]], &stopped, &gains, &[], &mut mo);
    let mut saw_stop = false;
    for _ in 0..10 {
        while let Ok(msg) = from_rt.pop() {
            if matches!(msg, farwire_plugin::shared::ToNet::Stop { .. }) {
                saw_stop = true;
            }
        }
        rt.process(&mut [&mut buf[..]], &stopped, &gains, &[], &mut mo);
    }
    assert!(saw_stop);
    assert!(!shared.recording.load(Ordering::Relaxed));
}
