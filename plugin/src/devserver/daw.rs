//! A virtual DAW: one producer's computer, as far as farwire can tell.
//!
//! It has its own identity (every farwire instance in it signs as the same person,
//! as on a real machine), a virtual audio driver that runs blocks in real time at
//! its own sample rate and block size, a transport, and a mixer: tracks with a
//! source, a chain of farwire instances, fader, pan, mute, solo and meters, summed
//! to a master bus that the browser can listen to.
//!
//! MIDI flows the way it does in a DAW: a track's MIDI input (the browser's
//! keyboard) goes through its farwire inserts in order, and whatever comes out the
//! end plays the track's instrument, if it has one.

use farwire::crdt::Identity;
use crate::synth::Synth;
use crate::host::{new_midi_out, Running};
use crate::rt::BlockInfo;
use crate::shared::{Config, MidiBuf, Mode, Shared};
use parking_lot::{Mutex, RwLock};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An f32 that two threads can share without a lock.
#[derive(Default)]
pub struct AtomicF32(AtomicU32);
impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
}

pub fn db_to_gain(db: f32) -> f32 {
    if db <= -96.0 {
        0.0
    } else {
        10f32.powf(db / 20.0)
    }
}

/// What feeds a track before its inserts: a live input (tone, noise) runs all the
/// time, like a microphone; a clip (WAV file, click) plays from the timeline while
/// the transport runs.
#[derive(Clone)]
pub enum Source {
    Silence,
    Tone { freq: f32, level_db: f32 },
    Noise { level_db: f32 },
    /// A metronome on the transport: an accent on each bar's first beat.
    Click { level_db: f32 },
    /// A WAV file as a clip at the start of the timeline, looped; stereo, resampled to the DAW's rate.
    Wav { path: String, frames: Arc<[[f32; 2]]> },
}

impl Source {
    pub fn kind(&self) -> &'static str {
        match self {
            Source::Silence => "silence",
            Source::Tone { .. } => "tone",
            Source::Noise { .. } => "noise",
            Source::Click { .. } => "click",
            Source::Wav { .. } => "wav",
        }
    }

    /// Loads a WAV file, mixed or spread to stereo and resampled (linearly) to `rate`.
    pub fn load_wav(path: &str, rate: u32) -> Result<Source, String> {
        let mut r = hound::WavReader::open(path).map_err(|e| format!("{path}: {e}"))?;
        let spec = r.spec();
        let ch = spec.channels.max(1) as usize;
        let samples: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>().map_err(|e| e.to_string())?,
            hound::SampleFormat::Int => {
                let scale = 1.0 / (1u64 << (spec.bits_per_sample.max(1) - 1)) as f32;
                r.samples::<i32>().map(|s| s.map(|v| v as f32 * scale)).collect::<Result<_, _>>().map_err(|e| e.to_string())?
            }
        };
        let src: Vec<[f32; 2]> = samples.chunks(ch).map(|f| if ch == 1 { [f[0], f[0]] } else { [f[0], f[1]] }).collect();
        if src.is_empty() {
            return Err(format!("{path}: no audio"));
        }
        let ratio = spec.sample_rate as f64 / rate as f64;
        let out_len = ((src.len() as f64) / ratio).floor().max(1.0) as usize;
        let frames: Vec<[f32; 2]> = (0..out_len)
            .map(|i| {
                let x = i as f64 * ratio;
                let j = x.floor() as usize;
                let t = (x - j as f64) as f32;
                let a = src[j.min(src.len() - 1)];
                let b = src[(j + 1).min(src.len() - 1)];
                [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]
            })
            .collect();
        Ok(Source::Wav { path: path.to_string(), frames: frames.into() })
    }
}

/// A farwire instance's parameters, as a DAW would automate them.
pub struct PluginParams {
    mode: AtomicU8,
    pub record: AtomicBool,
    pub monitor_db: AtomicF32,
    pub jitter_ms: AtomicU32,
    pub input_thru: AtomicBool,
    pub bypass: AtomicBool,
    /// Receive mode: pick the first channel someone else owns, until one is picked by hand.
    pub auto_receive: AtomicBool,
}

