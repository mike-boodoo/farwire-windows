//! State shared between the audio thread, the network thread and the editor.
//!
//! The audio thread only touches atomics, the lock-free rings and the
//! `ArcSwap` timeline. The mutexes here are for the network thread and the
//! editor, never for `process()`.

use arc_swap::ArcSwap;
use farwire::crdt::{Actor, FxKind, OpId};
use farwire::midi::MidiEvent;
use nih_plug::prelude::Enum;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU32};
use std::sync::Arc;

/// Samples per message from the audio thread to the network thread.
pub const CHUNK: usize = 128;

/// The order matters to DAWs: they save and automate the mode as a value from 0 to 1,
/// spread evenly over the variants. Send stays at 0 and Receive at 1, where they were
/// before the MIDI modes came in between, so older projects and automation keep their mode.
#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Record this track into your own shared channel.
    #[id = "send"]
    #[name = "Send"]
    Send,
    /// Stream the MIDI coming into this plugin (a keyboard, a MIDI track) into your own
    /// shared MIDI channel while Record is on.
    #[id = "send-midi"]
    #[name = "Send MIDI"]
    SendMidi,
    /// Play someone's shared MIDI channel out of this plugin's MIDI output, to drive an
    /// instrument in this DAW: live while they play, in time with the transport after.
    #[id = "receive-midi"]
    #[name = "Receive MIDI"]
    ReceiveMidi,
    /// Play someone's shared channel on this track.
    #[id = "receive"]
    #[name = "Receive"]
    Receive,
}

impl Mode {
    pub fn is_midi(self) -> bool {
        matches!(self, Mode::SendMidi | Mode::ReceiveMidi)
    }
    pub fn is_send(self) -> bool {
        matches!(self, Mode::Send | Mode::SendMidi)
    }
}

/// Saved with the DAW project.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// host:port of a farwire relay.
    pub relay: String,
    /// The session's room id (hex). Empty when not in a session.
    pub room: String,
    pub room_name: String,
    /// The invite secret (base32), when this project created the session or joined with the link.
    /// It lets anyone who has it in, so treat a project that holds it like the invite link.
    #[serde(default)]
    pub secret: String,
    /// The short code, when this project created the session.
    #[serde(default)]
    pub code: String,
    pub display_name: String,
    /// Name for the channel this instance records into.
    pub channel_name: String,
    /// The channel this instance records into, and the room it lives in.
    pub own_channel: Option<(String, OpId)>,
    /// The channel this instance plays in Receive mode, and the room it lives in.
    pub receive_channel: Option<(String, OpId)>,
    /// The MIDI channel this instance records into in Send MIDI mode, and its room.
    #[serde(default)]
    pub own_midi_channel: Option<(String, OpId)>,
    /// The MIDI channel this instance plays in Receive MIDI mode, and its room.
    #[serde(default)]
    pub receive_midi_channel: Option<(String, OpId)>,
    /// A farwire feature server (`host:port`, `http://host:port` or `https://host`) that picks which
    /// preloaded effect runs on this track. Empty: none.
    #[serde(default)]
    pub feature_server: String,
    /// Token for a feature server that requires one to read (its read or write token).
    /// Saved with the project, like the invite secret.
    #[serde(default)]
    pub feature_token: String,
    /// Host: the session is public, listed on its relay with this title and tags so anyone
    /// can find it and ask to join. Private (the default) unless the host turns this on.
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub public_title: String,
    /// Comma-separated: genre, tempo, "looking for vocals", the DAW…
    #[serde(default)]
    pub public_tags: String,
}

impl Config {
    pub fn own_in_room(&self) -> Option<OpId> {
        self.own_channel.as_ref().filter(|(room, _)| *room == self.room).map(|(_, id)| *id)
    }
    pub fn receive_in_room(&self) -> Option<OpId> {
        self.receive_channel.as_ref().filter(|(room, _)| *room == self.room).map(|(_, id)| *id)
    }
    pub fn own_midi_in_room(&self) -> Option<OpId> {
        self.own_midi_channel.as_ref().filter(|(room, _)| *room == self.room).map(|(_, id)| *id)
    }
    pub fn receive_midi_in_room(&self) -> Option<OpId> {
        self.receive_midi_channel.as_ref().filter(|(room, _)| *room == self.room).map(|(_, id)| *id)
    }
    /// The channel a mode records into or plays.
    pub fn channel_for(&self, mode: Mode) -> Option<OpId> {
        match mode {
            Mode::Send => self.own_in_room(),
            Mode::Receive => self.receive_in_room(),
            Mode::SendMidi => self.own_midi_in_room(),
            Mode::ReceiveMidi => self.receive_midi_in_room(),
        }
    }
    /// Picks the channel a mode records into or plays, in the current room.
    pub fn set_channel_for(&mut self, mode: Mode, channel: Option<OpId>) {
        let value = channel.map(|id| (self.room.clone(), id));
        match mode {
            Mode::Send => self.own_channel = value,
            Mode::Receive => self.receive_channel = value,
            Mode::SendMidi => self.own_midi_channel = value,
            Mode::ReceiveMidi => self.receive_midi_channel = value,
        }
    }
    /// Forgets every channel choice (a different session).
    pub fn clear_channels(&mut self) {
        self.own_channel = None;
        self.receive_channel = None;
        self.own_midi_channel = None;
        self.receive_midi_channel = None;
    }
}

