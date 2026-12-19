//! Plays someone's live stream on the audio thread without clicks and without
//! letting the delay grow.
//!
//! The network thread fills a ring with the live audio as it arrives; this reads it
//! one block at a time. The delay is pinned to the jitter buffer: playback starts
//! once that much audio is waiting, and whenever more is waiting than that, it
//! catches up by dropping samples, so it never drifts further behind. Every change
//! is smoothed rather than cut, which is what made dropouts and skips click:
//!
//! - **A little behind** (more than one block over the jitter buffer): it reads up to
//!   1% faster, interpolating between samples, until it is back at the jitter
//!   buffer. Samples are dropped evenly, a few per block, with no cut.
//! - **Far behind** (more than half the jitter buffer over it, after a burst): it
//!   jumps to the live edge, crossfading the old audio into the new over a few
//!   milliseconds.
//! - **Runs dry**: the last few milliseconds before the gap fade out, the gap is
//!   silent, and when the jitter buffer has refilled the audio fades back in.
//!
//! It only looks at how much audio is waiting, never at where it came from, so it
//! works the same for audio through a relay or straight from a peer. No allocation,
//! no locks.

/// How long fades and crossfades last.
const FADE_SECONDS: f64 = 0.004;
/// The most it speeds up to catch up: 1%, about a sixth of a semitone, while it lasts.
const MAX_SPEEDUP: f64 = 0.01;

/// What happened in a block, for the window's counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveEvents {
    /// The stream ran dry: it faded out and waits for the jitter buffer to refill.
    pub ran_dry: bool,
    /// It was far behind and crossfaded to the live edge.
    pub skipped: bool,
}

pub struct LivePlayer {
    fade: usize,
    /// Playing, as opposed to waiting for the jitter buffer to fill (at the start of a
    /// take, and after running dry).
    playing: bool,
    /// How far into the fade-in it is; `fade` once fully in.
    faded_in: usize,
    /// Fractional read position while catching up gently.
    phase: f64,
    /// Samples looked at in the ring for this block.
    pull: Vec<f32>,
    /// The audio being faded out during a skip.
    old: Vec<f32>,
    /// The last `fade` samples played, to continue the waveform into a gap.
    recent: Vec<f32>,
}

impl LivePlayer {
    pub fn new(rate: u32, max_block: usize) -> Self {
        let fade = ((rate as f64 * FADE_SECONDS) as usize).max(1);
        let max_block = max_block.max(1);
        Self {
            fade,
            playing: false,
            faded_in: 0,
            phase: 0.0,
            pull: vec![0.0; max_block * 2 + 8],
            old: vec![0.0; fade],
            recent: vec![0.0; fade],
        }
    }

    /// Fade length in samples.
    pub fn fade_len(&self) -> usize {
        self.fade
    }

    /// The take ended: wait for the next one's jitter buffer, and fade it in.
    pub fn reset(&mut self) {
        self.playing = false;
        self.faded_in = 0;
        self.phase = 0.0;
    }

    /// Fills `out` from `ring`, keeping `target` samples (the jitter buffer) waiting.
    /// Blocks longer than the `max_block` given to `new` must be split by the caller.
    pub fn fill(&mut self, ring: &mut rtrb::Consumer<f32>, out: &mut [f32], target: usize) -> LiveEvents {
        let n = out.len();
        out.fill(0.0);
        let mut events = LiveEvents::default();
        if n == 0 {
            return events;
        }
        let target = target.max(1);
        let avail = ring.slots();

        if !self.playing {
            if avail < target.max(n) {
                return events; // still filling the jitter buffer
            }
            self.playing = true;
            self.faded_in = 0;
            self.phase = 0.0;
        }

        if avail > target + target / 2 + n {
            // Far behind: jump to the live edge, keeping the jitter buffer plus this block.
            let skip = avail - target - n;
            let f = self.fade.min(n).min(skip);
            peek(ring, &mut self.old[..f]);
            if let Ok(chunk) = ring.read_chunk(skip) {
                chunk.commit_all();
            }
            take(ring, out);
            for i in 0..f {
                let w = (i + 1) as f32 / (f + 1) as f32;
                out[i] = out[i] * w + self.old[i] * (1.0 - w);
            }
            self.phase = 0.0;
            events.skipped = true;
        } else {
            // A little behind: read slightly faster until it's back at the jitter buffer.
            let excess = avail.saturating_sub(target + n);
            let rate = if excess > 0 {
                1.0 + MAX_SPEEDUP * (excess as f64 / (target / 2).max(1) as f64).min(1.0)
            } else {
                1.0
            };
            let need = (self.phase + (n - 1) as f64 * rate).ceil() as usize + 1;
            if avail >= need && need <= self.pull.len() {
                let pull = &mut self.pull[..need];
                peek(ring, pull);
                for (i, o) in out.iter_mut().enumerate() {
                    let pos = self.phase + i as f64 * rate;
                    let k = pos as usize;
                    let frac = (pos - k as f64) as f32;
                    *o = if frac > 0.0 { pull[k] * (1.0 - frac) + pull[k + 1] * frac } else { pull[k] };
                }
                let end = self.phase + n as f64 * rate;
                let consumed = (end as usize).min(avail);
                self.phase = end - end.floor();
                if let Ok(chunk) = ring.read_chunk(consumed) {
                    chunk.commit_all();
                }
            } else {
                // Runs dry: play what's left, then fade out into the gap. Too little may be
                // left for a whole fade, so the waveform carries on past it, mirrored from
                // what just played: the mirror starts where the audio ended, with no jump.
                let left = avail.min(n);
                take(ring, &mut out[..left]);
                let fade = self.fade;
                let end = (left + fade).min(n);
                for j in 0..end - left {
                    // Reflect about the last real sample: left-1-j steps back from it, into
                    // `recent` (the previous blocks) once it runs past this block's start.
                    let back = left as isize - 1 - j as isize;
                    out[left + j] = if back >= 0 { out[back as usize] } else { self.recent[(fade as isize + back) as usize] };
                }
                let f = fade.min(end);
                for i in 0..f {
                    out[end - f + i] *= (f - 1 - i) as f32 / f as f32;
                }
                out[end..].fill(0.0);
                self.playing = false;
                self.phase = 0.0;
                events.ran_dry = true;
            }
        }

        // Fade in after starting or resuming; a fade longer than the block carries on
        // into the next one.
        for o in out.iter_mut() {
            if self.faded_in >= self.fade {
                break;
            }
            self.faded_in += 1;
            *o *= self.faded_in as f32 / (self.fade + 1) as f32;
        }
        // Remember the tail, to continue it into a gap.
        if n >= self.fade {
            self.recent.copy_from_slice(&out[n - self.fade..]);
        } else {
            self.recent.copy_within(n.., 0);
            let keep = self.fade - n;
            self.recent[keep..].copy_from_slice(out);
        }
        events
    }
}

