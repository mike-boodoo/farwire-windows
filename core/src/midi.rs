//! MIDI on shared channels.
//!
//! A MIDI channel carries note and controller events instead of audio. While
//! its owner records, the events stream live to everyone in the session (so a
//! remote DAW can play its own instrument from someone else's keyboard), and
//! when the take ends the complete event list is published, hashed and signed
//! like an audio take, so it plays back in time with everyone's transport.
//!
//! Only channel voice messages travel (note on/off, aftertouch, controllers,
//! program change, pitch bend); system messages are dropped.

use serde::{Deserialize, Serialize};

/// One MIDI message at a sample position. In a take, `at` counts samples from
/// the take's start, at the take's sample rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiEvent {
    pub at: u64,
    /// Status byte and up to two data bytes; unused bytes are zero.
    pub data: [u8; 3],
}

/// Most events one take may hold (about 40 per second for 7 hours).
pub const MAX_TAKE_EVENTS: usize = 1_000_000;

/// True for the channel voice messages that travel, with data bytes in range.
pub fn is_voice(data: &[u8; 3]) -> bool {
    let status = data[0];
    if !(0x80..=0xEF).contains(&status) {
        return false;
    }
    let used = if matches!(status & 0xF0, 0xC0 | 0xD0) { 1 } else { 2 };
    data[1..1 + used].iter().all(|b| *b < 0x80)
}

/// The same message with unused data bytes cleared, so equal messages hash equally.
pub fn normalized(data: [u8; 3]) -> [u8; 3] {
    match data[0] & 0xF0 {
        0xC0 | 0xD0 => [data[0], data[1], 0],
        _ => data,
    }
}

/// True if the events are voice messages in time order.
pub fn is_well_formed(events: &[MidiEvent]) -> bool {
    events.len() <= MAX_TAKE_EVENTS
        && events.iter().all(|e| is_voice(&e.data))
        && events.windows(2).all(|w| w[0].at <= w[1].at)
}

pub fn hash_events(events: &[MidiEvent]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"farwire-midi-v1");
    for e in events {
        hasher.update(&e.at.to_le_bytes());
        hasher.update(&e.data);
    }
    *hasher.finalize().as_bytes()
}

/// Which notes a stream of events has left sounding, so they can be released
/// when the stream stops, jumps or is switched away. Never allocates.
#[derive(Clone, Copy, Debug, Default)]
pub struct HeldNotes {
    on: [u128; 16],
    sustain: u16,
}

impl HeldNotes {
    pub const fn new() -> Self {
        Self { on: [0; 16], sustain: 0 }
    }

    /// Notes what an outgoing message does to the held notes.
    pub fn track(&mut self, data: &[u8; 3]) {
        let ch = (data[0] & 0x0F) as usize;
        let bit = 1u128 << (data[1] & 0x7F);
        match data[0] & 0xF0 {
            0x90 if data[2] > 0 => self.on[ch] |= bit,
            0x90 | 0x80 => self.on[ch] &= !bit,
            0xB0 if data[1] == 64 => {
                if data[2] >= 64 {
                    self.sustain |= 1 << ch;
                } else {
                    self.sustain &= !(1 << ch);
                }
            }
            // All sound off / all notes off.
            0xB0 if data[1] == 120 || data[1] == 123 => self.on[ch] = 0,
            _ => {}
        }
    }

    pub fn any(&self) -> bool {
        self.sustain != 0 || self.on.iter().any(|n| *n != 0)
    }

    /// Sends a note off for every held note and lifts any held sustain pedal,
    /// then forgets them. `send` returns false when it has no room; what was not
    /// sent stays held, so calling again later finishes the job.
    pub fn release(&mut self, mut send: impl FnMut([u8; 3]) -> bool) {
        for ch in 0..16u8 {
            while self.on[ch as usize] != 0 {
                let note = self.on[ch as usize].trailing_zeros() as u8;
                if !send([0x80 | ch, note, 0]) {
                    return;
                }
                self.on[ch as usize] &= !(1u128 << note);
            }
            if self.sustain & (1 << ch) != 0 {
                if !send([0xB0 | ch, 64, 0]) {
                    return;
                }
                self.sustain &= !(1 << ch);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_voice_messages_pass() {
        assert!(is_voice(&[0x90, 60, 100]));
        assert!(is_voice(&[0xC3, 5, 0]));
        assert!(!is_voice(&[0xF0, 1, 2]), "sysex");
        assert!(!is_voice(&[0xF8, 0, 0]), "clock");
        assert!(!is_voice(&[0x90, 200, 1]), "data byte out of range");
        assert!(!is_voice(&[0x40, 1, 1]), "not a status byte");
    }

    #[test]
    fn held_notes_are_released() {
        let mut held = HeldNotes::new();
        held.track(&[0x90, 60, 100]);
        held.track(&[0x91, 64, 90]);
        held.track(&[0x90, 62, 100]);
        held.track(&[0x80, 62, 0]);
        held.track(&[0xB0, 64, 127]);
        let mut sent = Vec::new();
        held.release(|m| {
            sent.push(m);
            true
        });
        assert_eq!(sent, vec![[0x80, 60, 0], [0xB0, 64, 0], [0x81, 64, 0]]);
        assert!(!held.any());
    }

    #[test]
    fn release_resumes_when_out_of_room() {
        let mut held = HeldNotes::new();
        for n in 60..64 {
            held.track(&[0x90, n, 100]);
        }
        let mut sent = 0;
        held.release(|_| {
            sent += 1;
            sent <= 2
        });
        assert!(held.any());
        let mut rest = Vec::new();
        held.release(|m| {
            rest.push(m);
            true
        });
        assert_eq!(rest, vec![[0x80, 62, 0], [0x80, 63, 0]]);
    }
}
