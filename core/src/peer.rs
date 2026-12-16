//! One producer's replica. Transport-agnostic: local actions push frames into
//! `outbox`, and incoming frames are fed to `handle`.

use crate::audio;
use crate::crdt::{Actor, Body, FxKind, Identity, Op, OpId, Outcome, Session, SignedOp};
use crate::midi::{self, MidiEvent};
use crate::room::{self, Door, Invite, RoomId, RoomKey, Secret, WelcomeBody};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Frame {
    /// First frame on a connection: which room to join.
    Hello { room: String },
    /// Signed session change. Reliable; the relay logs these for late joiners.
    Op(SignedOp),
    /// Live audio while a take is being recorded. `offset` is in samples from the take's start.
    Audio { take: OpId, offset: u64, mulaw: Vec<u8> },
    /// Lossless PCM for a finished take, identified by its blake3 hash.
    Blob { hash: [u8; 32], pcm: Vec<f32> },
    /// An `Op`, `Audio` or `Blob` frame encrypted with the room key. `persist`
    /// tells the relay whether to keep it for people who join later (live audio: no).
    Sealed { persist: bool, nonce: [u8; 24], ct: Vec<u8> },
    /// Knocks and welcomes, readable before you have the room key.
    Door(Door),
    /// Directory: claim a short code for a room. Answered with `Registered`.
    Register { code: String, room: RoomId },
    Registered { ok: bool },
    /// Directory: which room is this short code? Answered with `Resolved`.
    Lookup { code: String },
    Resolved { room: Option<RoomId> },
    /// Live MIDI while a take on a MIDI channel is being recorded. `first` is the index
    /// of the first event in the take, so repeats are recognised. Sent sealed, not kept.
    Midi { take: OpId, first: u64, events: Vec<MidiEvent> },
    /// The complete event list of a finished MIDI take, identified by its hash.
    MidiBlob { hash: [u8; 32], events: Vec<MidiEvent> },
    /// Public directory: list, update or withdraw a public session (host only). Answered with `Ack`.
    PublishSession(crate::public::PublicSession),
    /// Public directory: publish or take down your profile. Answered with `Ack`.
    PublishProfile(crate::public::SignedProfile),
    /// Whether the relay took what was published, and if not, why.
    Ack { ok: bool, why: String },
    /// Public directory: public sessions and people matching `query`. Answered with `Browsed`.
    Browse { query: String },
    Browsed(crate::public::BrowseResult),
}

pub struct TakeAudio {
    pub channel: OpId,
    pub samples: Vec<f32>,
    /// False while this is only the live-stream copy.
    pub lossless: bool,
}

/// A MIDI take's events: the live copy while it records, the published list once it ends.
pub struct TakeMidi {
    pub channel: OpId,
    pub events: Vec<MidiEvent>,
    /// False while this is only the live-stream copy.
    pub lossless: bool,
}

struct Recording {
    channel: OpId,
    take: OpId,
    midi: bool,
}

/// Where this peer stands in its room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomStatus {
    /// Not tied to a room (tests, local tools).
    Unscoped,
    /// Have the key, waiting for the room's history to arrive.
    Loading,
    /// Joined by code: knocked, waiting for the host.
    WaitingForHost,
    /// Have the history but haven't joined yet (about to send the invite proof).
    NotJoined,
    Member,
    Removed,
    /// Reading and listening to a public session, without joining it.
    Viewing,
}

pub struct RoomCtx {
    pub id: RoomId,
    pub key: Option<RoomKey>,
    /// Present for the host and anyone who joined with the invite link.
    pub secret: Option<Secret>,
    /// Only reading a public session: never joins, knocks or makes changes.
    pub viewer: bool,
}

/// Cap on encrypted frames held while waiting for the room key.
const MAX_BACKLOG_BYTES: usize = 512 * 1024 * 1024;