/// Copies the next `dst.len()` samples without consuming them.
fn peek(ring: &mut rtrb::Consumer<f32>, dst: &mut [f32]) {
    if let Ok(chunk) = ring.read_chunk(dst.len()) {
        let (a, b) = chunk.as_slices();
        dst[..a.len()].copy_from_slice(a);
        dst[a.len()..a.len() + b.len()].copy_from_slice(b);
        // Dropped without committing: the samples stay in the ring.
    }
}

/// Copies and consumes the next `dst.len()` samples.
fn take(ring: &mut rtrb::Consumer<f32>, dst: &mut [f32]) {
    if let Ok(chunk) = ring.read_chunk(dst.len()) {
        let (a, b) = chunk.as_slices();
        dst[..a.len()].copy_from_slice(a);
        dst[a.len()..a.len() + b.len()].copy_from_slice(b);
        chunk.commit_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const BLOCK: usize = 256;

    /// A 440 Hz tone, sample by sample: its steepest step is about 0.058.
    struct Tone(u64);
    impl Tone {
        fn next(&mut self) -> f32 {
            self.0 += 1;
            (self.0 as f64 * 2.0 * std::f64::consts::PI * 440.0 / RATE as f64).sin() as f32 * 0.9
        }
    }

    fn feed(tx: &mut rtrb::Producer<f32>, tone: &mut Tone, count: usize) {
        for _ in 0..count {
            let _ = tx.push(tone.next());
        }
    }

    /// The biggest step between neighbouring output samples. A click is a big step.
    fn biggest_step(prev: &mut f32, out: &[f32]) -> f32 {
        let mut worst = 0.0f32;
        for s in out {
            worst = worst.max((s - *prev).abs());
            *prev = *s;
        }
        worst
    }

    #[test]
    fn steady_stream_plays_untouched_at_the_jitter_buffer() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(RATE as usize);
        let mut p = LivePlayer::new(RATE, BLOCK);
        let target = 960;
        for i in 0..target {
            tx.push(i as f32).unwrap();
        }
        let mut next = target;
        let mut out = vec![0.0; BLOCK];
        for block in 0..20 {
            for _ in 0..BLOCK {
                tx.push(next as f32).unwrap();
                next += 1;
            }
            assert_eq!(p.fill(&mut rx, &mut out, target), LiveEvents::default());
            if block > 0 {
                // Every sample, in order, none dropped: exactly the jitter buffer behind.
                for (i, s) in out.iter().enumerate() {
                    assert_eq!(*s, (block * BLOCK + i) as f32);
                }
            }
            assert_eq!(rx.slots(), target, "the delay stays at the jitter buffer");
        }
    }

    #[test]
    fn a_little_behind_drains_back_smoothly() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(RATE as usize);
        let mut p = LivePlayer::new(RATE, BLOCK);
        let mut tone = Tone(0);
        let target = 960;
        // 200 samples too many waiting: under the skip, over the target.
        feed(&mut tx, &mut tone, target + BLOCK + 200);
        let mut out = vec![0.0; BLOCK];
        let mut prev = 0.0;
        let mut worst = 0.0f32;
        for _ in 0..400 {
            feed(&mut tx, &mut tone, BLOCK);
            let e = p.fill(&mut rx, &mut out, target);
            assert!(!e.skipped && !e.ran_dry);
            worst = worst.max(biggest_step(&mut prev, &out));
        }
        assert!(rx.slots() <= target + BLOCK, "back at the jitter buffer: {} waiting", rx.slots());
        assert!(worst < 0.07, "no clicks while dropping samples: step {worst}");
    }

    #[test]
    fn far_behind_crossfades_to_the_live_edge() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(RATE as usize);
        let mut p = LivePlayer::new(RATE, BLOCK);
        let target = 960;
        let mut out = vec![0.0; BLOCK];
        // Playing a constant, then a burst of a different constant arrives.
        for _ in 0..target + BLOCK {
            tx.push(1.0).unwrap();
        }
        p.fill(&mut rx, &mut out, target);
        for _ in 0..10 * BLOCK {
            tx.push(-1.0).unwrap();
        }
        let e = p.fill(&mut rx, &mut out, target);
        assert!(e.skipped);
        assert_eq!(rx.slots(), target, "only the jitter buffer is left waiting");
        // From 1 to -1 in even steps rather than at once.
        let mut prev = 1.0;
        let step = biggest_step(&mut prev, &out);
        assert!(step < 2.0 / p.fade_len() as f32 * 1.5, "crossfaded, not cut: step {step}");
        assert_eq!(out[BLOCK - 1], -1.0);
    }

    #[test]
    fn running_dry_fades_out_and_back_in() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(RATE as usize);
        let mut p = LivePlayer::new(RATE, BLOCK);
        let target = 960;
        let mut out = vec![0.0; BLOCK];
        for _ in 0..target + 100 {
            tx.push(1.0).unwrap();
        }
        let mut prev = 0.0;
        let mut worst = 0.0f32;
        let mut dry = 0;
        for _ in 0..8 {
            let e = p.fill(&mut rx, &mut out, target);
            dry += e.ran_dry as u32;
            worst = worst.max(biggest_step(&mut prev, &out));
        }
        assert_eq!(dry, 1, "runs dry once, then waits");
        assert_eq!(*out.last().unwrap(), 0.0);
        // Nothing comes out until the jitter buffer has refilled, then it fades in.
        for _ in 0..target - 1 {
            tx.push(1.0).unwrap();
        }
        p.fill(&mut rx, &mut out, target);
        assert!(out.iter().all(|s| *s == 0.0));
        for _ in 0..BLOCK {
            tx.push(1.0).unwrap();
        }
        p.fill(&mut rx, &mut out, target);
        worst = worst.max(biggest_step(&mut prev, &out));
        assert_eq!(*out.last().unwrap(), 1.0);
        assert!(worst < 1.5 / p.fade_len() as f32, "faded, not cut: step {worst}");
    }

    /// A rough connection: packets of 128 arrive late, early, in bursts after stalls,
    /// and sometimes not for a while. The tone must come out with no clicks, and the
    /// delay must never grow past the jitter buffer and half again.
    #[test]
    fn a_rough_connection_never_clicks_or_drifts() {
        let (mut tx, mut rx) = rtrb::RingBuffer::new(RATE as usize * 4);
        let mut p = LivePlayer::new(RATE, BLOCK);
        let mut tone = Tone(0);
        let target = 1920; // 40 ms
        let mut out = vec![0.0; BLOCK];
        let mut prev = 0.0;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut events, mut owed) = (LiveEvents::default(), 0usize);
        let (mut skips, mut dry, mut worst_click, mut worst_wait) = (0, 0, 0.0f32, 0usize);
        for block in 0..20_000 {
            // On average one block of audio arrives per block played.
            owed += BLOCK;
            match rand() % 100 {
                0..=2 => {}                    // a stall: nothing arrives this time
                3..=4 => owed += 8 * BLOCK,     // the sender's clock runs ahead / a burst
                _ => {
                    while owed >= 128 && rand() % 4 != 0 {
                        feed(&mut tx, &mut tone, 128);
                        owed -= 128;
                    }
                }
            }
            if block % 997 == 0 {
                // Lost connection for a moment: what was owed never comes.
                owed = 0;
            }
            events = p.fill(&mut rx, &mut out, target);
            skips += events.skipped as u32;
            dry += events.ran_dry as u32;
            let step = biggest_step(&mut prev, &out);
            // Outside the moments it changes course, a tone of this pitch moves at most 0.058 a sample.
            worst_click = worst_click.max(step);
            worst_wait = worst_wait.max(rx.slots());
        }
        let _ = events;
        eprintln!("rough connection: {skips} skips, {dry} gaps, biggest step {worst_click:.3}, most waiting {worst_wait} of {} allowed", target + target / 2);
        assert!(skips > 0 && dry > 0, "the test should exercise both: {skips} skips, {dry} dry");
        // The worst steps are a crossfade between two unrelated points of the tone, or a
        // fade, spread over the fade length: well under a hard cut's jump of up to 1.8.
        assert!(worst_click < 0.15, "a click: step {worst_click}");
        assert!(worst_wait <= target + target / 2, "the delay grew: {worst_wait} samples waiting");
    }
}
