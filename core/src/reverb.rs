//! A stereo Schroeder/Moorer reverb (the classic "Freeverb" topology: eight
//! damped combs and four allpasses per side).
//!
//! It is one of the *preloaded* features: its code ships in the plugin and its
//! delay lines are allocated up front (`Reverb::new`), so a feature server can
//! switch it on and off at any moment without the audio thread allocating.

/// Comb and allpass lengths at 44.1 kHz; scaled to the actual rate.
const COMBS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const ALLPASSES: [usize; 4] = [556, 441, 341, 225];
/// Right channel lines are this much longer, which decorrelates the sides.
const STEREO_SPREAD: usize = 23;
const FIXED_GAIN: f32 = 0.015;
const SCALE_ROOM: f32 = 0.28;
const OFFSET_ROOM: f32 = 0.7;
const SCALE_DAMP: f32 = 0.4;

#[derive(Clone, Debug)]
struct Comb {
    buf: Vec<f32>,
    i: usize,
    store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Self { buf: vec![0.0; len.max(1)], i: 0, store: 0.0 }
    }
    #[inline]
    fn tick(&mut self, x: f32, feedback: f32, damp: f32) -> f32 {
        let y = self.buf[self.i];
        self.store = y * (1.0 - damp) + self.store * damp;
        self.buf[self.i] = x + self.store * feedback;
        self.i = (self.i + 1) % self.buf.len();
        y
    }
    fn clear(&mut self) {
        self.buf.fill(0.0);
        self.store = 0.0;
    }
}

#[derive(Clone, Debug)]
struct Allpass {
    buf: Vec<f32>,
    i: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Self { buf: vec![0.0; len.max(1)], i: 0 }
    }
    #[inline]
    fn tick(&mut self, x: f32) -> f32 {
        let b = self.buf[self.i];
        self.buf[self.i] = x + b * 0.5;
        self.i = (self.i + 1) % self.buf.len();
        b - x
    }
    fn clear(&mut self) {
        self.buf.fill(0.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReverbParams {
    /// 0..1: how long the tail is.
    pub room: f32,
    /// 0..1: how quickly the highs die away.
    pub damp: f32,
    /// 0..1: stereo width of the tail.
    pub width: f32,
}

impl Default for ReverbParams {
    fn default() -> Self {
        Self { room: 0.75, damp: 0.5, width: 1.0 }
    }
}

#[derive(Clone, Debug)]
pub struct Reverb {
    combs: [Vec<Comb>; 2],
    allpasses: [Vec<Allpass>; 2],
    params: ReverbParams,
}

impl Reverb {
    /// Allocates every delay line. Call off the audio thread.
    pub fn new(sample_rate: u32) -> Self {
        let scale = sample_rate.max(1) as f64 / 44_100.0;
        let len = |n: usize, side: usize| ((n + side * STEREO_SPREAD) as f64 * scale).round() as usize;
        let side = |s: usize| -> (Vec<Comb>, Vec<Allpass>) {
            (COMBS.iter().map(|&n| Comb::new(len(n, s))).collect(), ALLPASSES.iter().map(|&n| Allpass::new(len(n, s))).collect())
        };
        let (cl, al) = side(0);
        let (cr, ar) = side(1);
        Self { combs: [cl, cr], allpasses: [al, ar], params: ReverbParams::default() }
    }

    pub fn set_params(&mut self, p: ReverbParams) {
        self.params = ReverbParams { room: p.room.clamp(0.0, 1.0), damp: p.damp.clamp(0.0, 1.0), width: p.width.clamp(0.0, 1.0) };
    }

    pub fn params(&self) -> ReverbParams {
        self.params
    }

    /// Empties the tail.
    pub fn clear(&mut self) {
        self.combs.iter_mut().flatten().for_each(Comb::clear);
        self.allpasses.iter_mut().flatten().for_each(Allpass::clear);
    }

    /// One stereo frame in, the wet (reverb only) stereo frame out. No allocation.
    #[inline]
    pub fn tick(&mut self, l: f32, r: f32) -> (f32, f32) {
        let feedback = self.params.room * SCALE_ROOM + OFFSET_ROOM;
        let damp = self.params.damp * SCALE_DAMP;
        let input = (l + r) * FIXED_GAIN;
        let mut out = [0.0f32; 2];
        for (side, o) in out.iter_mut().enumerate() {
            let mut acc = 0.0;
            for c in &mut self.combs[side] {
                acc += c.tick(input, feedback, damp);
            }
            for a in &mut self.allpasses[side] {
                acc = a.tick(acc);
            }
            *o = acc;
        }
        let w1 = self.params.width / 2.0 + 0.5;
        let w2 = (1.0 - self.params.width) / 2.0;
        (out[0] * w1 + out[1] * w2, out[1] * w1 + out[0] * w2)
    }
}