impl PluginParams {
    fn new(mode: Mode) -> Self {
        let p = Self {
            mode: AtomicU8::new(0),
            record: AtomicBool::new(false),
            monitor_db: AtomicF32::new(0.0),
            jitter_ms: AtomicU32::new(80),
            input_thru: AtomicBool::new(false),
            bypass: AtomicBool::new(false),
            auto_receive: AtomicBool::new(true),
        };
        p.set_mode(mode);
        p
    }
    pub fn mode(&self) -> Mode {
        match self.mode.load(Ordering::Relaxed) {
            1 => Mode::Receive,
            2 => Mode::SendMidi,
            3 => Mode::ReceiveMidi,
            _ => Mode::Send,
        }
    }
    pub fn set_mode(&self, m: Mode) {
        let v = match m {
            Mode::Send => 0,
            Mode::Receive => 1,
            Mode::SendMidi => 2,
            Mode::ReceiveMidi => 3,
        };
        self.mode.store(v, Ordering::Relaxed)
    }
}

/// One farwire instance on a track.
pub struct Plugin {
    pub id: u32,
    pub shared: Arc<Shared>,
    pub config: Arc<RwLock<Config>>,
    pub params: Arc<PluginParams>,
    running: Running,
    gains: Vec<f32>,
}

pub struct Track {
    pub id: u32,
    pub name: String,
    pub source: Source,
    pub gain_db: f32,
    /// -1 (left) to 1 (right).
    pub pan: f32,
    pub mute: bool,
    pub solo: bool,
    /// Peak per side, falling back over about a second.
    pub peak: [f32; 2],
    pub plugins: Vec<Plugin>,
    /// MIDI from the browser's keyboard, played at the start of the next block.
    pub keys: Vec<[u8; 3]>,
    /// A built-in synth after the inserts plays the MIDI that comes out of them.
    pub instrument: bool,
    synth: Synth,
    /// The MIDI between one insert and the next.
    midi_a: MidiBuf,
    midi_b: MidiBuf,
    phase: f64,
    rng: u32,
    l: Vec<f32>,
    r: Vec<f32>,
}

impl Track {
    /// Notes the instrument is playing.
    pub fn sounding(&self) -> Vec<u8> {
        if self.instrument {
            self.synth.sounding()
        } else {
            Vec::new()
        }
    }
}

pub struct Mixer {
    pub tracks: Vec<Track>,
    pub master_db: f32,
    pub master_peak: [f32; 2],
}

/// The master bus as 16-bit stereo for a browser that is listening.
pub struct Monitor {
    buf: VecDeque<[i16; 2]>,
    /// Frames ever written; the newest frame in `buf` is `written - 1`.
    written: u64,
    listening_until: Instant,
}

pub struct Daw {
    pub id: u32,
    pub name: Mutex<String>,
    /// The producer's name: what farwire instances here show on their takes.
    pub person: String,
    pub rate: u32,
    pub block: usize,
    secret: [u8; 32],
    relay: Mutex<String>,
    pub playing: AtomicBool,
    pub pos: AtomicI64,
    pub bpm: AtomicF32,
    /// Time spent rendering a block, as a share of the block's length.
    pub load: AtomicF32,
    /// Blocks the driver fell too far behind to render in time.
    pub xruns: AtomicU64,
    pub mixer: Mutex<Mixer>,
    pub monitor: Mutex<Monitor>,
    next_id: AtomicU32,
    stop: AtomicBool,
}

