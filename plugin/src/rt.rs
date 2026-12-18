//! Everything that runs on the DAW's audio thread.
//!
//! No allocation, no locks, no I/O: recorded audio and MIDI leave through a
//! lock-free ring to the network thread, live audio and live MIDI arrive
//! through others, and finished takes are read from an `ArcSwap` timeline.

use crate::shared::{LiveMidi, MidiBuf, MidiMsg, Mode, Shared, ToNet, CHUNK};
use crate::synth::Synth;
use farwire::midi::{self, HeldNotes};
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Receive MIDI: after a pause this long in someone's playing, the next note is
/// timed afresh from when it arrives. Keeps the delay at the jitter buffer even
/// when the two computers' clocks run at slightly different speeds.
const MIDI_REANCHOR_GAP_SECS: f64 = 1.0;

/// What the audio thread needs to know about the current block.
#[derive(Clone, Copy, Debug)]
pub struct BlockInfo {
    pub mode: Mode,
    pub record: bool,
    pub playing: bool,
    /// Host timeline position in samples, if the host reports one.
    pub pos: Option<i64>,
    /// Live audio to hold back before playing, to ride out network jitter.
    pub jitter_samples: usize,
    /// Receive mode: keep the track's own input and add the remote channel on top.
    /// Receive MIDI mode: pass this track's own MIDI through alongside the remote notes.
    pub input_thru: bool,
    /// Receive MIDI mode: also play the notes on the built-in synth, into this track's
    /// audio, for DAWs that don't route a plugin's MIDI out to an instrument.
    pub preview: bool,
}

pub struct RtState {
    shared: Arc<Shared>,
    to_net: rtrb::Producer<ToNet>,
    live: rtrb::Consumer<f32>,
    live_midi: rtrb::Consumer<LiveMidi>,
    rate: u32,
    recording: bool,
    /// The take being recorded is on a MIDI channel.
    rec_midi: bool,
    /// `free_pos` when the take started, for MIDI positions and the take's length.
    rec_clock0: i64,
    stop_pending: bool,
    stop_len: u64,
    /// Sample counter for hosts that report no transport position.
    free_pos: i64,
    chunk: [f32; CHUNK],
    chunk_len: usize,
    priming: bool,
    was_live: bool,
    scratch: Vec<f32>,

    /// Notes this instance has sent out from someone else's channel and not yet released.
    held: HeldNotes,
    /// Live MIDI: local clock = take position + `midi_base`.
    midi_base: Option<i64>,
    /// The live event `midi_base` was last set for, and the last live event played.
    anchored_at: Option<u64>,
    last_live_at: Option<u64>,
    was_live_midi: bool,
    /// Where the transport should be at the next block, to notice stops, jumps and loops.
    expect_pos: Option<i64>,
    /// Receive MIDI: plays the notes into the track's audio when `BlockInfo::preview` is on,
    /// and keeps track of which keys are down for the window either way.
    synth: Synth,
    synth_l: Vec<f32>,
    synth_r: Vec<f32>,
    synth_on: bool,
}

impl RtState {
    /// Called from `initialize()`, where allocation is allowed.
    pub fn new(
        shared: Arc<Shared>,
        to_net: rtrb::Producer<ToNet>,
        live: rtrb::Consumer<f32>,
        live_midi: rtrb::Consumer<LiveMidi>,
        rate: u32,
        max_block: usize,
    ) -> Self {
        Self {
            shared,
            to_net,
            live,
            live_midi,
            rate,
            recording: false,
            rec_midi: false,
            rec_clock0: 0,
            stop_pending: false,
            stop_len: 0,
            free_pos: 0,
            chunk: [0.0; CHUNK],
            chunk_len: 0,
            priming: true,
            was_live: false,
            scratch: vec![0.0; max_block.max(1)],
            held: HeldNotes::new(),
            midi_base: None,
            anchored_at: None,
            last_live_at: None,
            was_live_midi: false,
            expect_pos: None,
            synth: Synth::default(),
            synth_l: vec![0.0; max_block.max(1)],
            synth_r: vec![0.0; max_block.max(1)],
            synth_on: false,
        }
    }