/// A MIDI message in a block, `time` samples from the block's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MidiMsg {
    pub time: u32,
    pub data: [u8; 3],
}

/// A fixed-capacity list of MIDI messages for one block. Allocated once; pushing
/// past the capacity drops the message instead of allocating on the audio thread.
pub struct MidiBuf {
    msgs: Vec<MidiMsg>,
}

impl MidiBuf {
    pub fn with_capacity(cap: usize) -> Self {
        Self { msgs: Vec::with_capacity(cap.max(1)) }
    }
    /// False if the buffer was full and the message was dropped.
    pub fn push(&mut self, time: u32, data: [u8; 3]) -> bool {
        if self.msgs.len() == self.msgs.capacity() {
            return false;
        }
        self.msgs.push(MidiMsg { time, data });
        true
    }
    pub fn clear(&mut self) {
        self.msgs.clear();
    }
    pub fn len(&self) -> usize {
        self.msgs.len()
    }
    pub fn is_empty(&self) -> bool {
        self.msgs.is_empty()
    }
    pub fn as_slice(&self) -> &[MidiMsg] {
        &self.msgs
    }
    /// Orders by time, keeping the order of messages at the same time (a note off
    /// before a note on of the same note must stay that way). Never allocates.
    pub fn sort(&mut self) {
        for i in 1..self.msgs.len() {
            let mut j = i;
            while j > 0 && self.msgs[j - 1].time > self.msgs[j].time {
                self.msgs.swap(j - 1, j);
                j -= 1;
            }
        }
    }
}

/// Audio thread -> network thread.
pub enum ToNet {
    /// Recording started at this host timeline position. `midi`: into the MIDI channel.
    Start { pos: u64, rate: u32, midi: bool },
    Audio { len: u16, data: [f32; CHUNK] },
    /// A MIDI message played `at` samples after the take started.
    Midi { at: u64, data: [u8; 3] },
    /// Recording stopped after `len` samples.
    Stop { len: u64 },
}

/// Network thread -> audio thread, for Receive MIDI's live stream.
#[derive(Clone, Copy, Debug)]
pub enum LiveMidi {
    /// A message `at` host samples after the live take started.
    Event { at: u64, data: [u8; 3] },
    /// The live take changed or ended: release held notes and start timing afresh.
    Reset,
}

/// A finished take, rendered with the shared effects at the host's sample rate.
pub struct Clip {
    pub take: OpId,
    /// Host timeline position, in host samples.
    pub start: i64,
    pub samples: Arc<[f32]>,
}

/// A finished MIDI take, with event positions converted to host samples from `start`.
pub struct MidiClip {
    pub take: OpId,
    /// Host timeline position, in host samples.
    pub start: i64,
    pub events: Arc<[MidiEvent]>,
}

/// What Receive mode plays when the DAW's transport runs. Newer takes win where they overlap.
/// Receive MIDI plays every MIDI clip.
#[derive(Default)]
pub struct Timeline {
    pub clips: Vec<Clip>,
    pub midi: Vec<MidiClip>,
}

/// Editor -> network thread.
#[derive(Debug, Clone)]
pub enum Cmd {
    /// Reconnect with the relay and room now in the config.
    Reconnect,
    /// Start a new session with this name; this instance becomes its host.
    CreateRoom(String),
    /// Join with a pasted invite link or short code.
    Join(String),
    Leave,
    Admit(Actor),
    Deny(Actor),
    RemoveMember(Actor),
    RenameOwn(String),
    /// Make a new channel for this instance to record into.
    NewOwnChannel,
    AddFx(FxKind),
    SetFxParam { fx: OpId, param: String, value: f32 },
    RemoveFx(OpId),
    SetPrintGain(f32),
}