impl Daw {
    /// Creates the DAW and starts its audio driver.
    pub fn start(id: u32, name: String, person: String, rate: u32, block: usize, relay: String) -> Arc<Daw> {
        let daw = Arc::new(Daw {
            id,
            name: Mutex::new(name),
            person,
            rate: rate.clamp(8_000, 192_000),
            block: block.clamp(16, 8192),
            secret: Identity::generate().secret(),
            relay: Mutex::new(relay),
            playing: AtomicBool::new(false),
            pos: AtomicI64::new(0),
            bpm: AtomicF32::new(120.0),
            load: AtomicF32::new(0.0),
            xruns: AtomicU64::new(0),
            mixer: Mutex::new(Mixer { tracks: Vec::new(), master_db: 0.0, master_peak: [0.0; 2] }),
            monitor: Mutex::new(Monitor { buf: VecDeque::new(), written: 0, listening_until: Instant::now() }),
            next_id: AtomicU32::new(1),
            stop: AtomicBool::new(false),
        });
        let d = daw.clone();
        let _ = std::thread::Builder::new().name(format!("daw-{id}-audio")).spawn(move || d.drive());
        daw
    }

    /// Stops the driver. The tracks, and the farwire instances on them, go when the last reference does.
    /// This producer's identity, as the session lists it: what every farwire instance
    /// in this DAW signs with.
    pub fn identity_short(&self) -> String {
        farwire::crdt::short_id(&Identity::from_secret(&self.secret).actor())
    }

    /// Every farwire instance in this DAW joins the session behind an invite link or
    /// code (one a plugin in a real DAW shows), leaving whatever session it was in.
    pub fn join_all(&self, link: &str) {
        for t in self.mixer.lock().tracks.iter() {
            for p in &t.plugins {
                p.config.write().clear_channels();
                p.shared.send(crate::shared::Cmd::Join(link.to_string()));
            }
        }
    }

    pub fn shut_down(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.mixer.lock().tracks.clear();
    }

    pub fn relay(&self) -> String {
        self.relay.lock().clone()
    }

    fn next_id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn add_track(&self, name: &str, source: Source) -> u32 {
        self.add_track_with(name, source, false)
    }

    /// A track, optionally with the built-in instrument after its inserts.
    pub fn add_track_with(&self, name: &str, source: Source, instrument: bool) -> u32 {
        let id = self.next_id();
        let name = if name.trim().is_empty() { format!("Track {id}") } else { name.trim().to_string() };
        let track = Track {
            id,
            name,
            source,
            gain_db: 0.0,
            pan: 0.0,
            mute: false,
            solo: false,
            peak: [0.0; 2],
            plugins: Vec::new(),
            keys: Vec::new(),
            instrument,
            synth: Synth::default(),
            midi_a: new_midi_out(),
            midi_b: new_midi_out(),
            phase: 0.0,
            rng: 0x9E37_79B9 ^ id,
            l: vec![0.0; self.block],
            r: vec![0.0; self.block],
        };
        self.mixer.lock().tracks.push(track);
        id
    }

    /// Puts a new farwire instance at the end of a track's insert chain, activated
    /// the way a DAW activates a plugin: at this DAW's sample rate and block size.
    pub fn add_plugin(&self, track: u32, mode: Mode) -> Result<u32, String> {
        let track_name = {
            let m = self.mixer.lock();
            m.tracks.iter().find(|t| t.id == track).map(|t| t.name.clone()).ok_or("no such track")?
        };
        let shared = Shared::new();
        let config = Arc::new(RwLock::new(Config {
            relay: self.relay(),
            display_name: self.person.clone(),
            channel_name: format!("{}: {}", self.person, track_name),
            ..Config::default()
        }));
        let params = Arc::new(PluginParams::new(mode));
        let p = params.clone();
        let running = Running::start(shared.clone(), config.clone(), Box::new(move || p.mode()), Identity::from_secret(&self.secret), self.rate, self.block)
            .ok_or("could not start farwire's network thread")?;
        let id = self.next_id();
        let plugin = Plugin { id, shared, config, params, running, gains: vec![1.0; self.block] };
        let mut m = self.mixer.lock();
        let t = m.tracks.iter_mut().find(|t| t.id == track).ok_or("the track was removed")?;
        t.plugins.push(plugin);
        Ok(id)
    }

