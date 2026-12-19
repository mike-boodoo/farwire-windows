//! Remote MIDI: Ana's keyboard, through a real relay, plays an instrument in Ben's DAW,
//! live and then from the finished take in time with Ben's transport.

use farwire::crdt::{Identity, OpId};
use farwire::midi::MidiEvent;
use farwire::net::run_relay;
use farwire_plugin::engine::{Engine, EngineIo};
use farwire_plugin::host::new_midi_out;
use farwire_plugin::rt::{ring_sizes, BlockInfo, RtState, LIVE_MIDI_RING};
use farwire_plugin::shared::{Cmd, Config, LiveMidi, MidiClip, MidiMsg, Mode, Shared, Timeline};
use parking_lot::RwLock;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::TcpListener;
use std::sync::atomic::Ordering;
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

const BLOCK: usize = 256;

struct Instance {
    shared: Arc<Shared>,
    config: Arc<RwLock<Config>>,
    rt: RtState,
    engine: Engine,
}

fn instance(relay: &str, rate: u32, mode: Mode, name: &str) -> Instance {
    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { relay: relay.into(), display_name: name.into(), ..Config::default() }));
    let (to_net_size, live_size) = ring_sizes(rate);
    let (to_net, from_rt) = rtrb::RingBuffer::new(to_net_size);
    let (live_tx, live_rx) = rtrb::RingBuffer::new(live_size);
    let (live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(LIVE_MIDI_RING);
    let engine = Engine::new(
        shared.clone(),
        config.clone(),
        Box::new(move || mode),
        EngineIo { from_rt, live: live_tx, live_midi: live_midi_tx },
        rate,
        Identity::generate(),
    );
    Instance { rt: RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, rate, BLOCK), shared, config, engine }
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

fn msg(time: u32, data: [u8; 3]) -> MidiMsg {
    MidiMsg { time, data }
}

