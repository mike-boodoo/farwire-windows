//! Pitch correction ("auto-tune") for a whole recorded take.
//!
//! The cloud studio (`studio`) runs it on a vocal someone recorded in the browser.
//! It works offline on the whole take, so it can look at every frame before
//! changing any of them:
//!
//! 1. **Pitch tracking.** YIN on a copy decimated to about 12 kHz, every 5 ms, with
//!    parabolic refinement, a voicing decision (aperiodicity and level) and a
//!    median filter that removes single-frame octave jumps.
//! 2. **Targets.** Each voiced frame's pitch is pulled to the nearest note of a key
//!    and scale, or to the note a MIDI track holds at that moment. `speed` is how
//!    long the pull takes (0: instant, the hard robotic sound), `amount` how far
//!    it goes (1: all the way).
//! 3. **Resynthesis.** TD-PSOLA: grains two periods long, cut at pitch marks
//!    aligned to the waveform's peaks, laid down again one *target* period apart.
//!    Grains are taken from the analysis mark nearest each output position, so
//!    the take keeps its length and timing. Unvoiced parts (breaths, consonants)
//!    pass through unchanged.

use std::f32::consts::PI;

/// Where corrected notes go.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// The nearest note whose pitch class (0 = C) is in `classes`.
    Scale { classes: Vec<u8> },
    /// The MIDI note a track holds at that moment; frames where it holds none are
    /// snapped to the nearest semitone instead.
    Notes(Vec<NoteSpan>),
}

/// A MIDI note held from `start` to `end` seconds (from the start of the take).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoteSpan {
    pub start: f64,
    pub end: f64,
    pub note: u8,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub target: Target,
    /// 0..1: how far each note is pulled to its target.
    pub amount: f32,
    /// Retune time in milliseconds: 0 snaps at once; 50..200 sounds natural.
    pub speed_ms: f32,
    /// Transposes the result, in semitones (-12..12).
    pub transpose: f32,
    /// Lowest and highest pitch tracked, in Hz.
    pub min_hz: f32,
    pub max_hz: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self { target: scale("C", "major").unwrap(), amount: 1.0, speed_ms: 20.0, transpose: 0.0, min_hz: 70.0, max_hz: 1000.0 }
    }
}

/// Scale names [`scale`] accepts.
pub const SCALES: [&str; 9] = ["major", "minor", "harmonic-minor", "dorian", "mixolydian", "pentatonic", "minor-pentatonic", "blues", "chromatic"];

/// A key (`C`, `F#`, `Bb`, …) and a scale name, as a target.
pub fn scale(key: &str, name: &str) -> Result<Target, String> {
    let root = key_class(key).ok_or_else(|| format!("unknown key {key:?} (try C, F#, Bb)"))?;
    let steps: &[u8] = match name.to_ascii_lowercase().as_str() {
        "major" | "ionian" => &[0, 2, 4, 5, 7, 9, 11],
        "minor" | "natural-minor" | "aeolian" => &[0, 2, 3, 5, 7, 8, 10],
        "harmonic-minor" => &[0, 2, 3, 5, 7, 8, 11],
        "dorian" => &[0, 2, 3, 5, 7, 9, 10],
        "mixolydian" => &[0, 2, 4, 5, 7, 9, 10],
        "pentatonic" | "major-pentatonic" => &[0, 2, 4, 7, 9],
        "minor-pentatonic" => &[0, 3, 5, 7, 10],
        "blues" => &[0, 3, 5, 6, 7, 10],
        "chromatic" => &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        _ => return Err(format!("unknown scale {name:?} (one of {})", SCALES.join(", "))),
    };
    Ok(Target::Scale { classes: steps.iter().map(|s| (s + root) % 12).collect() })
}

/// `C` → 0, `C#`/`Db` → 1, … `B` → 11.
pub fn key_class(key: &str) -> Option<u8> {
    let k = key.trim();
    let mut chars = k.chars();
    let base: i32 = match chars.next()?.to_ascii_uppercase() {
        'C' => 0,
        'D' => 2,
        'E' => 4,
        'F' => 5,
        'G' => 7,
        'A' => 9,
        'B' => 11,
        _ => return None,
    };
    let acc: i32 = match chars.as_str() {
        "" => 0,
        "#" | "♯" | "s" | "sharp" => 1,
        "b" | "♭" | "flat" => -1,
        _ => return None,
    };
    Some((base + acc).rem_euclid(12) as u8)
}