    /// The audio driver: renders a block every `block / rate` seconds, against the
    /// clock, so a late block is followed at once by the next one.
    fn drive(self: Arc<Self>) {
        let period = Duration::from_secs_f64(self.block as f64 / self.rate as f64);
        // Coarse OS timers (about 16 ms on Windows) wake late; only count a block as
        // lost when the driver is well past that.
        let too_late = (period * 4).max(Duration::from_millis(60));
        let mut ml = vec![0.0f32; self.block];
        let mut mr = vec![0.0f32; self.block];
        let mut next = Instant::now();
        while !self.stop.load(Ordering::Relaxed) {
            let t0 = Instant::now();
            self.render(&mut ml, &mut mr);
            let load = t0.elapsed().as_secs_f32() / period.as_secs_f32();
            self.load.set(self.load.get() * 0.95 + load * 0.05);
            next += period;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else if now - next > too_late {
                self.xruns.fetch_add(1, Ordering::Relaxed);
                next = now;
            }
        }
    }

    fn render(&self, ml: &mut [f32], mr: &mut [f32]) {
        let n = self.block;
        let rate = self.rate;
        let playing = self.playing.load(Ordering::Relaxed);
        let pos = self.pos.load(Ordering::Relaxed);
        let bpm = self.bpm.get().clamp(20.0, 400.0);
        let decay = (-(n as f32) / rate as f32 * 6.0).exp(); // about -50 dB per second
        ml.fill(0.0);
        mr.fill(0.0);
        let mut m = self.mixer.lock();
        let any_solo = m.tracks.iter().any(|t| t.solo);
        for t in m.tracks.iter_mut() {
            t.fill(n, rate, playing, pos, bpm);
            t.midi_a.clear();
            for data in t.keys.drain(..) {
                t.midi_a.push(0, data);
            }
            for p in t.plugins.iter_mut() {
                if p.params.bypass.load(Ordering::Relaxed) {
                    continue; // a bypassed insert passes MIDI through too
                }
                let info = BlockInfo {
                    mode: p.params.mode(),
                    record: p.params.record.load(Ordering::Relaxed),
                    playing,
                    pos: Some(pos),
                    jitter_samples: (p.params.jitter_ms.load(Ordering::Relaxed) as u64 * rate as u64 / 1000) as usize,
                    input_thru: p.params.input_thru.load(Ordering::Relaxed),
                    // The track's Instrument plays what comes out, as in a DAW.
                    preview: false,
                };
                let g = db_to_gain(p.params.monitor_db.get());
                p.gains[..n].fill(g);
                t.midi_b.clear();
                p.running.process(&mut [&mut t.l[..n], &mut t.r[..n]], &info, &p.gains[..n], t.midi_a.as_slice(), &mut t.midi_b);
                std::mem::swap(&mut t.midi_a, &mut t.midi_b);
            }
            if t.instrument {
                t.synth.render(&mut t.l[..n], &mut t.r[..n], t.midi_a.as_slice(), rate);
            }
            let g = db_to_gain(t.gain_db);
            let (gl, gr) = (g * (1.0 - t.pan).min(1.0), g * (1.0 + t.pan).min(1.0));
            let audible = !t.mute && (!any_solo || t.solo);
            let mut pk = [0.0f32; 2];
            for i in 0..n {
                let (l, r) = (t.l[i] * gl, t.r[i] * gr);
                pk[0] = pk[0].max(l.abs());
                pk[1] = pk[1].max(r.abs());
                if audible {
                    ml[i] += l;
                    mr[i] += r;
                }
            }
            t.peak = [pk[0].max(t.peak[0] * decay), pk[1].max(t.peak[1] * decay)];
        }
        let g = db_to_gain(m.master_db);
        let mut pk = [0.0f32; 2];
        for i in 0..n {
            ml[i] *= g;
            mr[i] *= g;
            pk[0] = pk[0].max(ml[i].abs());
            pk[1] = pk[1].max(mr[i].abs());
        }
        m.master_peak = [pk[0].max(m.master_peak[0] * decay), pk[1].max(m.master_peak[1] * decay)];
        drop(m);
        if playing {
            self.pos.fetch_add(n as i64, Ordering::Relaxed);
        }

        let mut mon = self.monitor.lock();
        if Instant::now() < mon.listening_until {
            let cap = rate as usize * 2;
            for i in 0..n {
                let s = |x: f32| (x.clamp(-1.0, 1.0) * 32767.0) as i16;
                mon.buf.push_back([s(ml[i]), s(mr[i])]);
            }
            while mon.buf.len() > cap {
                mon.buf.pop_front();
            }
        } else {
            mon.buf.clear();
        }
        mon.written += n as u64;
    }

