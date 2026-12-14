use farwire::crdt::Identity;
use farwire::midi::MidiEvent;
use farwire::peer::{Frame, Peer, RoomStatus};

fn deliver(from: &mut Peer, to: &mut Peer) {
    for f in from.outbox.drain(..) {
        to.handle(f);
    }
}

fn ev(at: u64, data: [u8; 3]) -> MidiEvent {
    MidiEvent { at, data }
}

/// A short phrase: C, E, G, each half a second at 48 kHz.
fn phrase() -> Vec<MidiEvent> {
    let mut out = Vec::new();
    for (i, note) in [60u8, 64, 67].into_iter().enumerate() {
        let at = i as u64 * 24_000;
        out.push(ev(at, [0x90, note, 100]));
        out.push(ev(at + 20_000, [0x80, note, 0]));
    }
    out
}

#[test]
fn remote_keys_arrive_live_then_as_the_published_take() {
    let (mut ana, mut ben) = (Peer::new(), Peer::new());
    let keys = ana.create_midi_channel("Ana's keys");
    let take = ana.start_take(keys, 96_000, 48_000).unwrap();
    assert!(ana.recording_midi());
    deliver(&mut ana, &mut ben);
    assert!(ben.session.channels[&keys].midi);

    let played = phrase();
    for (i, pair) in played.chunks(2).enumerate() {
        ana.push_midi(pair).unwrap();
        deliver(&mut ana, &mut ben);
        // Ben has each note as soon as it is played, while Ana is still recording.
        let live = &ben.midi_takes[&take];
        assert!(!live.lossless);
        assert_eq!(live.events, played[..(i + 1) * 2]);
    }

    ana.end_midi_take(72_000).unwrap();
    deliver(&mut ana, &mut ben);
    let done = &ben.midi_takes[&take];
    assert!(done.lossless);
    assert_eq!(done.events, played);
    let t = &ben.session.channels[&keys].takes[&take];
    assert_eq!(t.author, ana.actor());
    assert_eq!(t.start_sample, 96_000);
    assert_eq!(t.end.unwrap().0, 72_000);
    assert!(ben.takes.is_empty(), "a MIDI take has no audio");
}

#[test]
fn only_voice_messages_travel_and_time_never_runs_backwards() {
    let (mut ana, mut ben) = (Peer::new(), Peer::new());
    let keys = ana.create_midi_channel("keys");
    let take = ana.start_take(keys, 0, 48_000).unwrap();
    ana.push_midi(&[ev(10, [0x90, 60, 90]), ev(11, [0xF8, 0, 0]), ev(5, [0x80, 60, 0]), ev(20, [0xC0, 7, 99])]).unwrap();
    deliver(&mut ana, &mut ben);
    let got = &ben.midi_takes[&take].events;
    assert_eq!(got, &vec![ev(10, [0x90, 60, 90]), ev(10, [0x80, 60, 0]), ev(20, [0xC0, 7, 0])]);
}

#[test]
fn repeated_live_frames_are_not_doubled() {
    let (mut ana, mut ben) = (Peer::new(), Peer::new());
    let keys = ana.create_midi_channel("keys");
    let take = ana.start_take(keys, 0, 48_000).unwrap();
    ana.push_midi(&phrase()[..2]).unwrap();
    let frames: Vec<Frame> = ana.outbox.drain(..).collect();
    for f in frames.iter().chain(frames.iter()) {
        ben.handle(f.clone());
    }
    assert_eq!(ben.midi_takes[&take].events.len(), 2);
}

#[test]
fn published_take_arriving_before_its_end_op_is_adopted() {
    let (mut ana, mut ben) = (Peer::new(), Peer::new());
    let keys = ana.create_midi_channel("keys");
    let take = ana.start_take(keys, 0, 48_000).unwrap();
    ana.push_midi(&phrase()).unwrap();
    ana.end_take().unwrap();
    let mut frames: Vec<Frame> = ana.outbox.drain(..).collect();
    frames.reverse();
    for f in frames {
        ben.handle(f);
    }
    assert!(ben.midi_takes[&take].lossless);
    assert_eq!(ben.midi_takes[&take].events, phrase());
}

#[test]
fn a_forged_event_list_is_not_adopted() {
    let (mut ana, mut ben) = (Peer::new(), Peer::new());
    let keys = ana.create_midi_channel("keys");
    let take = ana.start_take(keys, 0, 48_000).unwrap();
    ana.push_midi(&phrase()).unwrap();
    ana.end_take().unwrap();
    for f in ana.outbox.drain(..) {
        let f = match f {
            Frame::MidiBlob { hash, mut events } => {
                events[0].data[1] = 61; // a wrong note under the signed hash
                Frame::MidiBlob { hash, events }
            }
            other => other,
        };
        ben.handle(f);
    }
    assert!(!ben.midi_takes[&take].lossless, "only the live copy is held");
}

#[test]
fn midi_goes_sealed_inside_a_room() {
    let (mut host, invite) = Peer::create_room(Identity::generate(), "jam");
    let mut guest = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    deliver(&mut host, &mut guest);
    guest.ensure_membership("Ana");
    deliver(&mut guest, &mut host);
    assert_eq!(guest.room_status(), RoomStatus::Member);

    let keys = guest.create_midi_channel("Ana's keys");
    let take = guest.start_take(keys, 0, 44_100).unwrap();
    guest.push_midi(&phrase()[..2]).unwrap();
    assert!(guest.outbox.iter().all(|f| matches!(f, Frame::Sealed { .. })));
    let live_is_not_kept = guest.outbox.iter().any(|f| matches!(f, Frame::Sealed { persist: false, .. }));
    assert!(live_is_not_kept);
    deliver(&mut guest, &mut host);
    assert_eq!(host.midi_takes[&take].events, phrase()[..2]);
    guest.end_take().unwrap();
    deliver(&mut guest, &mut host);
    assert!(host.midi_takes[&take].lossless);
}
