//! A farwire producer on the command line: starts a session, prints the invite
//! link, and saves every finished take as a WAV, named by who recorded it.
//!
//!   session RELAY NAME OUT_DIR [SECONDS] [--send-tone HZ SECS]
//!
//! Writes OUT_DIR/invite.txt with the link, and exits after the first finished
//! take from someone else (or after SECONDS, default 120). With `--send-tone`,
//! once someone joins it also records a sine take into its own channel
//! "NAME: tone", streamed in real time. Live MIDI from someone else's MIDI
//! channel is reported note by note, and a finished MIDI take counts as a take.
//! Useful for listening in from a server, and for testing the plugin inside a
//! real DAW or plugin host.

use farwire::audio::SAMPLE_RATE;
use farwire::crdt::Identity;
use farwire::net::Client;
use farwire::peer::Peer;
use farwire::room;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: session RELAY NAME OUT_DIR [SECONDS]");
        std::process::exit(2);
    }
    let (relay, name, out) = (&args[0], &args[1], PathBuf::from(&args[2]));
    let seconds: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(120);
    let tone: Option<(f32, f32)> = args.iter().position(|a| a == "--send-tone").and_then(|i| {
        Some((args.get(i + 1)?.parse().ok()?, args.get(i + 2)?.parse().ok()?))
    });
    std::fs::create_dir_all(&out).expect("create output folder");

    let (mut peer, mut invite) = Peer::create_room(Identity::generate(), &format!("{name}'s session"));
    invite.relay = relay.clone();
    let link = invite.to_link();
    std::fs::write(out.join("invite.txt"), &link).expect("write invite");
    println!("invite: {link}");

    let mut net = Client::connect(relay, &room::room_hex(&invite.room)).expect("connect to relay");
    peer.set_profile(name).unwrap();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut reported_live = std::collections::HashMap::new();
    let mut reported_notes: std::collections::HashMap<farwire::crdt::OpId, usize> = std::collections::HashMap::new();
    let mut members_seen = 1;
    // Sending a tone: (channel, samples sent, start time).
    let mut tone_state: Option<(farwire::crdt::OpId, usize, Instant)> = None;
    let mut tone_done = tone.is_none();
    let mut got_take = false;
    while Instant::now() < deadline {
        if let Err(e) = net.sync(&mut peer) {
            eprintln!("relay connection lost: {e}");
            std::process::exit(1);
        }
        let r = peer.session.room.as_ref().unwrap();
        if r.members.len() != members_seen {
            members_seen = r.members.len();
            for m in r.members.keys().filter(|a| **a != peer.actor()) {
                println!("joined: {}", peer.session.name_of(m));
            }
        }
        if let (Some((hz, secs)), false) = (tone, tone_done) {
            if members_seen > 1 {
                let state = tone_state.get_or_insert_with(|| {
                    let ch = peer.create_channel(&format!("{name}: tone"));
                    peer.start_take(ch, 0, SAMPLE_RATE).unwrap();
                    println!("sending: {hz} Hz tone for {secs}s on \"{name}: tone\"");
                    (ch, 0, Instant::now())
                });
                let total = (secs * SAMPLE_RATE as f32) as usize;
                let due = ((state.2.elapsed().as_secs_f64() * SAMPLE_RATE as f64) as usize).min(total);
                if due > state.1 {
                    let pcm: Vec<f32> = (state.1..due)
                        .map(|i| 0.5 * (2.0 * std::f32::consts::PI * hz * i as f32 / SAMPLE_RATE as f32).sin())
                        .collect();
                    peer.push_audio(&pcm).unwrap();
                    state.1 = due;
                }
                if state.1 >= total {
                    peer.end_take().unwrap();
                    println!("sent: tone take finished");
                    tone_done = true;
                }
            }
        }
        if got_take && tone_done {
            let _ = net.sync(&mut peer);
            std::thread::sleep(Duration::from_millis(500));
            let _ = net.sync(&mut peer);
            return;
        }
        for (ch_id, ch) in &peer.session.channels {
            if ch.owner == peer.actor() {
                continue;
            }
            for (take_id, take) in &ch.takes {
                let Some(audio) = peer.takes.get(take_id) else { continue };
                let secs = audio.samples.len() as f64 / take.sample_rate as f64;
                let last = reported_live.entry(*take_id).or_insert(0.0f64);
                if take.end.is_none() && secs - *last >= 0.5 {
                    *last = secs;
                    println!("live: \"{}\" by {} · {:.1}s received", ch.name.value, peer.session.name_of(&take.author), secs);
                }
                if take.end.is_some() && audio.lossless && !got_take {
                    let rms = (audio.samples.iter().map(|s| s * s).sum::<f32>() / audio.samples.len().max(1) as f32).sqrt();
                    let file = out.join(format!("{}.wav", sanitize(&format!("{} - {}", peer.session.name_of(&take.author), ch.name.value))));
                    write_wav(&file, &audio.samples, take.sample_rate);
                    println!(
                        "take: \"{}\" by {} · {:.2}s at {} Hz · starts at sample {} · rms {:.4} · lossless · saved {}",
                        ch.name.value,
                        peer.session.name_of(&take.author),
                        secs,
                        take.sample_rate,
                        take.start_sample,
                        rms,
                        file.display()
                    );
                    let _ = ch_id;
                    got_take = true;
                }
            }
        }
        for (take_id, midi) in &peer.midi_takes {
            let Some(ch) = peer.session.channels.get(&midi.channel) else { continue };
            if ch.owner == peer.actor() {
                continue;
            }
            let notes: Vec<u8> = midi.events.iter().filter(|e| e.data[0] & 0xF0 == 0x90 && e.data[2] > 0).map(|e| e.data[1]).collect();
            let seen = reported_notes.entry(*take_id).or_insert(0);
            if notes.len() > *seen {
                *seen = notes.len();
                println!("midi: \"{}\" · {} notes received, last {}", ch.name.value, notes.len(), notes[notes.len() - 1]);
            }
            let ended = ch.takes.get(take_id).is_some_and(|t| t.end.is_some());
            if ended && midi.lossless && !got_take {
                println!("midi take: \"{}\" · {} events, {} notes · lossless", ch.name.value, midi.events.len(), notes.len());
                got_take = true;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    eprintln!("timed out after {seconds}s (take received: {got_take}, tone sent: {tone_done})");
    std::process::exit(1);
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || " -_.".contains(c) { c } else { '_' }).collect()
}

fn write_wav(path: &std::path::Path, pcm: &[f32], rate: u32) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: if rate == 0 { SAMPLE_RATE } else { rate },
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).expect("create wav");
    for s in pcm {
        w.write_sample(*s).unwrap();
    }
    w.finalize().unwrap();
}