    /// Master-bus audio for a listening browser: frames from `from` on (or the last
    /// quarter second, if `from` is older than what is kept or 0), as interleaved
    /// little-endian i16, plus the frame number to ask from next time. Asking keeps
    /// the monitor on for another two seconds.
    pub fn listen(&self, from: u64) -> (Vec<u8>, u64) {
        let mut mon = self.monitor.lock();
        mon.listening_until = Instant::now() + Duration::from_secs(2);
        let oldest = mon.written - mon.buf.len() as u64;
        let start = if from == 0 || from < oldest || from > mon.written { mon.written.saturating_sub(self.rate as u64 / 4).max(oldest) } else { from };
        let skip = (start - oldest) as usize;
        let mut out = Vec::with_capacity((mon.buf.len() - skip) * 4);
        for f in mon.buf.iter().skip(skip) {
            out.extend_from_slice(&f[0].to_le_bytes());
            out.extend_from_slice(&f[1].to_le_bytes());
        }
        (out, mon.written)
    }
}

impl Track {
    fn fill(&mut self, n: usize, rate: u32, playing: bool, pos: i64, bpm: f32) {
        let (l, r) = (&mut self.l[..n], &mut self.r[..n]);
        match &self.source {
            Source::Silence => {
                l.fill(0.0);
                r.fill(0.0);
            }
            Source::Tone { freq, level_db } => {
                let a = db_to_gain(*level_db);
                let step = *freq as f64 / rate as f64;
                for i in 0..n {
                    let v = a * (self.phase * std::f64::consts::TAU).sin() as f32;
                    l[i] = v;
                    r[i] = v;
                    self.phase = (self.phase + step).fract();
                }
            }
            Source::Noise { level_db } => {
                let a = db_to_gain(*level_db);
                for i in 0..n {
                    self.rng ^= self.rng << 13;
                    self.rng ^= self.rng >> 17;
                    self.rng ^= self.rng << 5;
                    let v = a * (self.rng as f32 / u32::MAX as f32 * 2.0 - 1.0);
                    l[i] = v;
                    r[i] = v;
                }
            }
            Source::Click { level_db } => {
                let a = db_to_gain(*level_db);
                let beat = (rate as f64 * 60.0 / bpm as f64).max(1.0);
                for i in 0..n {
                    let v = if playing && pos >= 0 {
                        let p = (pos + i as i64) as f64;
                        let k = (p / beat).floor();
                        let since = (p - k * beat) / rate as f64; // seconds since the beat
                        let freq = if k as i64 % 4 == 0 { 1500.0 } else { 1000.0 };
                        if since < 0.03 {
                            a * ((since * freq * std::f64::consts::TAU).sin() * (-since * 150.0).exp()) as f32
                        } else {
                            0.0
                        }
                    } else {
                        0.0
                    };
                    l[i] = v;
                    r[i] = v;
                }
            }
            Source::Wav { frames, .. } => {
                let len = frames.len() as i64;
                for i in 0..n {
                    let f = if playing && pos >= 0 { frames[((pos + i as i64) % len) as usize] } else { [0.0, 0.0] };
                    l[i] = f[0];
                    r[i] = f[1];
                }
            }
        }
    }
}