/// What [`process`] found and did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    /// Share of the take that was sung (voiced), 0..1.
    pub voiced: f32,
    /// Mean distance from the target before correction, in cents, over voiced frames.
    pub mean_error_cents: f32,
    /// Mean correction applied, in cents (absolute), over voiced frames.
    pub mean_shift_cents: f32,
    /// The pitch track: one entry every [`Report::hop_seconds`]; 0 where unvoiced.
    pub detected_hz: Vec<f32>,
    pub corrected_hz: Vec<f32>,
    pub hop_seconds: f32,
}

pub fn hz_to_midi(hz: f32) -> f32 {
    69.0 + 12.0 * (hz / 440.0).log2()
}

pub fn midi_to_hz(m: f32) -> f32 {
    440.0 * 2f32.powf((m - 69.0) / 12.0)
}

/// The nearest note to `midi` whose pitch class is in `classes`.
fn nearest_in(midi: f32, classes: &[u8]) -> f32 {
    if classes.is_empty() {
        return midi.round();
    }
    let base = midi.round() as i32;
    let mut best = base as f32;
    let mut best_d = f32::MAX;
    for n in base - 6..=base + 6 {
        if classes.contains(&(n.rem_euclid(12) as u8)) {
            let d = (n as f32 - midi).abs();
            if d < best_d {
                best_d = d;
                best = n as f32;
            }
        }
    }
    best
}

/// The note `notes` holds at `t` seconds (the latest started, if several).
fn held_at(notes: &[NoteSpan], t: f64) -> Option<u8> {
    notes.iter().filter(|n| n.start <= t && t < n.end).max_by(|a, b| a.start.total_cmp(&b.start)).map(|n| n.note)
}

// ---------------------------------------------------------------------------
// Pitch tracking

const HOP_SECONDS: f32 = 0.005;
const DETECT_RATE: f32 = 12_000.0;
const YIN_THRESHOLD: f32 = 0.15;
/// A frame quieter than this (RMS) is treated as unvoiced.
const SILENCE_RMS: f32 = 0.004;

/// Biquad low-pass (RBJ cookbook), for decimating before pitch detection.
struct Lowpass {
    b: [f32; 3],
    a: [f32; 2],
    z: [f32; 2],
}

