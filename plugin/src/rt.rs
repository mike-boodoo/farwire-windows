//! Everything that runs on the DAW's audio thread.
//!
//! No allocation, no locks, no I/O: recorded audio leaves through a lock-free
//! ring to the network thread, live audio arrives through another, and
//! finished takes are read from an `ArcSwap` timeline.

use crate::shared::{Mode, Shared, ToNet, CHUNK};
use std::sync::atomic::Ordering;
use std::sync::Arc;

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
    pub input_thru: bool,
}

pub struct RtState {
    shared: Arc<Shared>,
    to_net: rtrb::Producer<ToNet>,
    live: rtrb::Consumer<f32>,
    rate: u32,
    recording: bool,
    stop_pending: bool,
    /// Sample counter for hosts that report no transport position.
    free_pos: i64,
    chunk: [f32; CHUNK],
    chunk_len: usize,
    priming: bool,
    was_live: bool,
    scratch: Vec<f32>,
}

impl RtState {
    /// Called from `initialize()`, where allocation is allowed.
    pub fn new(shared: Arc<Shared>, to_net: rtrb::Producer<ToNet>, live: rtrb::Consumer<f32>, rate: u32, max_block: usize) -> Self {
        Self {
            shared,
            to_net,
            live,
            rate,
            recording: false,
            stop_pending: false,
            free_pos: 0,
            chunk: [0.0; CHUNK],
            chunk_len: 0,
            priming: true,
            was_live: false,
            scratch: vec![0.0; max_block.max(1)],
        }
    }

    pub fn max_block(&self) -> usize {
        self.scratch.len()
    }

    /// `channels` is the track's audio, in place. `gains` holds the monitor gain per sample.
    pub fn process(&mut self, channels: &mut [&mut [f32]], info: &BlockInfo, gains: &[f32]) {
        let n = channels.first().map_or(0, |c| c.len()).min(gains.len());
        let mut done = 0;
        // Hosts promise blocks no bigger than max_block, but split anyway rather than fail.
        while done < n {
            let len = (n - done).min(self.scratch.len());
            let pos = info.pos.map(|p| p + done as i64);
            self.process_block(channels, done, len, pos, info, &gains[done..done + len]);
            done += len;
        }
        self.free_pos += n as i64;
    }

    fn process_block(&mut self, channels: &mut [&mut [f32]], off: usize, n: usize, pos: Option<i64>, info: &BlockInfo, gains: &[f32]) {
        let want_record = info.mode == Mode::Send && info.record && (info.playing || pos.is_none());
        self.retry_stop();

        if want_record && !self.recording && !self.stop_pending {
            let start = pos.unwrap_or(self.free_pos + off as i64).max(0) as u64;
            if self.to_net.push(ToNet::Start { pos: start, rate: self.rate }).is_ok() {
                self.recording = true;
                self.chunk_len = 0;
                self.shared.recording.store(true, Ordering::Relaxed);
            }
        }
        if self.recording {
            if want_record {
                self.capture(channels, off, n);
            } else {
                self.flush_chunk();
                self.recording = false;
                self.stop_pending = true;
                self.retry_stop();
            }
        }

        if info.mode == Mode::Send {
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
            // If the buffer has grown well past the target (a burst after a stall), skip ahead,
            // keeping this block plus the target so the next block doesn't run dry.
            if avail > target * 3 + n {
                if let Ok(chunk) = self.live.read_chunk(avail - target - n) {
                    chunk.commit_all();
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

    /// The stop message must not be lost, so it is retried until the ring has room.
    fn retry_stop(&mut self) {
        if self.stop_pending && self.to_net.push(ToNet::Stop).is_ok() {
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
