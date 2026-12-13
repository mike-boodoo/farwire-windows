use farwire::audio::{self, SAMPLE_RATE};
use farwire::crdt::{Body, FxKind, Identity, Op, OpId, Outcome, Session};
use farwire::peer::{Frame, Peer};
use rand::seq::SliceRandom;
use rand::SeedableRng;

fn tone(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE as f32;
            0.6 * (2.0 * std::f32::consts::PI * 220.0 * t).sin() + 0.2 * (2.0 * std::f32::consts::PI * 3300.0 * t).sin()
        })
        .collect()
}

/// Delivers everything queued by `from` to `to`.
fn deliver(from: &mut Peer, to: &mut Peer) {
    for f in from.outbox.drain(..) {
        to.handle(f);
    }
}

#[test]
fn b_sees_the_take_live_then_gets_the_lossless_copy() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("vox");
    let take = a.start_take(ch, 96_000, SAMPLE_RATE).unwrap();
    let dry = tone(48_000);

    for (i, chunk) in dry.chunks(480).enumerate() {
        a.push_audio(chunk).unwrap();
        deliver(&mut a, &mut b);
        // B's copy grows chunk by chunk while A is still recording.
        assert_eq!(b.takes[&take].samples.len(), (i + 1) * 480);
    }
    let live = &b.takes[&take];
    assert!(!live.lossless);
    let worst = live.samples.iter().zip(&dry).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    assert!(worst > 0.0 && worst < 0.05, "live copy should be close but lossy, worst error {worst}");

    // Attribution and timeline position travel with the take.
    let t = &b.session.channels[&ch].takes[&take];
    assert_eq!(t.author, a.actor());
    assert_eq!(t.start_sample, 96_000);

    a.end_take().unwrap();
    deliver(&mut a, &mut b);
    assert!(b.takes[&take].lossless);
    assert_eq!(b.takes[&take].samples, dry);
}

#[test]
fn blob_arriving_before_its_end_op_is_still_adopted() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("vox");
    let take = a.start_take(ch, 0, SAMPLE_RATE).unwrap();
    a.push_audio(&tone(4800)).unwrap();
    a.end_take().unwrap();
    let mut frames: Vec<Frame> = a.outbox.drain(..).collect();
    frames.reverse(); // blob, end, audio, start, create
    for f in frames {
        b.handle(f);
    }
    assert!(b.takes[&take].lossless);
    assert_eq!(b.takes[&take].samples, tone(4800));
    assert_eq!(b.session.pending_len(), 0);
}

#[test]
fn only_the_owner_can_record_or_rename() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("A's channel");
    deliver(&mut a, &mut b);

    assert!(b.start_take(ch, 0, SAMPLE_RATE).is_err());
    assert!(b.rename_channel(ch, "mine now").is_err());
    assert!(b.outbox.is_empty(), "rejected actions are never sent");

    // A hostile client that skips its own checks is still refused by everyone else.
    let mallory = Identity::generate();
    let forged = mallory.sign(&Op {
        id: OpId { lamport: 99, actor: mallory.actor(), replica: 0 },
        body: Body::StartTake { channel: ch, start_sample: 0, sample_rate: 48_000 },
    });
    assert!(matches!(a.session.apply(&forged), Outcome::Rejected(_)));
    assert!(a.session.channels[&ch].takes.is_empty());
}

#[test]
fn an_op_claiming_someone_elses_identity_is_rejected() {
    let (a, mallory) = (Identity::generate(), Identity::generate());
    // Mallory signs an op that names A as its author.
    let forged = mallory.sign(&Op {
        id: OpId { lamport: 1, actor: a.actor(), replica: 0 },
        body: Body::CreateChannel { name: "fake".into() },
    });
    let mut s = Session::new();
    assert!(matches!(s.apply(&forged), Outcome::Rejected(_)));
    assert!(s.channels.is_empty());

    // Tampering with a genuine op breaks it too.
    let mut real = a.sign(&Op {
        id: OpId { lamport: 1, actor: a.actor(), replica: 0 },
        body: Body::CreateChannel { name: "real".into() },
    });
    let last = real.payload.len() - 1;
    real.payload[last] ^= 1;
    assert!(matches!(s.apply(&real), Outcome::Rejected(_)));
}