#[test]
fn a_remote_keyboard_plays_this_daws_instrument_live_then_from_the_take() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || run_relay(listener, None));

    // Ana plays a keyboard at 48 kHz; Ben's instrument runs at 44.1 kHz.
    let mut a = instance(&relay, 48_000, Mode::SendMidi, "Ana");
    let mut b = instance(&relay, 44_100, Mode::ReceiveMidi, "Ben");
    a.shared.send(Cmd::CreateRoom("jam".into()));
    tick_until(&mut [&mut a], "Ana's session is up", |i| {
        i[0].engine.is_connected() && i[0].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.invite_link.is_some())
    });
    let link = a.shared.snapshot.lock().room.clone().unwrap().invite_link.unwrap();
    b.shared.send(Cmd::Join(link));
    tick_until(&mut [&mut a, &mut b], "Ben is in", |i| {
        i[1].shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.members.len() == 2)
    });

    // Ana's MIDI channel exists before she plays; Ben picks it.
    a.shared.send(Cmd::NewOwnChannel);
    tick_until(&mut [&mut a, &mut b], "Ben sees Ana's MIDI channel", |i| i[1].shared.snapshot.lock().channels.iter().any(|c| c.midi));
    let ch = b.shared.snapshot.lock().channels.iter().find(|c| c.midi).map(|c| c.id);
    b.config.write().set_channel_for(Mode::ReceiveMidi, ch);
    assert_eq!(a.shared.snapshot.lock().channels[0].name, "Ana's MIDI");

    let gains = vec![1.0f32; BLOCK];
    let bn = (BLOCK as f32 * 44_100.0 / 48_000.0) as usize; // Ben's blocks cover the same time
    let mut a_out = new_midi_out();
    let mut b_out = new_midi_out();
    let start_pos = 48_000i64; // Ana's transport sits at 1 s, stopped: MIDI records anyway
    // (block, time in block, message): C held, then E struck and still down when Ana stops.
    let script = [(10usize, 5u32, [0x90, 60, 100]), (50, 0, [0x80, 60, 0]), (70, 100, [0x90, 64, 80])];
    let mut b_heard: Vec<(i64, [u8; 3])> = Vec::new();
    let mut b_clock = 0i64;
    let mut rt_allocs = 0;

    for k in 0..200 {
        let input: Vec<MidiMsg> = script.iter().filter(|(blk, _, _)| *blk == k).map(|(_, t, d)| msg(*t, *d)).collect();
        let mut buf = vec![0.0f32; BLOCK];
        let info = BlockInfo { mode: Mode::SendMidi, record: true, playing: false, pos: Some(start_pos), jitter_samples: 0, input_thru: false, preview: false };
        a_out.clear();
        let before = allocs();
        a.rt.process(&mut [&mut buf[..]], &info, &gains, &input, &mut a_out);
        rt_allocs += allocs() - before;
        assert_eq!(a_out.as_slice(), &input[..], "Send MIDI passes the keyboard through to Ana's own instrument");

        a.engine.tick();
        b.engine.tick();

        let mut out = vec![0.0f32; bn];
        let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: false, pos: None, jitter_samples: 11025, input_thru: false, preview: false };
        b_out.clear();
        let before = allocs();
        b.rt.process(&mut [&mut out[..]], &info, &gains[..bn], &[], &mut b_out);
        rt_allocs += allocs() - before;
        b_heard.extend(b_out.as_slice().iter().map(|m| (b_clock + m.time as i64, m.data)));
        b_clock += bn as i64;
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(rt_allocs, 0, "the audio thread must never allocate");

    // Ben's plugin played Ana's notes live, with the spacing she played them at.
    let notes: Vec<[u8; 3]> = b_heard.iter().map(|(_, d)| *d).collect();
    assert_eq!(notes, vec![[0x90, 60, 100], [0x80, 60, 0], [0x90, 64, 80]], "heard {b_heard:?}");
    let gap = b_heard[1].0 - b_heard[0].0;
    let want = ((40 * BLOCK - 5) as f64 * 44_100.0 / 48_000.0).round() as i64;
    assert!((gap - want).abs() <= 1, "note length {gap} samples, expected {want}");
    assert!(b.shared.live_midi_active.load(Ordering::Relaxed));

    // Ana disarms with E still down. Ben's E is released rather than left hanging.
    let mut buf = vec![0.0f32; BLOCK];
    let info = BlockInfo { mode: Mode::SendMidi, record: false, playing: false, pos: Some(start_pos), jitter_samples: 0, input_thru: false, preview: false };
    a.rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut a_out);
    // Keep Ben's audio thread running while the engines catch up.
    let mut released = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        a.engine.tick();
        b.engine.tick();
        let mut out = vec![0.0f32; bn];
        let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: false, pos: None, jitter_samples: 11025, input_thru: false, preview: false };
        b_out.clear();
        b.rt.process(&mut [&mut out[..]], &info, &gains[..bn], &[], &mut b_out);
        released |= b_out.as_slice().iter().any(|m| m.data == [0x80, 64, 0]);
        let clips = farwire_plugin::engine::timeline_of(&b.shared).midi.len();
        let lossless = b.engine.peer().midi_takes.values().all(|t| t.lossless);
        if released && clips == 1 && lossless {
            break;
        }
        assert!(Instant::now() < deadline, "timed out: released {released}, clips {clips}, lossless {lossless}");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(released);
    assert!(!b.shared.live_midi_active.load(Ordering::Relaxed));

    // The take sits at Ana's timeline position, at Ben's rate, and ends with E released.
    let tl = farwire_plugin::engine::timeline_of(&b.shared);
    let clip = &tl.midi[0];
    let ratio = 44_100.0 / 48_000.0;
    assert_eq!(clip.start, (start_pos as f64 * ratio).round() as i64);
    let first = clip.events[0];
    assert_eq!(first.data, [0x90, 60, 100]);
    assert_eq!(first.at, ((10 * BLOCK + 5) as f64 * ratio).round() as u64);
    assert_eq!(clip.events.last().unwrap().data, [0x80, 64, 0], "the held note is closed at the take's end");

    // Playing Ben's transport across the take plays the notes at their places.
    let mut played = Vec::new();
    let mut pos = clip.start - 1000;
    while pos < clip.start + clip.events.last().unwrap().at as i64 + 1000 {
        let mut out = vec![0.0f32; BLOCK];
        let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: true, pos: Some(pos), jitter_samples: 11025, input_thru: false, preview: false };
        b_out.clear();
        let before = allocs();
        b.rt.process(&mut [&mut out[..]], &info, &gains, &[], &mut b_out);
        assert_eq!(allocs() - before, 0);
        played.extend(b_out.as_slice().iter().map(|m| (pos + m.time as i64, m.data)));
        pos += BLOCK as i64;
    }
    let note_on = played.iter().find(|(_, d)| *d == [0x90, 60, 100]).expect("C plays from the take");
    assert_eq!(note_on.0, clip.start + first.at as i64);
    assert!(played.iter().any(|(_, d)| *d == [0x80, 64, 0]));

    // Ana's own view shows the take as a piano roll.
    tick_until(&mut [&mut a], "Ana sees her notes", |i| i[0].shared.snapshot.lock().notes.len() == 2);
    let snap = a.shared.snapshot.lock().clone();
    assert!(snap.focus.unwrap().midi);
    assert_eq!(snap.takes.len(), 1);
}

