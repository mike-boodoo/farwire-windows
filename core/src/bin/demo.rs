//! Two producers over a real TCP relay.
//! A owns a channel and records two seconds; B watches the take arrive live,
//! puts a low-pass and a gain on it, then both render the result.

use farwire::audio::{self, SAMPLE_RATE};
use farwire::crdt::{FxKind, OpId};
use farwire::net::{run_relay, Client};
use farwire::peer::Peer;
use std::net::TcpListener;
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

const CHUNK: usize = 480; // 10 ms

fn source(n: usize) -> Vec<f32> {
    // A plucked, bright saw-ish note so the low-pass is audible.
    (0..n)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE as f32;
            let env = (-(t % 0.5) * 6.0).exp();
            let f = [110.0, 165.0, 220.0, 146.8][(t / 0.5) as usize % 4];
            let saw: f32 = (1..12).map(|h| (2.0 * std::f32::consts::PI * f * h as f32 * t).sin() / h as f32).sum();
            0.5 * env * saw
        })
        .collect()
}

fn write_wav(path: &str, pcm: &[f32]) {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };
    let mut w = hound::WavWriter::create(path, spec).expect("create wav");
    for s in pcm {
        w.write_sample(*s).unwrap();
    }
    w.finalize().unwrap();
}

use farwire::crdt::short_id as short;

fn main() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    thread::spawn(move || run_relay(listener, None));

    let (take_tx, take_rx) = channel::<(OpId, [u8; 32])>();
    let addr_a = addr.clone();

    let a = thread::spawn(move || {
        let mut net = Client::connect(&addr_a, "session-1").unwrap();
        let mut me = Peer::new();
        println!("[A {}] joined", short(&me.actor()));
        let ch = me.create_channel("A: guitar");
        net.sync(&mut me).unwrap();
        thread::sleep(Duration::from_millis(200));

        let dry = source(SAMPLE_RATE as usize * 2);
        let take = me.start_take(ch, 0, SAMPLE_RATE).unwrap();
        println!("[A] recording on \"A: guitar\"");
        for chunk in dry.chunks(CHUNK) {
            me.push_audio(chunk).unwrap();
            net.sync(&mut me).unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        me.end_take().unwrap();
        net.sync(&mut me).unwrap();
        println!("[A] take ended, lossless audio sent");

        // Wait for B's effects to arrive, then render with them.
        let deadline = Instant::now() + Duration::from_secs(5);
        while me.session.fx_chain(&ch).len() < 2 && Instant::now() < deadline {
            net.sync(&mut me).unwrap();
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(300));
        net.sync(&mut me).unwrap();
        for fx in me.session.fx_chain(&ch) {
            println!("[A] sees {:?} {:?} added by {}", fx.kind, fx.params, short(&fx.author));
        }
        let wet = me.render_print(&take).unwrap();
        write_wav("a_dry.wav", &me.takes[&take].samples);
        write_wav("a_hears_b_fx.wav", &wet);
        take_tx.send((take, audio::hash_pcm(&wet))).unwrap();
    });

    let b = thread::spawn(move || {
        let mut net = Client::connect(&addr, "session-1").unwrap();
        let mut me = Peer::new();
        println!("[B {}] joined", short(&me.actor()));
        let mut fx_added = false;
        let mut shown = 0usize;
        let deadline = Instant::now() + Duration::from_secs(10);
        let take = loop {
            net.sync(&mut me).unwrap();
            let live = me.takes.iter().next().map(|(id, t)| (*id, t.channel, t.samples.len(), t.lossless));
            if let Some((take, ch, len, lossless)) = live {
                let secs = len / (SAMPLE_RATE as usize / 2);
                if secs > shown && !lossless {
                    shown = secs;
                    let bars: String = audio::peaks(&me.takes[&take].samples, SAMPLE_RATE as usize / 16)
                        .iter()
                        .map(|p| [' ', '.', ':', '|', '#'][((p * 10.0) as usize).min(4)])
                        .collect();
                    let owner = me.session.channels[&ch].owner;
                    println!("[B] live from {} {:.1}s [{bars}]", short(&owner), len as f32 / SAMPLE_RATE as f32);
                }
                if !fx_added && len > SAMPLE_RATE as usize / 2 {
                    let lp = me.add_fx(ch, FxKind::LowPass, 1.0).unwrap();
                    me.set_fx_param(ch, lp, "cutoff_hz", 700.0).unwrap();
                    let g = me.add_fx(ch, FxKind::Gain, 2.0).unwrap();
                    me.set_fx_param(ch, g, "db", 4.0).unwrap();
                    fx_added = true;
                    println!("[B] added low-pass 700 Hz and +4 dB while A is still recording");
                }
                if lossless {
                    println!("[B] live copy replaced by A's lossless take");
                    break take;
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for the take");
            thread::sleep(Duration::from_millis(5));
        };
        let wet = me.render_print(&take).unwrap();
        write_wav("b_render.wav", &wet);
        (take, audio::hash_pcm(&wet))
    });

    let (b_take, b_hash) = b.join().unwrap();
    a.join().unwrap();
    let (a_take, a_hash) = take_rx.recv().unwrap();
    assert_eq!(a_take, b_take);
    assert_eq!(a_hash, b_hash, "both producers must render identical audio");
    println!("OK: A and B rendered identical audio ({})", blake3::Hash::from(a_hash).to_hex());
    println!("wrote a_dry.wav, a_hears_b_fx.wav, b_render.wav");
}