#[test]
fn b_filters_a_channel_and_both_render_the_same_audio() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("guitar");
    let take = a.start_take(ch, 0, SAMPLE_RATE).unwrap();
    a.push_audio(&tone(24_000)).unwrap();
    let mut frames_for_c: Vec<Frame> = a.outbox.clone();
    deliver(&mut a, &mut b);

    // B adds effects mid-take.
    let lp = b.add_fx(ch, FxKind::LowPass, 1.0).unwrap();
    b.set_fx_param(ch, lp, "cutoff_hz", 800.0).unwrap();
    let gain = b.add_fx(ch, FxKind::Gain, 2.0).unwrap();
    b.set_fx_param(ch, gain, "db", -6.0).unwrap();
    frames_for_c.extend(b.outbox.clone());
    deliver(&mut b, &mut a);

    a.push_audio(&tone(24_000)).unwrap();
    a.end_take().unwrap();
    deliver(&mut a, &mut b);

    let chain = a.session.fx_chain(&ch);
    assert_eq!(chain.len(), 2);
    assert_eq!(chain[0].kind, FxKind::LowPass);
    assert!(chain.iter().all(|fx| fx.author == b.actor()), "effects are attributed to B");
    assert_eq!(a.session.channels[&ch].owner, a.actor(), "the channel is still A's");

    let (wet_a, wet_b) = (a.render_print(&take).unwrap(), b.render_print(&take).unwrap());
    assert_eq!(wet_a, wet_b);
    assert_ne!(wet_a, a.takes[&take].samples, "effects changed the sound");
    assert_eq!(a.takes[&take].samples, b.takes[&take].samples, "the dry take is untouched");

    // The low-pass removed the 3.3 kHz component: energy drops well beyond the -6 dB gain.
    let rms = |x: &[f32]| (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt();
    assert!(rms(&wet_a) < rms(&a.takes[&take].samples) * 0.55);

    // A stranger cannot remove B's effect; B (its author) and A (channel owner) can.
    let mut c = Peer::new();
    for f in frames_for_c {
        c.handle(f);
    }
    assert!(c.remove_fx(ch, gain).is_err());
    assert!(b.remove_fx(ch, gain).is_ok());
    deliver(&mut b, &mut a);
    assert_eq!(a.session.fx_chain(&ch).len(), 1);
    assert!(a.remove_fx(ch, lp).is_ok());
}

#[test]
fn monitor_mixes_are_private_and_print_gain_is_shared() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("bass");
    let take = a.start_take(ch, 0, SAMPLE_RATE).unwrap();
    a.push_audio(&tone(4800)).unwrap();
    a.end_take().unwrap();
    deliver(&mut a, &mut b);

    b.set_monitor(ch, 0.0, true).unwrap(); // B mutes it for themselves
    b.set_print_gain(ch, -6.0).unwrap(); // and turns the shared mix down
    deliver(&mut b, &mut a);

    assert!(b.render_monitor(&take).unwrap().iter().all(|s| *s == 0.0));
    let heard_by_a = a.render_monitor(&take).unwrap();
    assert!(heard_by_a.iter().any(|s| *s != 0.0), "B's mute does not silence A");
    assert_eq!(a.render_print(&take), b.render_print(&take));
    let peak = heard_by_a.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let dry_peak = a.takes[&take].samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    assert!((peak / dry_peak - audio::db_to_lin(-6.0)).abs() < 1e-3);
}

#[test]
fn replicas_converge_under_any_delivery_order_with_duplicates() {
    let (mut a, mut b) = (Peer::new(), Peer::new());
    let ch = a.create_channel("keys");
    let mut ops: Vec<Frame> = a.outbox.clone();
    deliver(&mut a, &mut b);

    // Concurrent, conflicting edits made without seeing each other.
    let take = a.start_take(ch, 0, SAMPLE_RATE).unwrap();
    a.push_audio(&tone(480)).unwrap();
    a.end_take().unwrap();
    a.rename_channel(ch, "keys (A)").unwrap();
    a.set_print_gain(ch, -3.0).unwrap();
    let fx_a = a.add_fx(ch, FxKind::HighPass, 1.0).unwrap();
    a.set_fx_param(ch, fx_a, "cutoff_hz", 120.0).unwrap();

    let fx_b = b.add_fx(ch, FxKind::LowPass, 1.0).unwrap(); // same position as A's
    b.set_fx_param(ch, fx_b, "cutoff_hz", 900.0).unwrap();
    b.set_fx_param(ch, fx_b, "cutoff_hz", 1200.0).unwrap();
    b.set_print_gain(ch, -9.0).unwrap();
    b.set_monitor(ch, -2.0, false).unwrap();
    b.remove_fx(ch, fx_b).unwrap();
    let fx_b2 = b.add_fx(ch, FxKind::Gain, 0.5).unwrap();
    b.set_fx_param(ch, fx_b2, "db", 3.0).unwrap();

    let from_a: Vec<Frame> = a.outbox.drain(..).filter(|f| matches!(f, Frame::Op(_))).collect();
    let from_b: Vec<Frame> = b.outbox.drain(..).filter(|f| matches!(f, Frame::Op(_))).collect();
    for f in &from_b {
        a.handle(f.clone());
    }
    for f in &from_a {
        b.handle(f.clone());
    }
    assert_eq!(a.session.channels, b.session.channels);
    assert!(a.session.channels[&ch].takes[&take].end.is_some());
    assert_eq!(a.session.fx_chain(&ch).len(), 2, "A's high-pass and B's gain survive, B's removed low-pass does not");

    ops.extend(from_a);
    ops.extend(from_b);
    let mut rng = rand::rngs::StdRng::seed_from_u64(7);
    for _ in 0..300 {
        let mut scrambled = ops.clone();
        scrambled.extend(ops.choose_multiple(&mut rng, 5).cloned()); // duplicates
        scrambled.shuffle(&mut rng);
        let mut late_joiner = Session::new();
        for f in scrambled {
            if let Frame::Op(op) = f {
                late_joiner.apply(&op);
            }
        }
        assert_eq!(late_joiner.pending_len(), 0);
        assert_eq!(late_joiner.channels, a.session.channels);
    }
}