fn bare_rt(rate: u32) -> (Arc<Shared>, RtState, rtrb::Producer<LiveMidi>) {
    let shared = Shared::new();
    let (to_net, _from_rt) = rtrb::RingBuffer::new(64);
    std::mem::forget(_from_rt);
    let (_live_tx, live_rx) = rtrb::RingBuffer::new(1024);
    std::mem::forget(_live_tx);
    let (live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(1024);
    let rt = RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, rate, BLOCK);
    (shared, rt, live_midi_tx)
}

fn take_id() -> OpId {
    OpId { lamport: 1, actor: [1; 32], replica: 1 }
}

#[test]
fn jumping_the_transport_releases_notes_from_a_take() {
    let (shared, mut rt, _tx) = bare_rt(48_000);
    let events: Arc<[MidiEvent]> = vec![MidiEvent { at: 100, data: [0x90, 60, 100] }, MidiEvent { at: 10_000, data: [0x80, 60, 0] }].into();
    shared.timeline.store(Arc::new(Timeline { clips: Vec::new(), midi: vec![MidiClip { take: take_id(), start: 1000, events }] }));
    let gains = vec![1.0f32; BLOCK];
    let mut out = new_midi_out();
    let mut buf = vec![0.0f32; BLOCK];
    let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: true, pos: Some(1000), jitter_samples: 0, input_thru: false, preview: false };
    rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut out);
    assert_eq!(out.as_slice(), &[msg(100, [0x90, 60, 100])]);

    // The next block is somewhere else entirely (a loop or a click on the ruler).
    out.clear();
    let info = BlockInfo { pos: Some(50_000), ..info };
    rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut out);
    assert_eq!(out.as_slice(), &[msg(0, [0x80, 60, 0])]);

    // Start inside the note again, then stop the transport: released again.
    out.clear();
    let info = BlockInfo { pos: Some(1000), ..info };
    rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut out);
    out.clear();
    let stopped = BlockInfo { playing: false, ..info };
    rt.process(&mut [&mut buf[..]], &stopped, &gains, &[], &mut out);
    assert_eq!(out.as_slice(), &[msg(0, [0x80, 60, 0])]);
}

