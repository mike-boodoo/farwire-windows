//! State shared between the audio thread, the network thread and the editor.
//!
//! The audio thread only touches atomics, the lock-free rings and the
//! `ArcSwap` timeline. The mutexes here are for the network thread and the
//! editor, never for `process()`.

use arc_swap::ArcSwap;
use farwire::crdt::{Actor, FxKind, OpId};
use nih_plug::prelude::Enum;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

/// Samples per message from the audio thread to the network thread.
pub const CHUNK: usize = 128;

#[derive(Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Record this track into your own shared channel.
    #[id = "send"]
    #[name = "Send"]
    Send,
    /// Play someone's shared channel on this track.
    #[id = "receive"]
    #[name = "Receive"]
    Receive,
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
    /// A farwire feature server (`host:port`, `http://host:port` or `https://host`) that picks which
    /// preloaded effect runs on this track. Empty: none.
    #[serde(default)]
    pub feature_server: String,
    /// Token for a feature server that requires one to read (its read or write token).
    /// Saved with the project, like the invite secret.
    #[serde(default)]
    pub feature_token: String,
}

impl Config {
    pub fn own_in_room(&self) -> Option<OpId> {
        self.own_channel.as_ref().filter(|(room, _)| *room == self.room).map(|(_, id)| *id)
    }
    pub fn receive_in_room(&self) -> Option<OpId> {
        self.receive_channel.as_ref().filter(|(room, _)| *room == self.room).map(|(_, id)| *id)
    }
}

/// Audio thread -> network thread.
pub enum ToNet {
    /// Recording started at this host timeline position.
    Start { pos: u64, rate: u32 },
    Audio { len: u16, data: [f32; CHUNK] },
    Stop,
}

/// A finished take, rendered with the shared effects at the host's sample rate.
pub struct Clip {
    pub take: OpId,
    /// Host timeline position, in host samples.
    pub start: i64,
    pub samples: Arc<[f32]>,
}

/// What Receive mode plays when the DAW's transport runs. Newer takes win where they overlap.
#[derive(Default)]
pub struct Timeline {
    pub clips: Vec<Clip>,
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
    pub record_status: String,
}

#[derive(Default)]
pub struct Shared {
    pub timeline: ArcSwap<Timeline>,
    /// Receive mode: the selected channel has a take being recorded right now.
    pub live_active: AtomicBool,
    pub recording: AtomicBool,
    /// Audio chunks the audio thread could not hand to the network thread.
    pub dropped: AtomicU64,
    /// Times the live stream ran dry and had to re-buffer.
    pub underruns: AtomicU64,
    pub snapshot: Mutex<Snapshot>,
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