pub struct Peer {
    id: Identity,
    replica: u32,
    pub session: Session,
    pub outbox: Vec<Frame>,
    pub takes: HashMap<OpId, TakeAudio>,
    /// Takes on MIDI channels.
    pub midi_takes: HashMap<OpId, TakeMidi>,
    /// Bumped whenever a take's audio or MIDI becomes lossless.
    pub blob_version: u64,
    /// Every op and blob this peer authored, to resend after a reconnect.
    authored: Vec<Frame>,
    recording: Option<Recording>,
    stray_blobs: Vec<([u8; 32], Vec<f32>)>,
    stray_midi: Vec<([u8; 32], Vec<MidiEvent>)>,
    pub room: Option<RoomCtx>,
    /// People knocking on a room this peer hosts: actor -> name they gave.
    pub knocks: BTreeMap<Actor, String>,
    denied: BTreeSet<Actor>,
    backlog: Vec<(bool, [u8; 24], Vec<u8>)>,
    backlog_bytes: usize,
    join_sent: bool,
    knock_sent: bool,
}

impl Peer {
    pub fn new() -> Self {
        Self::with_identity(Identity::generate())
    }

    pub fn with_identity(id: Identity) -> Self {
        Self {
            id,
            replica: rand::random(),
            session: Session::new(),
            outbox: Vec::new(),
            takes: HashMap::new(),
            midi_takes: HashMap::new(),
            blob_version: 0,
            authored: Vec::new(),
            recording: None,
            stray_blobs: Vec::new(),
            stray_midi: Vec::new(),
            room: None,
            knocks: BTreeMap::new(),
            denied: BTreeSet::new(),
            backlog: Vec::new(),
            backlog_bytes: 0,
            join_sent: false,
            knock_sent: false,
        }
    }

    /// Starts a new room hosted by this identity. Returns the peer and the invite (relay left blank).
    pub fn create_room(id: Identity, name: &str) -> (Self, Invite) {
        let secret = room::new_secret();
        let mut peer = Self::with_identity(id);
        let genesis_op = Op {
            id: OpId { lamport: 1, actor: peer.actor(), replica: peer.replica },
            body: Body::CreateRoom { name: name.to_string(), invite_key: room::invite_public_key(&secret) },
        };
        let genesis = peer.id.sign(&genesis_op);
        let room_id = room::room_id_of(&genesis);
        peer.session = Session::for_room(room_id);
        peer.room = Some(RoomCtx { id: room_id, key: Some(room::room_key(&secret)), secret: Some(secret), viewer: false });
        peer.session.apply(&genesis);
        let frame = peer.wire(Frame::Op(genesis), true);
        peer.authored.push(frame.clone());
        peer.outbox.push(frame);
        peer.join_sent = true;
        (peer, Invite { relay: String::new(), room: room_id, secret })
    }

    /// Opens a room this identity is joining (or rejoining): with the invite secret
    /// it admits itself; without it (joined by code) it knocks and waits for the host.
    pub fn open_room(id: Identity, room_id: RoomId, secret: Option<Secret>) -> Self {
        let mut peer = Self::with_identity(id);
        peer.session = Session::for_room(room_id);
        peer.room = Some(RoomCtx { id: room_id, key: secret.as_ref().map(room::room_key), secret, viewer: false });
        peer
    }

    /// Opens a public session to read and listen to, with the room key its listing gives.
    /// The peer never joins: the key can read the room but proves nothing, and the
    /// session ignores changes from anyone who isn't a member.
    pub fn view_room(id: Identity, room_id: RoomId, key: RoomKey) -> Self {
        let mut peer = Self::with_identity(id);
        peer.session = Session::for_room(room_id);
        peer.room = Some(RoomCtx { id: room_id, key: Some(key), secret: None, viewer: true });
        peer
    }

    /// Only reading a public session (see `view_room`).
    pub fn is_viewer(&self) -> bool {
        self.room.as_ref().map_or(false, |r| r.viewer)
    }