#[derive(Clone, Debug)]
pub struct ChannelView {
    pub id: OpId,
    pub name: String,
    pub owner: String,
    pub mine: bool,
    pub takes: usize,
    pub live: bool,
    /// Carries MIDI instead of audio.
    pub midi: bool,
}

#[derive(Clone, Debug)]
pub struct FxView {
    pub id: OpId,
    pub kind: FxKind,
    pub author: String,
    pub can_remove: bool,
    pub params: Vec<(String, f32)>,
}

#[derive(Clone, Debug)]
pub struct TakeView {
    pub author: String,
    pub start_secs: f64,
    pub len_secs: f64,
    pub lossless: bool,
    pub live: bool,
}

#[derive(Clone, Debug)]
pub struct MemberView {
    pub actor: Actor,
    pub name: String,
    /// "host", "invite link" or "let in by host".
    pub via: &'static str,
    pub is_me: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RoomView {
    pub name: String,
    pub short_id: String,
    /// What this person's status in the room is, in words.
    pub status: String,
    pub is_member: bool,
    pub is_host: bool,
    /// Shown when this instance knows the invite secret.
    pub invite_link: Option<String>,
    pub code: Option<String>,
    pub members: Vec<MemberView>,
    pub removed: Vec<String>,
    /// People knocking (host only): who and the name they gave.
    pub knocks: Vec<(Actor, String)>,
    /// Host: the session is set to public.
    pub public: bool,
    /// Host: where the public listing stands, in words.
    pub listing: String,
}

/// The window's search of public sessions.
#[derive(Clone, Debug, Default)]
pub struct BrowseView {
    /// The relay searched.
    pub relay: String,
    pub busy: bool,
    pub searched: bool,
    pub error: String,
    pub results: Vec<farwire::room::PublicSession>,
}

/// What the editor draws. Rebuilt by the network thread a few times a second.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub connected: bool,
    pub status: String,
    pub me: String,
    pub room: Option<RoomView>,
    pub channels: Vec<ChannelView>,
    /// The channel shown below the mode controls: your own in Send mode, the selected one in Receive mode.
    pub focus: Option<ChannelView>,
    pub fx: Vec<FxView>,
    pub print_gain_db: f32,
    pub takes: Vec<TakeView>,
    /// Waveform of the newest take on the focus channel.
    pub peaks: Vec<f32>,
    /// MIDI channels: the newest take's notes as (start, end, note), start and end
    /// as fractions of the take's length, for a small piano roll.
    pub notes: Vec<(f32, f32, u8)>,
    pub record_status: String,
}

#[derive(Default)]
pub struct Shared {
    pub timeline: ArcSwap<Timeline>,
    /// Receive mode: the selected channel has a take being recorded right now.
    pub live_active: AtomicBool,
    /// Receive MIDI mode: the selected MIDI channel has a take being played right now.
    pub live_midi_active: AtomicBool,
    /// MIDI messages that could not be passed on (a full ring or output buffer).
    pub midi_dropped: AtomicU64,
    /// Receive MIDI: the keys down right now, as bits (note `n` is bit `n % 64` of word `n / 64`).
    pub midi_notes: [AtomicU64; 2],
    pub recording: AtomicBool,
    /// Audio chunks the audio thread could not hand to the network thread.
    pub dropped: AtomicU64,
    /// Times the live stream ran dry and had to re-buffer.
    pub underruns: AtomicU64,
    /// Times the live stream had fallen behind and skipped late audio to catch up.
    pub live_catchups: AtomicU64,
    /// What the host gives this instance and what it gives back, for the window's input
    /// lights: the loudest sample into and out of the plugin since the window last looked
    /// (`f32` bits), and how many MIDI messages have come in.
    pub audio_in_peak: AtomicU32,
    pub audio_out_peak: AtomicU32,
    pub midi_in_count: AtomicU64,
    pub snapshot: Mutex<Snapshot>,
    /// Public sessions found by the last search.
    pub browse: Mutex<BrowseView>,
    pub commands: Mutex<Vec<Cmd>>,
    /// The preloaded effect the feature server has swapped in.
    pub feature: crate::feature::FeatureSlot,
    /// The feature server's state, in words, for the editor.
    pub feature_status: Mutex<String>,
    /// Messages from the feature server, scrolled across the top of the window.
    pub messages: Mutex<Vec<String>>,
}

impl Shared {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn send(&self, cmd: Cmd) {
        self.commands.lock().push(cmd);
    }
}