impl Lowpass {
    fn new(rate: f32, cutoff: f32) -> Self {
        let w = 2.0 * PI * cutoff / rate;
        let (s, c) = w.sin_cos();
        let alpha = s / (2.0 * 0.7071);
        let a0 = 1.0 + alpha;
        let b1 = (1.0 - c) / a0;
        Self { b: [b1 / 2.0, b1, b1 / 2.0], a: [-2.0 * c / a0, (1.0 - alpha) / a0], z: [0.0; 2] }
    }
    fn tick(&mut self, x: f32) -> f32 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// The pitch every `HOP_SECONDS`, in Hz at the take's rate (0: unvoiced).
fn track_pitch(x: &[f32], rate: u32, min_hz: f32, max_hz: f32) -> Vec<f32> {
    let rate_f = rate as f32;
    let factor = ((rate_f / DETECT_RATE).round() as usize).max(1);
    let drate = rate_f / factor as f32;
    let cutoff = (drate * 0.4).min(4_000.0);
    let (mut f1, mut f2) = (Lowpass::new(rate_f, cutoff), Lowpass::new(rate_f, cutoff));
    let d: Vec<f32> = x.iter().map(|&s| f2.tick(f1.tick(s))).step_by(factor).collect();

    let max_lag = ((drate / min_hz).ceil() as usize).max(4);
    let min_lag = ((drate / max_hz).floor() as usize).max(2);
    let win = max_lag.max((drate * 0.025) as usize);
    let hop = (drate * HOP_SECONDS).max(1.0);
    let frames = (x.len() as f32 / (rate_f * HOP_SECONDS)).ceil() as usize;
    let mut out = vec![0.0f32; frames];
    let mut diff = vec![0.0f32; max_lag + 2];
    for (i, o) in out.iter_mut().enumerate() {
        // Frame centred on its hop position.
        let centre = (i as f32 * hop) as isize;
        let start = centre - (win as isize + max_lag as isize) / 2;
        if start < 0 || start as usize + win + max_lag + 1 >= d.len() {
            continue;
        }
        let f = &d[start as usize..start as usize + win + max_lag + 2];
        let energy: f32 = f[..win].iter().map(|v| v * v).sum::<f32>() / win as f32;
        if energy.sqrt() < SILENCE_RMS {
            continue;
        }
        // Difference function and its cumulative mean normalisation.
        diff[0] = 1.0;
        let mut running = 0.0f32;
        for tau in 1..=max_lag + 1 {
            let mut s = 0.0f32;
            for j in 0..win {
                let e = f[j] - f[j + tau];
                s += e * e;
            }
            running += s;
            diff[tau] = if running > 0.0 { s * tau as f32 / running } else { 1.0 };
        }
        // First dip under the threshold, followed to its bottom; else the global minimum.
        let mut best = None;
        let mut tau = min_lag;
        while tau <= max_lag {
            if diff[tau] < YIN_THRESHOLD {
                while tau < max_lag && diff[tau + 1] < diff[tau] {
                    tau += 1;
                }
                best = Some(tau);
                break;
            }
            tau += 1;
        }
        let tau = match best {
            Some(t) => t,
            None => {
                let (t, v) = (min_lag..=max_lag).map(|t| (t, diff[t])).min_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
                if v > 0.35 {
                    continue; // too aperiodic: noise or a consonant
                }
                t
            }
        };
        // Parabolic interpolation around the dip.
        let (a, b, c) = (diff[tau - 1], diff[tau], diff[tau + 1]);
        let den = a - 2.0 * b + c;
        let shift = if den.abs() > 1e-9 { (0.5 * (a - c) / den).clamp(-0.5, 0.5) } else { 0.0 };
        let hz = drate / (tau as f32 + shift);
        if hz >= min_hz && hz <= max_hz {
            *o = hz;
        }
    }
    clean_track(&mut out);
    out
}

/// Median of five over voiced frames (kills single-frame octave errors), then
/// drops voiced islands shorter than 25 ms.
fn clean_track(track: &mut [f32]) {
    let src = track.to_vec();
    for i in 0..src.len() {
        if src[i] == 0.0 {
            continue;
        }
        let mut w: Vec<f32> = src[i.saturating_sub(2)..(i + 3).min(src.len())].iter().copied().filter(|v| *v > 0.0).collect();
        w.sort_by(|a, b| a.total_cmp(b));
        let med = w[w.len() / 2];
        // Keep the frame's own value unless it is a jump of more than ~a fifth from the median.
        if (hz_to_midi(src[i]) - hz_to_midi(med)).abs() > 7.0 {
            track[i] = med;
        }
    }
    let min_run = (0.025 / HOP_SECONDS) as usize;
    let mut i = 0;
    while i < track.len() {
        if track[i] > 0.0 {
            let start = i;
            while i < track.len() && track[i] > 0.0 {
                i += 1;
            }
            if i - start < min_run {
                track[start..i].fill(0.0);
            }
        } else {
            i += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Correction

/// Per frame: the pitch ratio to apply (1: none), plus the report.
fn correction(track: &[f32], s: &Settings) -> (Vec<f32>, Report) {
    let alpha = if s.speed_ms <= 0.0 { 1.0 } else { 1.0 - (-HOP_SECONDS * 1000.0 / s.speed_ms).exp() };
    let amount = s.amount.clamp(0.0, 1.0);
    let mut ratios = vec![1.0f32; track.len()];
    let mut corrected = vec![0.0f32; track.len()];
    let (mut voiced, mut err_sum, mut shift_sum) = (0usize, 0.0f32, 0.0f32);
    let mut glide = 0.0f32; // semitones, smoothed
    let mut was_voiced = false;
    for (i, &hz) in track.iter().enumerate() {
        if hz <= 0.0 {
            was_voiced = false;
            continue;
        }
        let m = hz_to_midi(hz);
        let target = match &s.target {
            Target::Scale { classes } => nearest_in(m, classes),
            Target::Notes(notes) => match held_at(notes, i as f64 * HOP_SECONDS as f64) {
                // The held note, in whichever octave is nearest the voice.
                Some(n) => {
                    let n = n as f32;
                    n + 12.0 * ((m - n) / 12.0).round()
                }
                None => m.round(),
            },
        };
        let want = (target - m) * amount;
        if !was_voiced {
            // A new phrase starts where the singer is, then glides like any other change.
            glide = if s.speed_ms <= 0.0 { want } else { want * alpha };
        } else {
            glide += (want - glide) * alpha;
        }
        was_voiced = true;
        let shift = glide + s.transpose;
        ratios[i] = 2f32.powf(shift / 12.0);
        corrected[i] = hz * ratios[i];
        voiced += 1;
        err_sum += (target - m).abs() * 100.0;
        shift_sum += shift.abs() * 100.0;
    }
    let n = voiced.max(1) as f32;
    let report = Report {
        voiced: voiced as f32 / track.len().max(1) as f32,
        mean_error_cents: err_sum / n,
        mean_shift_cents: shift_sum / n,
        detected_hz: track.to_vec(),
        corrected_hz: corrected,
        hop_seconds: HOP_SECONDS,
    };
    (ratios, report)
}

// ---------------------------------------------------------------------------
// Resynthesis (TD-PSOLA)

/// Pitch marks: sample positions one period apart, aligned to the waveform's
/// largest peak in each period where voiced; every 5 ms where not. Each with
/// its period in samples and the frame it came from.
fn pitch_marks(x: &[f32], rate: u32, track: &[f32]) -> Vec<(usize, f32, usize)> {
    let hop = rate as f32 * HOP_SECONDS;
    let unvoiced_period = (rate as f32 * 0.005).max(8.0);
    let frame_of = |p: usize| ((p as f32 / hop).round() as usize).min(track.len().saturating_sub(1));
    let mut marks = Vec::new();
    let mut p = 0usize;
    let mut prev_voiced = false;
    while p < x.len() {
        let fi = frame_of(p);
        let hz = track.get(fi).copied().unwrap_or(0.0);
        if hz > 0.0 {
            let period = rate as f32 / hz;
            // Snap to the biggest peak nearby: within a whole period when a voiced run
            // starts, within a fifth of one while following it.
            let reach = if prev_voiced { (period * 0.2) as usize } else { (period * 0.5) as usize };
            let lo = p.saturating_sub(reach);
            let hi = (p + reach + 1).min(x.len());
            let peak = (lo..hi).max_by(|&a, &b| x[a].total_cmp(&x[b])).unwrap_or(p);
            let peak = if marks.last().map_or(true, |&(last, _, _): &(usize, f32, usize)| peak > last + (period * 0.5) as usize) { peak } else { p };
            marks.push((peak, period, fi));
            p = peak + period.round().max(1.0) as usize;
            prev_voiced = true;
        } else {
            marks.push((p, unvoiced_period, fi));
            p += unvoiced_period as usize;
            prev_voiced = false;
        }
    }
    marks
}

fn hann(i: f32, len: f32) -> f32 {
    0.5 - 0.5 * (2.0 * PI * i / len).cos()
}

/// Re-pitches `x` by `ratios` (one per frame), keeping its length.
fn psola(x: &[f32], rate: u32, track: &[f32], ratios: &[f32]) -> Vec<f32> {
    let marks = pitch_marks(x, rate, track);
    let mut out = vec![0.0f32; x.len()];
    let mut norm = vec![0.0f32; x.len()];
    if marks.is_empty() {
        return x.to_vec();
    }
    let mut ts = marks[0].0 as f32;
    let mut k = 0usize; // nearest analysis mark, moves forward only
    while (ts as usize) < x.len() {
        while k + 1 < marks.len() && (marks[k + 1].0 as f32 - ts).abs() <= (marks[k].0 as f32 - ts).abs() {
            k += 1;
        }
        let (centre, period, fi) = marks[k];
        let ratio = ratios.get(fi).copied().unwrap_or(1.0).clamp(0.25, 4.0);
        let half = period.round().max(1.0) as isize;
        let len = (2 * half) as f32;
        let dst = ts.round() as isize;
        for j in -half..half {
            let si = centre as isize + j;
            let di = dst + j;
            if si < 0 || di < 0 || si as usize >= x.len() || di as usize >= out.len() {
                continue;
            }
            let w = hann((j + half) as f32, len);
            out[di as usize] += x[si as usize] * w;
            norm[di as usize] += w;
        }
        ts += (period / ratio).max(1.0);
    }
    // Divide out the window overlap. Where grains barely overlap, fall back towards
    // the dry signal instead of boosting a near-zero sum.
    for i in 0..out.len() {
        let n = norm[i];
        out[i] = if n >= 0.5 { out[i] / n } else { out[i] / 0.5 * n / 0.5 + x[i] * (1.0 - n / 0.5) };
    }
    out
}

/// Corrects the pitch of a mono take at `rate` Hz. Returns the corrected take
/// (same length) and what was done.
pub fn process(x: &[f32], rate: u32, s: &Settings) -> (Vec<f32>, Report) {
    if x.is_empty() || rate == 0 {
        return (x.to_vec(), Report { hop_seconds: HOP_SECONDS, ..Report::default() });
    }
    let track = track_pitch(x, rate, s.min_hz.max(40.0), s.max_hz.min(2_000.0).max(s.min_hz + 10.0));
    let (ratios, report) = correction(&track, s);
    let out = if ratios.iter().all(|r| (r - 1.0).abs() < 1e-4) { x.to_vec() } else { psola(x, rate, &track, &ratios) };
    (out, report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sung-like tone: a fundamental plus decaying harmonics, at a pitch that
    /// follows `hz(t)`.
    fn voice(rate: u32, secs: f32, hz: impl Fn(f32) -> f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        let mut phase = 0.0f32;
        (0..n)
            .map(|i| {
                let t = i as f32 / rate as f32;
                phase += 2.0 * PI * hz(t) / rate as f32;
                (1..=6).map(|h| (phase * h as f32).sin() * 0.3 / h as f32).sum::<f32>()
            })
            .collect()
    }

    fn median_pitch(x: &[f32], rate: u32, from: f32, to: f32) -> f32 {
        let track = track_pitch(x, rate, 70.0, 1000.0);
        let mut v: Vec<f32> = track[(from / HOP_SECONDS) as usize..(to / HOP_SECONDS) as usize].iter().copied().filter(|h| *h > 0.0).collect();
        assert!(!v.is_empty(), "no pitch found");
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    }

    fn cents(a: f32, b: f32) -> f32 {
        1200.0 * (a / b).log2()
    }

    #[test]
    fn keys_and_scales() {
        assert_eq!(key_class("C"), Some(0));
        assert_eq!(key_class("F#"), Some(6));
        assert_eq!(key_class("Bb"), Some(10));
        assert_eq!(key_class("cb"), Some(11));
        assert_eq!(key_class("H"), None);
        let Target::Scale { classes } = scale("A", "minor").unwrap() else { panic!() };
        assert_eq!(classes, vec![9, 11, 0, 2, 4, 5, 7]);
        assert!(scale("C", "lydian-dominant-x").is_err());
        // C#+40 cents is nearer D than C; C+40 cents stays on C.
        assert_eq!(nearest_in(61.4, &[0, 2, 4, 5, 7, 9, 11]), 62.0);
        assert_eq!(nearest_in(60.4, &[0, 2, 4, 5, 7, 9, 11]), 60.0);
    }

    #[test]
    fn tracks_the_pitch_of_a_voice() {
        for &(rate, hz) in &[(48_000, 220.0), (44_100, 110.0), (48_000, 523.25)] {
            let x = voice(rate, 1.0, |_| hz);
            let found = median_pitch(&x, rate, 0.2, 0.8);
            assert!(cents(found, hz).abs() < 10.0, "{rate} Hz rate: {hz} tracked as {found}");
        }
    }

    #[test]
    fn silence_and_noise_are_unvoiced() {
        let rate = 48_000;
        let silent = vec![0.0f32; rate as usize];
        assert!(track_pitch(&silent, rate, 70.0, 1000.0).iter().all(|h| *h == 0.0));
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..rate)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect();
        let t = track_pitch(&noise, rate, 70.0, 1000.0);
        let voiced = t.iter().filter(|h| **h > 0.0).count() as f32 / t.len() as f32;
        assert!(voiced < 0.1, "noise read as voiced {voiced}");
        let (out, report) = process(&noise, rate, &Settings::default());
        assert!(report.voiced < 0.1);
        assert_eq!(out.len(), noise.len());
    }

    /// A note sung 40 cents flat of A3 comes out on A3, same length.
    #[test]
    fn pulls_a_flat_note_onto_the_scale() {
        let rate = 48_000;
        let sung = 220.0 * 2f32.powf(-40.0 / 1200.0);
        let x = voice(rate, 1.2, |_| sung);
        let s = Settings { speed_ms: 0.0, ..Settings::default() };
        let (out, report) = process(&x, rate, &s);
        assert_eq!(out.len(), x.len());
        let found = median_pitch(&out, rate, 0.2, 1.0);
        assert!(cents(found, 220.0).abs() < 8.0, "corrected to {found} Hz, {} cents off", cents(found, 220.0));
        assert!((report.mean_error_cents - 40.0).abs() < 8.0, "{report:?}");
        assert!(report.voiced > 0.8);
        // Level is kept (no boost or hole from the overlap-add).
        let rms = |v: &[f32]| (v[9600..48_000].iter().map(|s| s * s).sum::<f32>() / 38_400.0).sqrt();
        let (a, b) = (rms(&x), rms(&out));
        assert!((b / a - 1.0).abs() < 0.15, "level {a} -> {b}");
    }

    /// A slow glide between two notes becomes steps on the scale.
    #[test]
    fn a_glide_becomes_steps() {
        let rate = 44_100;
        // From C4 to E4 over two seconds.
        let x = voice(rate, 2.0, |t| midi_to_hz(60.0 + 4.0 * t / 2.0));
        let s = Settings { target: scale("C", "major").unwrap(), speed_ms: 0.0, ..Settings::default() };
        let (out, _) = process(&x, rate, &s);
        let track = track_pitch(&out, rate, 70.0, 1000.0);
        let in_scale = track
            .iter()
            .filter(|h| **h > 0.0)
            .filter(|h| {
                let m = hz_to_midi(**h);
                let n = m.round();
                (m - n).abs() < 0.2 && [0, 2, 4, 5, 7, 9, 11].contains(&((n as i32).rem_euclid(12)))
            })
            .count() as f32
            / track.iter().filter(|h| **h > 0.0).count() as f32;
        assert!(in_scale > 0.8, "only {in_scale} of frames on the scale");
    }

    /// With a MIDI track, the voice goes to the held note (in the voice's octave).
    #[test]
    fn follows_a_midi_track() {
        let rate = 48_000;
        let x = voice(rate, 1.2, |_| midi_to_hz(57.3)); // around A3
        let notes = vec![NoteSpan { start: 0.0, end: 0.6, note: 72 }, NoteSpan { start: 0.6, end: 1.2, note: 71 }]; // C5 then B4
        let s = Settings { target: Target::Notes(notes), speed_ms: 0.0, ..Settings::default() };
        let (out, _) = process(&x, rate, &s);
        let first = median_pitch(&out, rate, 0.15, 0.5);
        let second = median_pitch(&out, rate, 0.75, 1.1);
        assert!(cents(first, midi_to_hz(60.0)).abs() < 15.0, "first {first}"); // C4: C nearest A3
        assert!(cents(second, midi_to_hz(59.0)).abs() < 15.0, "second {second}"); // B3
    }

    #[test]
    fn amount_zero_changes_nothing() {
        let rate = 48_000;
        let x = voice(rate, 0.5, |_| 230.0);
        let s = Settings { amount: 0.0, ..Settings::default() };
        let (out, report) = process(&x, rate, &s);
        assert_eq!(out, x);
        assert!(report.mean_shift_cents < 0.01);
    }

    #[test]
    fn transpose_moves_everything() {
        let rate = 48_000;
        let x = voice(rate, 1.0, |_| 220.0);
        let s = Settings { target: scale("C", "chromatic").unwrap(), transpose: 3.0, speed_ms: 0.0, ..Settings::default() };
        let (out, _) = process(&x, rate, &s);
        let found = median_pitch(&out, rate, 0.2, 0.8);
        assert!(cents(found, midi_to_hz(60.0)).abs() < 12.0, "{found}");
    }
}
