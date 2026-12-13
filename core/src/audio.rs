//! Live-stream codec, waveform peaks, the built-in effects and resampling.

use crate::crdt::{FxKind, ResolvedFx};

/// Default rate for tools that are not inside a host (demo, tests).
pub const SAMPLE_RATE: u32 = 48_000;

const MU: f32 = 255.0;

/// 8-bit mu-law: the stand-in for a real low-latency codec (Opus) on the live stream.
pub fn mulaw_encode(pcm: &[f32]) -> Vec<u8> {
    pcm.iter()
        .map(|&x| {
            let x = if x.is_finite() { x.clamp(-1.0, 1.0) } else { 0.0 };
            let y = x.signum() * (1.0 + MU * x.abs()).ln() / (1.0 + MU).ln();
            ((y * 0.5 + 0.5) * 255.0).round() as u8
        })
        .collect()
}

pub fn mulaw_decode(bytes: &[u8]) -> Vec<f32> {
    bytes
        .iter()
        .map(|&b| {
            let y = (b as f32 / 255.0 - 0.5) * 2.0;
            y.signum() * ((1.0 + MU).powf(y.abs()) - 1.0) / MU
        })
        .collect()
}

pub fn hash_pcm(pcm: &[f32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    for s in pcm {
        hasher.update(&s.to_le_bytes());
    }
    *hasher.finalize().as_bytes()
}

/// Peak per bucket, for drawing a waveform as it arrives.
pub fn peaks(pcm: &[f32], bucket: usize) -> Vec<f32> {
    pcm.chunks(bucket.max(1))
        .map(|c| c.iter().fold(0.0f32, |m, s| m.max(s.abs())))
        .collect()
}

pub fn db_to_lin(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

#[derive(Clone, Debug)]
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    x: [f64; 2],
    y: [f64; 2],
}

impl Biquad {
    fn process(&mut self, buf: &mut [f32]) {
        let [b0, b1, b2] = self.b;
        let [a1, a2] = self.a;
        for s in buf.iter_mut() {
            let x = *s as f64;
            let y = b0 * x + b1 * self.x[0] + b2 * self.x[1] - a1 * self.y[0] - a2 * self.y[1];
            self.x = [x, self.x[0]];
            self.y = [y, self.y[0]];
            *s = y as f32;
        }
    }
}

#[derive(Clone, Debug)]
enum Stage {
    Gain(f32),
    Filter(Biquad),
}

/// A channel's effect chain with its filter memory, so audio can be processed
/// block by block. Processing in blocks gives exactly the same samples as
/// processing the whole take at once, which is what keeps every peer's render
/// identical.
#[derive(Clone, Debug)]
pub struct FxState {
    stages: Vec<Stage>,
}

impl FxState {
    pub fn new(chain: &[ResolvedFx], sample_rate: u32) -> Self {
        let sr = sample_rate.max(1) as f64;
        let stages = chain
            .iter()
            .map(|fx| match fx.kind {
                FxKind::Gain => Stage::Gain(db_to_lin(fx.params.get("db").copied().unwrap_or(0.0))),
                FxKind::LowPass | FxKind::HighPass => {
                    let cutoff = fx.params.get("cutoff_hz").copied().unwrap_or(1000.0) as f64;
                    let w0 = 2.0 * std::f64::consts::PI * cutoff.clamp(10.0, sr * 0.45) / sr;
                    let alpha = w0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
                    let c = w0.cos();
                    let a0 = 1.0 + alpha;
                    let b = if fx.kind == FxKind::LowPass {
                        [(1.0 - c) / 2.0, 1.0 - c, (1.0 - c) / 2.0]
                    } else {
                        [(1.0 + c) / 2.0, -(1.0 + c), (1.0 + c) / 2.0]
                    };
                    Stage::Filter(Biquad {
                        b: [b[0] / a0, b[1] / a0, b[2] / a0],
                        a: [-2.0 * c / a0, (1.0 - alpha) / a0],
                        x: [0.0; 2],
                        y: [0.0; 2],
                    })
                }
            })
            .collect();
        Self { stages }
    }

    pub fn process(&mut self, buf: &mut [f32]) {
        for stage in &mut self.stages {
            match stage {
                Stage::Gain(g) => buf.iter_mut().for_each(|s| *s *= *g),
                Stage::Filter(f) => f.process(buf),
            }
        }
    }
}

/// Runs a channel's effect chain over a whole take. Deterministic.
pub fn render_chain(chain: &[ResolvedFx], dry: &[f32], sample_rate: u32) -> Vec<f32> {
    let mut out = dry.to_vec();
    FxState::new(chain, sample_rate).process(&mut out);
    out
}

/// Streaming linear-interpolation resampler, for peers running at different
/// sample rates. Feed it consecutive blocks; it keeps its position between calls.
#[derive(Clone, Debug)]
pub struct Resampler {
    step: f64,
    t: f64,
    prev: f32,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        Self { step: from_rate.max(1) as f64 / to_rate.max(1) as f64, t: 1.0, prev: 0.0 }
    }

    pub fn is_passthrough(&self) -> bool {
        self.step == 1.0
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        if self.is_passthrough() {
            out.extend_from_slice(input);
            return;
        }
        // Virtual stream: index 0 is the last sample of the previous block.
        let at = |i: usize| if i == 0 { self.prev } else { input[i - 1] };
        let len = input.len() + 1;
        while self.t + 1.0 < len as f64 {
            let i = self.t.floor() as usize;
            let frac = (self.t - i as f64) as f32;
            out.push(at(i) * (1.0 - frac) + at(i + 1) * frac);
            self.t += self.step;
        }
        self.t -= (len - 1) as f64;
        self.prev = input[input.len() - 1];
    }
}

/// Resamples a whole buffer.
pub fn resample(pcm: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    let mut out = Vec::with_capacity((pcm.len() as u64 * to_rate as u64 / from_rate.max(1) as u64) as usize + 2);
    Resampler::new(from_rate, to_rate).process(pcm, &mut out);
    out
}
