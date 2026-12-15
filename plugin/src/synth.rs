//! A small polyphonic instrument, so remote MIDI can be heard without routing it
//! anywhere: in a virtual DAW, and in the plugin's Receive MIDI mode. It sounds like an electric-piano-ish tone with a fast attack, a slow fade while held,
//! and the sustain pedal. It plays whatever MIDI leaves a track's inserts.

use crate::shared::MidiMsg;

const VOICES: usize = 16;

#[derive(Clone, Copy, Default)]
struct Voice {
    active: bool,
    ch: u8,
    note: u8,
    vel: f32,
    phase: f64,
    step: f64,
    env: f32,
    rising: bool,
    /// The key is down.
    held: bool,
    /// The key is up but the sustain pedal keeps it going.
    sustained: bool,
    age: u64,
}

pub struct Synth {
    voices: [Voice; VOICES],
    pedal: [bool; 16],
    age: u64,
}

impl Default for Synth {
    fn default() -> Self {
        Self { voices: [Voice::default(); VOICES], pedal: [false; 16], age: 0 }
    }
}

impl Synth {
    /// Adds the instrument's sound for `events` (times within the block, in order) to `l` and `r`.
    pub fn render(&mut self, l: &mut [f32], r: &mut [f32], events: &[MidiMsg], rate: u32) {
        let n = l.len().min(r.len());
        let mut at = 0;
        for e in events {
            let t = (e.time as usize).min(n);
            self.play(l, r, at, t, rate);
            self.handle(e.data);
            at = t;
        }
        self.play(l, r, at, n, rate);
    }

    /// The notes sounding with the key down or held by the pedal, as bits: note `n`
    /// is bit `n % 64` of word `n / 64`. Allocation-free, for the audio thread.
    pub fn held_mask(&self) -> [u64; 2] {
        let mut m = [0u64; 2];
        for v in self.voices.iter().filter(|v| v.active && (v.held || v.sustained)) {
            m[(v.note / 64) as usize & 1] |= 1 << (v.note % 64);
        }
        m
    }

    /// Lets every note go at once, as when the plugin leaves Receive MIDI mode.
    pub fn silence(&mut self) {
        self.voices = [Voice::default(); VOICES];
        self.pedal = [false; 16];
    }

    /// Notes sounding with the key down or held by the pedal, low to high.
    pub fn sounding(&self) -> Vec<u8> {
        let mut notes: Vec<u8> = self.voices.iter().filter(|v| v.active && (v.held || v.sustained)).map(|v| v.note).collect();
        notes.sort_unstable();
        notes.dedup();
        notes
    }

    fn handle(&mut self, data: [u8; 3]) {
        let ch = data[0] & 0x0F;
        match data[0] & 0xF0 {
            0x90 if data[2] > 0 => {
                self.age += 1;
                let slot = self
                    .voices
                    .iter()
                    .position(|v| !v.active)
                    .unwrap_or_else(|| (0..VOICES).min_by_key(|i| (self.voices[*i].held, self.voices[*i].age)).unwrap_or(0));
                let freq = 440.0 * 2f64.powf((data[1] as f64 - 69.0) / 12.0);
                self.voices[slot] = Voice {
                    active: true,
                    ch,
                    note: data[1],
                    vel: data[2] as f32 / 127.0,
                    phase: 0.0,
                    step: freq,
                    env: 0.0,
                    rising: true,
                    held: true,
                    sustained: false,
                    age: self.age,
                };
            }
            0x80 | 0x90 => {
                let pedal = self.pedal[ch as usize];
                for v in self.voices.iter_mut().filter(|v| v.active && v.held && v.ch == ch && v.note == data[1]) {
                    v.held = false;
                    v.sustained = pedal;
                }
            }
            0xB0 if data[1] == 64 => {
                let down = data[2] >= 64;
                self.pedal[ch as usize] = down;
                if !down {
                    for v in self.voices.iter_mut().filter(|v| v.ch == ch) {
                        v.sustained = false;
                    }
                }
            }
            0xB0 if data[1] == 120 || data[1] == 123 => {
                for v in self.voices.iter_mut().filter(|v| v.ch == ch) {
                    v.held = false;
                    v.sustained = false;
                }
            }
            _ => {}
        }
    }

    fn play(&mut self, l: &mut [f32], r: &mut [f32], from: usize, to: usize, rate: u32) {
        if from >= to {
            return;
        }
        let rate_f = rate as f32;
        let attack = 1.0 / (0.004 * rate_f);
        let fade = (-6.9 / (4.0 * rate_f)).exp(); // -60 dB over 4 s while held
        let release = (-6.9 / (0.25 * rate_f)).exp(); // -60 dB over 0.25 s once let go
        for v in self.voices.iter_mut().filter(|v| v.active) {
            let step = v.step / rate as f64;
            let gain = 0.18 * v.vel * v.vel.sqrt();
            for i in from..to {
                if v.rising {
                    v.env += attack;
                    if v.env >= 1.0 {
                        v.env = 1.0;
                        v.rising = false;
                    }
                } else {
                    v.env *= if v.held || v.sustained { fade } else { release };
                }
                let p = v.phase * std::f64::consts::TAU;
                let s = (p.sin() + 0.35 * (2.0 * p).sin() * v.env as f64 + 0.12 * (3.0 * p).sin()) as f32;
                let out = s * v.env * gain;
                l[i] += out;
                r[i] += out;
                v.phase = (v.phase + step).fract();
            }
            if !v.held && !v.sustained && v.env < 1e-4 {
                v.active = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(time: u32, data: [u8; 3]) -> MidiMsg {
        MidiMsg { time, data }
    }

    #[test]
    fn plays_a_note_then_lets_it_go() {
        let mut s = Synth::default();
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        s.render(&mut l, &mut r, &[msg(100, [0x90, 69, 100])], 48_000);
        assert!(l[..100].iter().all(|x| *x == 0.0), "silent before the note");
        assert!(l[1000..].iter().any(|x| x.abs() > 0.05));
        assert_eq!(s.sounding(), vec![69]);

        // The pedal keeps it going after the key is up; lifting it lets it fade.
        let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
        s.render(&mut l, &mut r, &[msg(0, [0xB0, 64, 127]), msg(10, [0x80, 69, 0])], 48_000);
        assert_eq!(s.sounding(), vec![69]);
        for _ in 0..10 {
            let (mut l, mut r) = (vec![0.0f32; 4800], vec![0.0f32; 4800]);
            s.render(&mut l, &mut r, &[msg(0, [0xB0, 64, 0])], 48_000);
        }
        assert!(s.sounding().is_empty());
        let (mut l, mut r) = (vec![0.0f32; 480], vec![0.0f32; 480]);
        s.render(&mut l, &mut r, &[], 48_000);
        assert!(l.iter().all(|x| x.abs() < 1e-3), "faded out");
    }
}