    /// Host: list the session publicly, or take it off the list.
    pub fn set_public(&mut self, public: bool) -> Result<OpId, &'static str> {
        self.local(Body::SetPublic { public })
    }

    /// The host has listed this session publicly.
    pub fn is_public(&self) -> bool {
        self.session.room.as_ref().map_or(false, |r| r.is_public())
    }

    pub fn room_status(&self) -> RoomStatus {
        let Some(room) = &self.room else { return RoomStatus::Unscoped };
        let me = self.actor();
        if self.session.is_removed(&me) {
            return RoomStatus::Removed;
        }
        if room.key.is_none() {
            return RoomStatus::WaitingForHost;
        }
        if self.session.room.is_none() {
            return RoomStatus::Loading;
        }
        if room.viewer {
            return RoomStatus::Viewing;
        }
        if self.session.is_member(&me) {
            RoomStatus::Member
        } else if room.secret.is_some() {
            RoomStatus::NotJoined
        } else {
            RoomStatus::WaitingForHost
        }
    }

    pub fn is_host(&self) -> bool {
        self.session.room.as_ref().map_or(false, |r| r.host == self.actor())
    }

    /// Call regularly once connected: sends the invite proof or a knock when needed.
    /// `name` is shown to the host when knocking.
    pub fn ensure_membership(&mut self, name: &str) {
        let Some(room) = &self.room else { return };
        if room.viewer {
            return;
        }
        let room_id = room.id;
        match self.room_status() {
            RoomStatus::NotJoined if !self.join_sent => {
                let secret = self.room.as_ref().and_then(|r| r.secret).expect("NotJoined implies a secret");
                let sig = room::sign_join(&secret, &room_id, &self.actor());
                if self.local(Body::Join { invite_sig: sig }).is_ok() {
                    self.join_sent = true;
                }
            }
            RoomStatus::WaitingForHost if !self.knock_sent && room.secret.is_none() => {
                let door = room::knock(&self.id, &room_id, name);
                self.authored.push(Frame::Door(door.clone()));
                self.outbox.push(Frame::Door(door));
                self.knock_sent = true;
            }
            _ => {}
        }
    }

    /// Host: let someone in who knocked. Records the admission and seals the room key to them.
    pub fn admit(&mut self, actor: Actor) -> Result<OpId, &'static str> {
        if !self.is_host() {
            return Err("only the host can admit people");
        }
        let room = self.room.as_ref().ok_or("not in a room")?;
        let (room_id, key) = (room.id, room.key.ok_or("no room key")?);
        let genesis = self.session.genesis.clone().ok_or("room not loaded")?;
        let body = bincode::serialize(&WelcomeBody { key, genesis }).expect("serializes");
        let (nonce, sealed) = room::box_seal(&self.id, &actor, &body).ok_or("that person's key is invalid")?;
        let id = self.local(Body::Admit { actor })?;
        let door = Frame::Door(Door::Welcome { room: room_id, to: actor, from: self.actor(), nonce, sealed });
        self.authored.push(door.clone());
        self.outbox.push(door);
        self.knocks.remove(&actor);
        Ok(id)
    }

    /// Host: ignore someone's knock (they can't knock again from this session).
    pub fn deny(&mut self, actor: Actor) {
        self.knocks.remove(&actor);
        self.denied.insert(actor);
    }

    /// Host: remove a member. Anything they do after this stops counting.
    pub fn remove_member(&mut self, actor: Actor) -> Result<OpId, &'static str> {
        self.local(Body::Remove { actor })
    }

    /// Wraps a frame for the wire: encrypted with the room key when in a room.
    fn wire(&self, inner: Frame, persist: bool) -> Frame {
        match self.room.as_ref().and_then(|r| r.key) {
            Some(key) => {
                let (nonce, ct) = room::seal(&key, &bincode::serialize(&inner).expect("frame serializes"));
                Frame::Sealed { persist, nonce, ct }
            }
            None => inner,
        }
    }

    pub fn actor(&self) -> Actor {
        self.id.actor()
    }

    pub fn authored(&self) -> &[Frame] {
        &self.authored
    }

    pub fn recording_take(&self) -> Option<OpId> {
        self.recording.as_ref().map(|r| r.take)
    }

    /// Makes, signs and applies a local op. Nothing is sent if our own rules reject it.
    fn local(&mut self, body: Body) -> Result<OpId, &'static str> {
        if self.is_viewer() {
            return Err("you're listening to a public session; join it to make changes");
        }
        if self.room.as_ref().map_or(false, |r| r.key.is_none()) {
            return Err("not admitted to the room yet");
        }
        let id = OpId { lamport: self.session.max_lamport + 1, actor: self.actor(), replica: self.replica };
        let signed = self.id.sign(&Op { id, body });
        match self.session.apply(&signed) {
            Outcome::Applied => {
                let frame = self.wire(Frame::Op(signed), true);
                self.authored.push(frame.clone());
                self.outbox.push(frame);
                Ok(id)
            }
            Outcome::Rejected(why) => Err(why),
            Outcome::Pending => Err("not possible yet: not a member, or refers to something not seen"),
            Outcome::Duplicate => Err("duplicate op"),
        }
    }

    pub fn set_profile(&mut self, name: &str) -> Result<OpId, &'static str> {
        self.local(Body::SetProfile { name: name.into() })
    }

    /// Panics if this peer can't make changes yet (in a room it hasn't joined); see `try_create_channel`.
    pub fn create_channel(&mut self, name: &str) -> OpId {
        self.try_create_channel(name, false).expect("creating a channel is allowed once in the session")
    }

    /// A new channel owned by this peer: an audio one, or a MIDI one. Fails while this
    /// peer isn't a member of its room yet.
    pub fn try_create_channel(&mut self, name: &str, midi: bool) -> Result<OpId, &'static str> {
        let name = name.into();
        self.local(if midi { Body::CreateMidiChannel { name } } else { Body::CreateChannel { name } })
    }

    /// A channel that carries MIDI. Peers that predate MIDI channels don't see it.
    /// Panics like `create_channel`.
    pub fn create_midi_channel(&mut self, name: &str) -> OpId {
        self.try_create_channel(name, true).expect("creating a channel is allowed once in the session")
    }

    pub fn rename_channel(&mut self, channel: OpId, name: &str) -> Result<OpId, &'static str> {
        self.local(Body::RenameChannel { channel, name: name.into() })
    }

    /// Starts recording at `start_sample` on the host timeline, running at `sample_rate`.
    pub fn start_take(&mut self, channel: OpId, start_sample: u64, sample_rate: u32) -> Result<OpId, &'static str> {
        if self.recording.is_some() {
            return Err("already recording");
        }
        let midi = self.session.channels.get(&channel).map_or(false, |c| c.midi);
        let take = self.local(Body::StartTake { channel, start_sample, sample_rate })?;
        if midi {
            self.midi_takes.insert(take, TakeMidi { channel, events: Vec::new(), lossless: true });
        } else {
            self.takes.insert(take, TakeAudio { channel, samples: Vec::new(), lossless: true });
        }
        self.recording = Some(Recording { channel, take, midi });
        Ok(take)
    }

    /// True while recording on a MIDI channel.
    pub fn recording_midi(&self) -> bool {
        self.recording.as_ref().map_or(false, |r| r.midi)
    }

    /// Feed played MIDI (positions from the take's start, in order): kept locally and
    /// streamed live to everyone else. Anything but channel voice messages is dropped.
    pub fn push_midi(&mut self, events: &[MidiEvent]) -> Result<(), &'static str> {
        let rec = self.recording.as_ref().filter(|r| r.midi).ok_or("not recording MIDI")?;
        let take = rec.take;
        let buf = self.midi_takes.get_mut(&take).expect("recording take exists");
        let first = buf.events.len() as u64;
        let mut last = buf.events.last().map_or(0, |e| e.at);
        let mut fresh = Vec::with_capacity(events.len());
        for e in events {
            if buf.events.len() + fresh.len() >= midi::MAX_TAKE_EVENTS {
                break;
            }
            if midi::is_voice(&e.data) {
                // Never let time run backwards inside a take.
                last = last.max(e.at);
                fresh.push(MidiEvent { at: last, data: midi::normalized(e.data) });
            }
        }
        if fresh.is_empty() {
            return Ok(());
        }
        buf.events.extend_from_slice(&fresh);
        let frame = self.wire(Frame::Midi { take, first, events: fresh }, false);
        self.outbox.push(frame);
        Ok(())
    }

    /// Stops recording on a MIDI channel: publishes the take's length and hash, and
    /// ships the complete event list. `len_samples` is how long the take ran.
    pub fn end_midi_take(&mut self, len_samples: u64) -> Result<OpId, &'static str> {
        if !self.recording_midi() {
            return Err("not recording MIDI");
        }
        let rec = self.recording.take().expect("checked above");
        let events = self.midi_takes[&rec.take].events.clone();
        let len = len_samples.max(events.last().map_or(0, |e| e.at + 1));
        let hash = midi::hash_events(&events);
        self.local(Body::EndTake { channel: rec.channel, take: rec.take, len_samples: len, hash })?;
        let blob = self.wire(Frame::MidiBlob { hash, events }, true);
        self.authored.push(blob.clone());
        self.outbox.push(blob);
        self.blob_version += 1;
        Ok(rec.take)
    }

    /// Feed captured audio: kept at full quality locally, streamed compressed to everyone else.
    pub fn push_audio(&mut self, pcm: &[f32]) -> Result<(), &'static str> {
        let rec = self.recording.as_ref().ok_or("not recording")?;
        let buf = self.takes.get_mut(&rec.take).expect("recording take exists");
        let offset = buf.samples.len() as u64;
        buf.samples.extend_from_slice(pcm);
        let take = rec.take;
        let frame = self.wire(Frame::Audio { take, offset, mulaw: audio::mulaw_encode(pcm) }, false);
        self.outbox.push(frame);
        Ok(())
    }

    /// Stops recording, publishes the take's hash, and ships the lossless audio.
    /// On a MIDI channel this is `end_midi_take` with the length taken from the last event.
    pub fn end_take(&mut self) -> Result<OpId, &'static str> {
        if self.recording_midi() {
            return self.end_midi_take(0);
        }
        let rec = self.recording.take().ok_or("not recording")?;
        let pcm = self.takes[&rec.take].samples.clone();
        let hash = audio::hash_pcm(&pcm);
        self.local(Body::EndTake { channel: rec.channel, take: rec.take, len_samples: pcm.len() as u64, hash })?;
        let blob = self.wire(Frame::Blob { hash, pcm }, true);
        self.authored.push(blob.clone());
        self.outbox.push(blob);
        self.blob_version += 1;
        Ok(rec.take)
    }

    pub fn add_fx(&mut self, channel: OpId, kind: FxKind, position: f64) -> Result<OpId, &'static str> {
        self.local(Body::AddFx { channel, kind, position })
    }

    pub fn set_fx_param(&mut self, channel: OpId, fx: OpId, param: &str, value: f32) -> Result<OpId, &'static str> {
        self.local(Body::SetFxParam { channel, fx, param: param.into(), value })
    }

    pub fn remove_fx(&mut self, channel: OpId, fx: OpId) -> Result<OpId, &'static str> {
        self.local(Body::RemoveFx { channel, fx })
    }

    pub fn set_monitor(&mut self, channel: OpId, gain_db: f32, mute: bool) -> Result<OpId, &'static str> {
        self.local(Body::SetMonitor { channel, gain_db, mute })
    }

    pub fn set_print_gain(&mut self, channel: OpId, gain_db: f32) -> Result<OpId, &'static str> {
        self.local(Body::SetPrintGain { channel, gain_db })
    }

    pub fn handle(&mut self, frame: Frame) {
        match frame {
            Frame::Sealed { persist, nonce, ct } => {
                let Some(room) = &self.room else { return };
                match room.key {
                    Some(key) => {
                        if let Some(inner) = room::open(&key, &nonce, &ct).and_then(|pt| bincode::deserialize::<Frame>(&pt).ok()) {
                            if matches!(
                                inner,
                                Frame::Op(_) | Frame::Audio { .. } | Frame::Blob { .. } | Frame::Midi { .. } | Frame::MidiBlob { .. }
                            ) {
                                self.handle_plain(inner);
                            }
                        }
                    }
                    None => {
                        // Can't read it yet: keep it until the host's welcome brings the key.
                        if persist && self.backlog_bytes + ct.len() <= MAX_BACKLOG_BYTES {
                            self.backlog_bytes += ct.len();
                            self.backlog.push((persist, nonce, ct));
                        }
                    }
                }
            }
            Frame::Door(door) => self.handle_door(door),
            other => {
                // Plain session frames only count outside rooms; inside one, everything is sealed.
                if self.room.is_none() {
                    self.handle_plain(other);
                }
            }
        }
    }

    fn handle_door(&mut self, door: Door) {
        let Some(room_id) = self.room.as_ref().map(|r| r.id) else { return };
        match door {
            Door::Knock { room, actor, name, sig } => {
                if room == room_id
                    && self.is_host()
                    && !self.session.is_member(&actor)
                    && !self.session.is_removed(&actor)
                    && !self.denied.contains(&actor)
                    && room::verify_knock(&room, &actor, &name, &sig)
                {
                    self.knocks.insert(actor, name);
                }
            }
            Door::Welcome { room, to, from, nonce, sealed } => {
                if room != room_id || to != self.actor() || self.room.as_ref().map_or(true, |r| r.key.is_some()) {
                    return;
                }
                let Some(body) = room::box_open(&self.id, &from, &nonce, &sealed) else { return };
                let Ok(w) = bincode::deserialize::<WelcomeBody>(&body) else { return };
                // The welcome must come from the room's host, proven by the genesis itself.
                let Ok(genesis_op) = w.genesis.verify() else { return };
                if room::room_id_of(&w.genesis) != room_id || genesis_op.id.actor != from {
                    return;
                }
                self.session.apply(&w.genesis);
                if let Some(r) = self.room.as_mut() {
                    r.key = Some(w.key);
                }
                for (persist, nonce, ct) in std::mem::take(&mut self.backlog) {
                    self.handle(Frame::Sealed { persist, nonce, ct });
                }
                self.backlog_bytes = 0;
            }
        }
    }

    fn handle_plain(&mut self, frame: Frame) {
        match frame {
            Frame::Op(signed) => {
                self.session.apply(&signed);
            }
            Frame::Audio { take, offset, mulaw } => {
                // Live audio is unsigned (the lossless copy is what gets verified), and it
                // never overwrites a lossless copy.
                let Some(channel) = self.channel_of_take(&take) else { return };
                let buf = self
                    .takes
                    .entry(take)
                    .or_insert(TakeAudio { channel, samples: Vec::new(), lossless: false });
                if buf.lossless {
                    return;
                }
                const MAX_LIVE: u64 = 48_000 * 60 * 30; // half an hour at 48 kHz
                if offset + mulaw.len() as u64 > MAX_LIVE {
                    return;
                }
                let pcm = audio::mulaw_decode(&mulaw);
                let end = offset as usize + pcm.len();
                if buf.samples.len() < end {
                    buf.samples.resize(end, 0.0);
                }
                buf.samples[offset as usize..end].copy_from_slice(&pcm);
            }
            Frame::Blob { hash, pcm } => {
                if audio::hash_pcm(&pcm) == hash && !self.stray_blobs.iter().any(|(h, _)| *h == hash) {
                    self.stray_blobs.push((hash, pcm));
                }
            }
            Frame::Midi { take, first, events } => {
                // Like live audio: unsigned, never overwrites the published list, and only
                // for takes the session knows are on a MIDI channel.
                let Some(channel) = self.channel_of_take(&take) else { return };
                if !self.session.channels[&channel].midi || !midi::is_well_formed(&events) {
                    return;
                }
                let buf = self.midi_takes.entry(take).or_insert(TakeMidi { channel, events: Vec::new(), lossless: false });
                if buf.lossless {
                    return;
                }
                let have = buf.events.len() as u64;
                if first > have {
                    // Some went missing (a reconnect): keep going with what arrives.
                } else if first + events.len() as u64 <= have {
                    return; // already have all of these
                }
                let skip = have.saturating_sub(first) as usize;
                let room = midi::MAX_TAKE_EVENTS.saturating_sub(buf.events.len());
                let last = buf.events.last().map_or(0, |e| e.at);
                buf.events.extend(events[skip..].iter().take(room).map(|e| MidiEvent { at: e.at.max(last), data: e.data }));
            }
            Frame::MidiBlob { hash, events } => {
                if midi::is_well_formed(&events) && midi::hash_events(&events) == hash && !self.stray_midi.iter().any(|(h, _)| *h == hash) {
                    self.stray_midi.push((hash, events));
                }
            }
            _ => {}
        }
        self.adopt_blobs();
    }

    pub fn channel_of_take(&self, take: &OpId) -> Option<OpId> {
        self.session
            .channels
            .iter()
            .find(|(_, ch)| ch.takes.contains_key(take))
            .map(|(id, _)| *id)
    }

    /// Swaps a live-stream copy for the lossless audio once both the blob and
    /// the owner's signed hash for it have arrived (in either order).
    fn adopt_blobs(&mut self) {
        self.adopt_midi();
        if self.stray_blobs.is_empty() {
            return;
        }
        let blobs = std::mem::take(&mut self.stray_blobs);
        for (hash, pcm) in blobs {
            let found = self.session.channels.iter().find_map(|(cid, ch)| {
                ch.takes
                    .iter()
                    .find(|(_, t)| t.end.map_or(false, |(_, h)| h == hash))
                    .map(|(tid, _)| (*cid, *tid))
            });
            match found {
                Some((channel, take)) => {
                    let already = self.takes.get(&take).map_or(false, |t| t.lossless && t.samples == pcm);
                    if !already {
                        self.takes.insert(take, TakeAudio { channel, samples: pcm, lossless: true });
                        self.blob_version += 1;
                    }
                }
                None => self.stray_blobs.push((hash, pcm)),
            }
        }
    }

    /// The MIDI version of `adopt_blobs`.
    fn adopt_midi(&mut self) {
        if self.stray_midi.is_empty() {
            return;
        }
        for (hash, events) in std::mem::take(&mut self.stray_midi) {
            let found = self.session.channels.iter().filter(|(_, ch)| ch.midi).find_map(|(cid, ch)| {
                ch.takes
                    .iter()
                    .find(|(_, t)| t.end.map_or(false, |(_, h)| h == hash))
                    .map(|(tid, _)| (*cid, *tid))
            });
            match found {
                Some((channel, take)) => {
                    let already = self.midi_takes.get(&take).map_or(false, |t| t.lossless && t.events == events);
                    if !already {
                        self.midi_takes.insert(take, TakeMidi { channel, events, lossless: true });
                        self.blob_version += 1;
                    }
                }
                None => self.stray_midi.push((hash, events)),
            }
        }
    }

    /// The take through the channel's shared effect chain and print level, at the take's own rate.
    pub fn render_print(&self, take: &OpId) -> Option<Vec<f32>> {
        let buf = self.takes.get(take)?;
        let ch = self.session.channels.get(&buf.channel)?;
        let rate = ch.takes.get(take)?.sample_rate;
        let mut out = audio::render_chain(&self.session.fx_chain(&buf.channel), &buf.samples, rate);
        let g = audio::db_to_lin(ch.print_gain_db.value);
        out.iter_mut().for_each(|s| *s *= g);
        Some(out)
    }

    /// What this person hears: the print render through their own monitor fader.
    pub fn render_monitor(&self, take: &OpId) -> Option<Vec<f32>> {
        let buf = self.takes.get(take)?;
        let ch = self.session.channels.get(&buf.channel)?;
        let mut out = self.render_print(take)?;
        let (gain_db, mute) = ch.monitor.get(&self.actor()).map_or((0.0, false), |r| r.value);
        let g = if mute { 0.0 } else { audio::db_to_lin(gain_db) };
        out.iter_mut().for_each(|s| *s *= g);
        Some(out)
    }
}

impl Default for Peer {
    fn default() -> Self {
        Self::new()
    }
}