    pub fn max_block(&self) -> usize {
        self.scratch.len()
    }

    /// `channels` is the track's audio, in place. `gains` holds the monitor gain per sample.
    /// `midi_in` is the MIDI arriving with this block, in time order; what the plugin
    /// sends out (its input passed through, plus anything played from a shared MIDI
    /// channel) is added to `midi_out`, in time order.
    pub fn process(&mut self, channels: &mut [&mut [f32]], info: &BlockInfo, gains: &[f32], midi_in: &[MidiMsg], midi_out: &mut MidiBuf) {
        let n = channels.first().map_or(0, |c| c.len()).min(gains.len());
        self.update_recording(info);
        if self.recording && self.rec_midi {
            let since_start = (self.free_pos - self.rec_clock0).max(0) as u64;
            for m in midi_in.iter().filter(|m| midi::is_voice(&m.data)) {
                if self.to_net.push(ToNet::Midi { at: since_start + m.time as u64, data: m.data }).is_err() {
                    self.shared.midi_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        // MIDI passes through, so the track's own instrument keeps playing; Receive MIDI
        // passes it only when asked to, so the remote player has the instrument to themselves.
        if info.mode != Mode::ReceiveMidi || info.input_thru {
            for m in midi_in {
                if !midi_out.push(m.time, m.data) {
                    self.shared.midi_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        self.play_midi(info, n, midi_out);
        midi_out.sort();

        let mut done = 0;
        // Hosts promise blocks no bigger than max_block, but split anyway rather than fail.
        while done < n {
            let len = (n - done).min(self.scratch.len());
            let pos = info.pos.map(|p| p + done as i64);
            self.process_block(channels, done, len, pos, info, &gains[done..done + len]);
            done += len;
        }
        self.preview(channels, n, info, gains, midi_out);
        self.free_pos += n as i64;
    }

    /// Receive MIDI: the notes going out also play the built-in synth, which shows the
    /// window which keys are down and, with `preview` on, sounds on this track.
    fn preview(&mut self, channels: &mut [&mut [f32]], n: usize, info: &BlockInfo, gains: &[f32], midi_out: &MidiBuf) {
        if info.mode != Mode::ReceiveMidi {
            if self.synth_on {
                self.synth.silence();
                self.synth_on = false;
                self.shared.midi_notes[0].store(0, Ordering::Relaxed);
                self.shared.midi_notes[1].store(0, Ordering::Relaxed);
            }
            return;
        }
        self.synth_on = true;
        let n = n.min(self.synth_l.len());
        let (l, r) = (&mut self.synth_l[..n], &mut self.synth_r[..n]);
        l.fill(0.0);
        r.fill(0.0);
        self.synth.render(l, r, midi_out.as_slice(), self.rate);
        let mask = self.synth.held_mask();
        self.shared.midi_notes[0].store(mask[0], Ordering::Relaxed);
        self.shared.midi_notes[1].store(mask[1], Ordering::Relaxed);
        if !info.preview {
            return;
        }
        match channels {
            [a] => {
                for i in 0..n {
                    a[i] += 0.5 * (l[i] + r[i]) * gains[i];
                }
            }
            [a, b, ..] => {
                for i in 0..n {
                    a[i] += l[i] * gains[i];
                    b[i] += r[i] * gains[i];
                }
            }
            [] => {}
        }
    }

    /// Starts and stops takes. Audio records while Record is on and the DAW plays (or
    /// has no transport); MIDI records whenever Record is on, so you can play live to
    /// someone with the transport stopped.
    fn update_recording(&mut self, info: &BlockInfo) {
        let want = match info.mode {
            Mode::Send if info.record && (info.playing || info.pos.is_none()) => Some(false),
            Mode::SendMidi if info.record => Some(true),
            _ => None,
        };
        self.retry_stop();
        if self.recording && want != Some(self.rec_midi) {
            if !self.rec_midi {
                self.flush_chunk();
            }
            self.recording = false;
            self.stop_pending = true;
            self.stop_len = (self.free_pos - self.rec_clock0).max(0) as u64;
            self.retry_stop();
        }
        if let Some(midi) = want {
            if !self.recording && !self.stop_pending {
                let start = info.pos.unwrap_or(self.free_pos).max(0) as u64;
                if self.to_net.push(ToNet::Start { pos: start, rate: self.rate, midi }).is_ok() {
                    self.recording = true;
                    self.rec_midi = midi;
                    self.rec_clock0 = self.free_pos;
                    self.chunk_len = 0;
                    self.shared.recording.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    fn process_block(&mut self, channels: &mut [&mut [f32]], off: usize, n: usize, pos: Option<i64>, info: &BlockInfo, gains: &[f32]) {
        if self.recording && !self.rec_midi {
            self.capture(channels, off, n);
        }

        if info.mode != Mode::Receive {
            // The track's own audio passes through untouched.
            return;
        }

        let scratch = &mut self.scratch[..n];
        scratch.fill(0.0);
        let live = self.shared.live_active.load(Ordering::Acquire);
        if self.was_live && !live {
            // The take ended: throw away whatever live audio is left; the finished take takes over.
            let left = self.live.slots();
            if let Ok(chunk) = self.live.read_chunk(left) {
                chunk.commit_all();
            }
            self.priming = true;
        }
        self.was_live = live;

        if live {
            let target = info.jitter_samples.max(1);
            let avail = self.live.slots();
            if self.priming && avail >= target {
                self.priming = false;
            }
            // Fallen behind: more is waiting than the jitter buffer allows (a burst after a
            // network stall, or the sender's clock running fast). The DAW records this track
            // as it plays, so late audio is no use: drop it and play from the live edge,
            // keeping the target plus this block so the next block doesn't run dry. The
            // listener is never more than the jitter buffer and half again behind.
            if avail > target + target / 2 + n {
                if let Ok(chunk) = self.live.read_chunk(avail - target - n) {
                    chunk.commit_all();
                    self.shared.live_catchups.fetch_add(1, Ordering::Relaxed);
                }
            }
            if !self.priming {
                let take = n.min(self.live.slots());
                if let Ok(chunk) = self.live.read_chunk(take) {
                    let (a, b) = chunk.as_slices();
                    scratch[..a.len()].copy_from_slice(a);
                    scratch[a.len()..a.len() + b.len()].copy_from_slice(b);
                    chunk.commit_all();
                }
                if take < n {
                    self.shared.underruns.fetch_add(1, Ordering::Relaxed);
                    self.priming = true;
                }
            }
        } else if let (true, Some(pos)) = (info.playing, pos) {
            let timeline = self.shared.timeline.load();
            for clip in &timeline.clips {
                let start = clip.start;
                let end = start + clip.samples.len() as i64;
                let from = pos.max(start);
                let to = (pos + n as i64).min(end);
                if from < to {
                    let dst = (from - pos) as usize..(to - pos) as usize;
                    let src = (from - start) as usize..(to - start) as usize;
                    scratch[dst].copy_from_slice(&clip.samples[src]);
                }
            }
        }

        for ch in channels.iter_mut() {
            let out = &mut ch[off..off + n];
            if !info.input_thru {
                out.fill(0.0);
            }
            for ((o, s), g) in out.iter_mut().zip(scratch.iter()).zip(gains) {
                *o += s * g;
            }
        }
    }

    fn capture(&mut self, channels: &[&mut [f32]], off: usize, n: usize) {
        let inv = 1.0 / channels.len().max(1) as f32;
        for i in off..off + n {
            let mono: f32 = channels.iter().map(|c| c[i]).sum::<f32>() * inv;
            self.chunk[self.chunk_len] = mono;
            self.chunk_len += 1;
            if self.chunk_len == CHUNK {
                self.flush_chunk();
            }
        }
    }

    fn flush_chunk(&mut self) {
        if self.chunk_len == 0 {
            return;
        }
        let msg = ToNet::Audio { len: self.chunk_len as u16, data: self.chunk };
        if self.to_net.push(msg).is_err() {
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.chunk_len = 0;
    }

    /// Receive MIDI: plays someone's MIDI channel out of the plugin, live while they
    /// play and from finished takes in time with the transport otherwise.
    fn play_midi(&mut self, info: &BlockInfo, n: usize, out: &mut MidiBuf) {
        if info.mode != Mode::ReceiveMidi {
            // Switched away: nothing of someone else's may keep sounding.
            while self.live_midi.pop().is_ok() {}
            self.midi_base = None;
            self.expect_pos = None;
            self.was_live_midi = false;
            self.release(out);
            return;
        }
        let live = self.shared.live_midi_active.load(Ordering::Acquire);
        if live != self.was_live_midi {
            self.release(out);
            self.midi_base = None;
        }
        self.was_live_midi = live;

        let clock = self.free_pos;
        let jitter = info.jitter_samples as i64;
        let gap = (MIDI_REANCHOR_GAP_SECS * self.rate as f64) as u64;
        while let Ok(next) = self.live_midi.peek() {
            let (at, data) = match *next {
                LiveMidi::Reset => {
                    let _ = self.live_midi.pop();
                    self.release(out);
                    self.midi_base = None;
                    self.anchored_at = None;
                    self.last_live_at = None;
                    continue;
                }
                LiveMidi::Event { at, data } => (at, data),
            };
            // Time the first note, and the first after a pause, from when it arrives.
            let after_pause = self.last_live_at.map_or(true, |last| at.saturating_sub(last) > gap);
            if self.midi_base.is_none() || (after_pause && self.anchored_at != Some(at)) {
                self.midi_base = Some(clock + jitter - at as i64);
                self.anchored_at = Some(at);
            }
            let base = self.midi_base.expect("set above");
            let mut when = at as i64 + base - clock;
            if when >= n as i64 {
                break; // not due yet
            }
            if when < 0 {
                // Later than the jitter buffer allows: play it now, and keep the rest in step with it.
                self.midi_base = Some(base - when);
                self.shared.underruns.fetch_add(1, Ordering::Relaxed);
                when = 0;
            }
            let _ = self.live_midi.pop();
            self.last_live_at = Some(at);
            self.emit(out, when as u32, data);
        }

        match (info.playing, info.pos) {
            (true, Some(pos)) => {
                if self.expect_pos != Some(pos) && !live {
                    self.release(out); // started, jumped or looped
                }
                self.expect_pos = Some(pos + n as i64);
                if live {
                    return; // the player is playing right now: their live notes win
                }
                let timeline = self.shared.timeline.load();
                for clip in &timeline.midi {
                    let lo = pos - clip.start;
                    let hi = lo + n as i64;
                    if hi <= 0 {
                        continue;
                    }
                    let first = clip.events.partition_point(|e| (e.at as i64) < lo);
                    for e in &clip.events[first..] {
                        if e.at as i64 >= hi {
                            break;
                        }
                        self.emit(out, (e.at as i64 - lo) as u32, e.data);
                    }
                }
            }
            _ => {
                if self.expect_pos.take().is_some() && !live {
                    self.release(out); // the transport stopped
                }
            }
        }
    }

    fn emit(&mut self, out: &mut MidiBuf, time: u32, data: [u8; 3]) {
        if out.push(time, data) {
            self.held.track(&data);
        } else {
            self.shared.midi_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Note offs, at the start of the block, for everything still sounding.
    fn release(&mut self, out: &mut MidiBuf) {
        if self.held.any() {
            self.held.release(|data| out.push(0, data));
        }
    }

    /// The stop message must not be lost, so it is retried until the ring has room.
    fn retry_stop(&mut self) {
        if self.stop_pending && self.to_net.push(ToNet::Stop { len: self.stop_len }).is_ok() {
            self.stop_pending = false;
            self.shared.recording.store(false, Ordering::Relaxed);
        }
    }
}

/// Ring sizes for a given sample rate.
pub fn ring_sizes(rate: u32) -> (usize, usize) {
    let to_net = (rate as usize * 10) / CHUNK; // ~10 s of recorded audio
    let live = rate as usize * 4; // 4 s of live audio
    (to_net.max(64), live.max(4096))
}

/// Live MIDI messages the network thread can queue for the audio thread.
pub const LIVE_MIDI_RING: usize = 16_384;

/// MIDI messages one block may send out. Hosts handle far more than anyone plays.
pub const MIDI_OUT_CAPACITY: usize = 4096;