#[test]
fn receive_midi_keeps_local_midi_out_unless_asked_and_switching_away_releases() {
    let (_shared, mut rt, mut tx) = bare_rt(48_000);
    _shared.live_midi_active.store(true, Ordering::Release);
    let gains = vec![1.0f32; BLOCK];
    let mut out = new_midi_out();
    let mut buf = vec![0.0f32; BLOCK];
    let local = [msg(3, [0x90, 40, 50])];

    tx.push(LiveMidi::Event { at: 0, data: [0x90, 72, 90] }).unwrap();
    let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: false, pos: None, jitter_samples: 10, input_thru: false, preview: false };
    rt.process(&mut [&mut buf[..]], &info, &gains, &local, &mut out);
    assert_eq!(out.as_slice(), &[msg(10, [0x90, 72, 90])], "remote note after the jitter buffer; local MIDI held back");

    out.clear();
    let info = BlockInfo { input_thru: true, ..info };
    rt.process(&mut [&mut buf[..]], &info, &gains, &local, &mut out);
    assert_eq!(out.as_slice(), &local, "input thru passes the track's own MIDI");

    // Switching the plugin to Send releases the remote note it left sounding.
    out.clear();
    let info = BlockInfo { mode: Mode::Send, ..info };
    rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut out);
    assert_eq!(out.as_slice(), &[msg(0, [0x80, 72, 0])]);
}

#[test]
fn live_midi_keeps_its_spacing_and_reanchors_after_a_pause() {
    let (shared, mut rt, mut tx) = bare_rt(48_000);
    shared.live_midi_active.store(true, Ordering::Release);
    let gains = vec![1.0f32; BLOCK];
    let mut out = new_midi_out();
    let mut buf = vec![0.0f32; BLOCK];
    let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: false, pos: None, jitter_samples: 300, input_thru: false, preview: false };
    let mut heard = Vec::new();
    let clock = Cell::new(0i64);
    let mut run = |rt: &mut RtState, blocks: usize, heard: &mut Vec<(i64, [u8; 3])>| {
        for _ in 0..blocks {
            out.clear();
            rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut out);
            heard.extend(out.as_slice().iter().map(|m| (clock.get() + m.time as i64, m.data)));
            clock.set(clock.get() + BLOCK as i64);
        }
    };

    // Two notes 1000 samples apart arrive together; they still play 1000 apart.
    tx.push(LiveMidi::Event { at: 5000, data: [0x90, 60, 100] }).unwrap();
    tx.push(LiveMidi::Event { at: 6000, data: [0x80, 60, 0] }).unwrap();
    run(&mut rt, 10, &mut heard);
    assert_eq!(heard, vec![(300, [0x90, 60, 100]), (1300, [0x80, 60, 0])]);

    // After a pause of several seconds of their time, the next note is timed from its arrival.
    heard.clear();
    let arrival = clock.get();
    tx.push(LiveMidi::Event { at: 5000 + 48_000 * 5, data: [0x90, 62, 100] }).unwrap();
    run(&mut rt, 4, &mut heard);
    assert_eq!(heard, vec![(arrival + 300, [0x90, 62, 100])]);
    assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
}

#[test]
fn a_note_played_in_the_block_the_transport_stops_is_still_released() {
    // The last note of a live take arrives just after the take ends (the jitter buffer
    // still held it), in the same block the transport stops: its note off must follow it.
    let (_shared, mut rt, mut tx) = bare_rt(48_000);
    let gains = vec![1.0f32; BLOCK];
    let mut out = new_midi_out();
    let mut buf = vec![0.0f32; BLOCK];
    let info = BlockInfo { mode: Mode::ReceiveMidi, record: false, playing: true, pos: Some(0), jitter_samples: 72, input_thru: false, preview: false };
    rt.process(&mut [&mut buf[..]], &info, &gains, &[], &mut out);
    assert!(out.is_empty());

    out.clear();
    tx.push(LiveMidi::Event { at: 0, data: [0x90, 69, 110] }).unwrap();
    let stopped = BlockInfo { playing: false, pos: Some(BLOCK as i64), ..info };
    rt.process(&mut [&mut buf[..]], &stopped, &gains, &[], &mut out);
    assert_eq!(out.as_slice(), &[msg(72, [0x90, 69, 110]), msg(72, [0x80, 69, 0])]);
}
