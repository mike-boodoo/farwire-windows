//! Session state as an op-based CRDT.
//!
//! Every op is signed by its author's ed25519 key, and the author's public key
//! *is* their identity, so attribution cannot be forged. Things that get created
//! (channels, takes, effects) are identified by the id of the op that created
//! them, so ids never collide. Mutable fields are last-writer-wins registers
//! ordered by (lamport clock, actor). Ops that arrive before the thing they
//! refer to are parked and retried, so delivery order does not matter.
//!
//! A session can be tied to a room (`Session::for_room`). Then its first op
//! must be the room's genesis, whose hash is the room id, and only members may
//! change anything: the host, anyone who proves they hold the invite link, and
//! anyone the host admits. Ops from someone not (yet) admitted wait. When the
//! host removes someone, the state is rebuilt from the log in a fixed order, so
//! every replica agrees on which of that person's ops count, whatever order
//! things arrived in.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use crate::room::{self, RoomId};
use std::collections::{BTreeMap, HashSet};

pub type Actor = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OpId {
    pub lamport: u64,
    pub actor: Actor,
    /// Random per replica, so two plugin instances run by the same person
    /// (same key) never mint the same id.
    pub replica: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FxKind {
    /// param: "db"
    Gain,
    /// param: "cutoff_hz"
    LowPass,
    /// param: "cutoff_hz"
    HighPass,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Body {
    /// The first op of a room. Its author is the host. Room id = hash of this op.
    CreateRoom { name: String, invite_key: [u8; 32] },
    /// Self-admission by someone holding the invite link (`sig` from the invite key, bound to the author).
    Join { invite_sig: Vec<u8> },
    /// Host only: let someone in (after they knocked).
    Admit { actor: Actor },
    /// Host only: remove someone. Their ops made after this one stop counting, and they can't rejoin with the same key.
    Remove { actor: Actor },
    /// The author's display name. Last write wins.
    SetProfile { name: String },
    /// Author becomes the channel's owner. Channel id = this op's id.
    CreateChannel { name: String },
    /// Owner only.
    RenameChannel { channel: OpId, name: String },
    /// Owner only. Take id = this op's id.
    /// `start_sample` is the host timeline position at `sample_rate`.
    StartTake { channel: OpId, start_sample: u64, sample_rate: u32 },
    /// Owner only. `hash` is blake3 of the lossless PCM.
    EndTake { channel: OpId, take: OpId, len_samples: u64, hash: [u8; 32] },
    /// Anyone. Effect id = this op's id; the author is recorded on the effect.
    AddFx { channel: OpId, kind: FxKind, position: f64 },
    /// Anyone.
    SetFxParam { channel: OpId, fx: OpId, param: String, value: f32 },
    /// The effect's author or the channel owner.
    RemoveFx { channel: OpId, fx: OpId },
    /// The author's private monitor mix for this channel.
    SetMonitor { channel: OpId, gain_db: f32, mute: bool },
    /// The shared "print" mix level. Anyone.
    SetPrintGain { channel: OpId, gain_db: f32 },
    /// Like `CreateChannel`, for a channel that carries MIDI instead of audio. Its takes
    /// use `StartTake` and `EndTake` the same way; `EndTake`'s hash is of the event list.
    /// Added after the others, so peers that predate it ignore MIDI channels.
    CreateMidiChannel { name: String },
    /// Host only: list the session publicly, so anyone can find it, read it and listen
    /// to it (not join it or change it), or take it off the list. Last write wins.
    /// Added after the others, so peers that predate it ignore it.
    SetPublic { public: bool },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Op {
    pub id: OpId,
    pub body: Body,
}

/// An op as it travels: the exact signed bytes plus the signature.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignedOp {
    pub payload: Vec<u8>,
    pub sig: Vec<u8>,
}

impl SignedOp {
    /// Checks the signature against the actor named inside the payload.
    pub fn verify(&self) -> Result<Op, &'static str> {
        let op: Op = bincode::deserialize(&self.payload).map_err(|_| "malformed op")?;
        let key = VerifyingKey::from_bytes(&op.id.actor).map_err(|_| "bad actor key")?;
        let sig = Signature::from_slice(&self.sig).map_err(|_| "bad signature encoding")?;
        key.verify(&self.payload, &sig).map_err(|_| "signature does not match author")?;
        Ok(op)
    }
}

pub struct Identity {
    key: SigningKey,
}

impl Identity {
    pub fn generate() -> Self {
        Self { key: SigningKey::generate(&mut rand::rngs::OsRng) }
    }
    pub fn from_secret(secret: &[u8; 32]) -> Self {
        Self { key: SigningKey::from_bytes(secret) }
    }
    /// The private key. Store it to keep the same identity across sessions.
    pub fn secret(&self) -> [u8; 32] {
        self.key.to_bytes()
    }
    pub fn actor(&self) -> Actor {
        self.key.verifying_key().to_bytes()
    }
    pub fn sign_bytes(&self, msg: &[u8]) -> [u8; 64] {
        self.key.sign(msg).to_bytes()
    }
    /// This identity as an X25519 secret, for sealed boxes.
    pub fn x25519_secret(&self) -> [u8; 32] {
        self.key.to_scalar_bytes()
    }
    pub fn sign(&self, op: &Op) -> SignedOp {
        let payload = bincode::serialize(op).expect("op serializes");
        let sig = self.key.sign(&payload).to_bytes().to_vec();
        SignedOp { payload, sig }
    }
}

/// Last-writer-wins register.
#[derive(Clone, Debug, PartialEq)]
pub struct Lww<T> {
    pub value: T,
    pub at: OpId,
}

impl<T> Lww<T> {
    fn new(value: T, at: OpId) -> Self {
        Self { value, at }
    }
    fn set(&mut self, value: T, at: OpId) {
        if at > self.at {
            self.value = value;
            self.at = at;
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Take {
    pub author: Actor,
    pub start_sample: u64,
    pub sample_rate: u32,
    /// (length in samples, blake3 of lossless PCM) once recording has ended.
    pub end: Option<(u64, [u8; 32])>,
    end_at: Option<OpId>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fx {
    pub author: Actor,
    pub kind: FxKind,
    pub position: f64,
    pub params: BTreeMap<String, Lww<f32>>,
    pub removed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Channel {
    pub owner: Actor,
    /// Carries MIDI instead of audio.
    pub midi: bool,
    pub name: Lww<String>,
    pub takes: BTreeMap<OpId, Take>,
    pub fx: BTreeMap<OpId, Fx>,
    pub print_gain_db: Lww<f32>,
    /// Per-person monitor mix: (gain_db, mute).
    pub monitor: BTreeMap<Actor, Lww<(f32, bool)>>,
}

/// An effect with its parameters resolved, in chain order.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedFx {
    pub id: OpId,
    pub author: Actor,
    pub kind: FxKind,
    pub params: BTreeMap<String, f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Applied,
    Duplicate,
    /// Refers to something not seen yet; parked until it arrives.
    Pending,
    Rejected(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// Created the room.
    Host,
    /// Held the invite link.
    Invite,
    /// Knocked and was let in by the host.
    Admitted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoomState {
    pub id: RoomId,
    pub name: String,
    pub host: Actor,
    pub invite_key: [u8; 32],
    pub members: BTreeMap<Actor, Via>,
    /// Who was removed, and by which op. Removed people stay in `members` (their
    /// earlier work still counts); use `Session::is_member` for who is in now.
    pub removed: BTreeMap<Actor, OpId>,
    /// Listed publicly, and the op that last said so (see `Body::SetPublic`).
    pub public: Option<(bool, OpId)>,
}

impl RoomState {
    /// The host has listed this session publicly.
    pub fn is_public(&self) -> bool {
        self.public.map_or(false, |(p, _)| p)
    }
}

/// More than this many ops from people not admitted, and further ones are refused.
const MAX_WAITING_OPS: usize = 10_000;

#[derive(Default)]
pub struct Session {
    pub channels: BTreeMap<OpId, Channel>,
    pub names: BTreeMap<Actor, Lww<String>>,
    pub max_lamport: u64,
    /// Bumped every time an op is applied; cheap change detection.
    pub version: u64,
    /// The room this session belongs to, once its genesis has arrived.
    pub room: Option<RoomState>,
    /// The genesis as signed, kept so it can be handed to people the host admits.
    pub genesis: Option<SignedOp>,
    expected_room: Option<RoomId>,
    seen: HashSet<OpId>,
    pending: Vec<Op>,
    /// Every applied op, for rebuilding after a removal.
    log: Vec<Op>,
    rebuild_needed: bool,
}

impl Session {
    /// A session not tied to a room: anyone's signed ops count. For tests and local tools.
    pub fn new() -> Self {
        Self::default()
    }

    /// A session for one room: only that room's genesis is accepted, and only members may act.
    pub fn for_room(room: RoomId) -> Self {
        Self { expected_room: Some(room), ..Self::default() }
    }

    pub fn expected_room(&self) -> Option<RoomId> {
        self.expected_room
    }

    pub fn is_member(&self, actor: &Actor) -> bool {
        match (&self.expected_room, &self.room) {
            (None, _) => true,
            (Some(_), Some(r)) => r.members.contains_key(actor) && !r.removed.contains_key(actor),
            (Some(_), None) => false,
        }
    }

    pub fn is_removed(&self, actor: &Actor) -> bool {
        self.room.as_ref().map_or(false, |r| r.removed.contains_key(actor))
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn apply(&mut self, signed: &SignedOp) -> Outcome {
        let op = match signed.verify() {
            Ok(op) => op,
            Err(why) => return Outcome::Rejected(why),
        };
        if let Body::CreateRoom { .. } = op.body {
            match self.expected_room {
                None => return Outcome::Rejected("this session is not tied to a room"),
                Some(expected) if expected != room::room_id_of(signed) => {
                    return Outcome::Rejected("not this room's genesis")
                }
                Some(_) => {
                    if self.genesis.is_none() {
                        self.genesis = Some(signed.clone());
                    }
                }
            }
        }
        self.max_lamport = self.max_lamport.max(op.id.lamport);
        let outcome = self.apply_verified(op);
        if self.rebuild_needed {
            self.rebuild();
        }
        outcome
    }

    fn apply_verified(&mut self, op: Op) -> Outcome {
        if self.seen.contains(&op.id) || self.pending.iter().any(|p| p.id == op.id) {
            return Outcome::Duplicate;
        }
        let outcome = self.try_apply(&op);
        match outcome {
            Outcome::Pending => {
                if self.pending.len() >= MAX_WAITING_OPS {
                    return Outcome::Rejected("too many ops waiting");
                }
                self.pending.push(op)
            }
            Outcome::Applied => {
                self.seen.insert(op.id);
                self.version += 1;
                self.log.push(op);
                self.drain_pending();
            }
            Outcome::Rejected(_) => {
                self.seen.insert(op.id);
            }
            Outcome::Duplicate => {}
        }
        outcome
    }

    /// Replays every op in id order. Run after a removal so all replicas agree
    /// on exactly which of the removed person's ops count.
    fn rebuild(&mut self) {
        let mut ops = std::mem::take(&mut self.log);
        ops.append(&mut self.pending);
        ops.sort_by_key(|o| o.id);
        ops.dedup_by_key(|o| o.id);
        self.channels.clear();
        self.names.clear();
        self.room = None;
        self.seen.clear();
        for op in ops {
            self.apply_verified(op);
        }
        self.rebuild_needed = false;
        self.version += 1;
    }

    fn drain_pending(&mut self) {
        loop {
            let mut progressed = false;
            let parked = std::mem::take(&mut self.pending);
            for op in parked {
                match self.try_apply(&op) {
                    Outcome::Pending => self.pending.push(op),
                    Outcome::Applied => {
                        self.seen.insert(op.id);
                        self.version += 1;
                        self.log.push(op);
                        progressed = true;
                    }
                    _ => {
                        self.seen.insert(op.id);
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    fn try_apply(&mut self, op: &Op) -> Outcome {
        let who = op.id.actor;
        let at = op.id;
        match self.check_membership(op) {
            Some(outcome) => return outcome,
            None => {}
        }
        if let Body::SetProfile { name } = &op.body {
            match self.names.get_mut(&who) {
                Some(reg) => reg.set(name.clone(), at),
                None => {
                    self.names.insert(who, Lww::new(name.clone(), at));
                }
            }
            return Outcome::Applied;
        }
        if let Body::CreateChannel { name } | Body::CreateMidiChannel { name } = &op.body {
            self.channels.insert(
                at,
                Channel {
                    owner: who,
                    midi: matches!(op.body, Body::CreateMidiChannel { .. }),
                    name: Lww::new(name.clone(), at),
                    takes: BTreeMap::new(),
                    fx: BTreeMap::new(),
                    print_gain_db: Lww::new(0.0, at),
                    monitor: BTreeMap::new(),
                },
            );
            return Outcome::Applied;
        }
        let channel_id = match &op.body {
            Body::RenameChannel { channel, .. }
            | Body::StartTake { channel, .. }
            | Body::EndTake { channel, .. }
            | Body::AddFx { channel, .. }
            | Body::SetFxParam { channel, .. }
            | Body::RemoveFx { channel, .. }
            | Body::SetMonitor { channel, .. }
            | Body::SetPrintGain { channel, .. } => *channel,
            _ => unreachable!("handled above"),
        };
        let Some(ch) = self.channels.get_mut(&channel_id) else {
            return Outcome::Pending;
        };
        match &op.body {
            Body::CreateChannel { .. }
            | Body::CreateMidiChannel { .. }
            | Body::SetProfile { .. }
            | Body::CreateRoom { .. }
            | Body::Join { .. }
            | Body::Admit { .. }
            | Body::Remove { .. }
            | Body::SetPublic { .. } => unreachable!("handled above"),
            Body::RenameChannel { name, .. } => {
                if who != ch.owner {
                    return Outcome::Rejected("only the owner can rename a channel");
                }
                ch.name.set(name.clone(), at);
            }
            Body::StartTake { start_sample, sample_rate, .. } => {
                if who != ch.owner {
                    return Outcome::Rejected("only the owner can record on a channel");
                }
                if *sample_rate == 0 {
                    return Outcome::Rejected("sample rate must be positive");
                }
                ch.takes.insert(
                    at,
                    Take {
                        author: who,
                        start_sample: *start_sample,
                        sample_rate: *sample_rate,
                        end: None,
                        end_at: None,
                    },
                );
            }
            Body::EndTake { take, len_samples, hash, .. } => {
                if who != ch.owner {
                    return Outcome::Rejected("only the owner can end a take");
                }
                let Some(t) = ch.takes.get_mut(take) else {
                    return Outcome::Pending;
                };
                // If the owner somehow ends a take twice, the earliest op wins everywhere.
                if t.end_at.map_or(true, |prev| at < prev) {
                    t.end = Some((*len_samples, *hash));
                    t.end_at = Some(at);
                }
            }
            Body::AddFx { kind, position, .. } => {
                ch.fx.insert(
                    at,
                    Fx {
                        author: who,
                        kind: *kind,
                        position: *position,
                        params: BTreeMap::new(),
                        removed: false,
                    },
                );
            }
            Body::SetFxParam { fx, param, value, .. } => {
                let Some(f) = ch.fx.get_mut(fx) else {
                    return Outcome::Pending;
                };
                match f.params.get_mut(param) {
                    Some(reg) => reg.set(*value, at),
                    None => {
                        f.params.insert(param.clone(), Lww::new(*value, at));
                    }
                }
            }
            Body::RemoveFx { fx, .. } => {
                let owner = ch.owner;
                let Some(f) = ch.fx.get_mut(fx) else {
                    return Outcome::Pending;
                };
                if who != f.author && who != owner {
                    return Outcome::Rejected("only the effect's author or the channel owner can remove it");
                }
                f.removed = true;
            }
            Body::SetMonitor { gain_db, mute, .. } => match ch.monitor.get_mut(&who) {
                Some(reg) => reg.set((*gain_db, *mute), at),
                None => {
                    ch.monitor.insert(who, Lww::new((*gain_db, *mute), at));
                }
            },
            Body::SetPrintGain { gain_db, .. } => ch.print_gain_db.set(*gain_db, at),
        }
        Outcome::Applied
    }

    /// Room rules. Returns an outcome for room ops and for anything that must wait
    /// or be refused; `None` lets an ordinary op through.
    fn check_membership(&mut self, op: &Op) -> Option<Outcome> {
        let who = op.id.actor;
        let at = op.id;
        let Some(expected) = self.expected_room else {
            return match op.body {
                Body::CreateRoom { .. } | Body::Join { .. } | Body::Admit { .. } | Body::Remove { .. } | Body::SetPublic { .. } => {
                    Some(Outcome::Rejected("room ops need a session tied to a room"))
                }
                _ => None,
            };
        };
        if let Body::CreateRoom { name, invite_key } = &op.body {
            if self.room.is_some() {
                return Some(Outcome::Rejected("the room already exists"));
            }
            self.room = Some(RoomState {
                id: expected,
                name: name.clone(),
                host: who,
                invite_key: *invite_key,
                members: BTreeMap::from([(who, Via::Host)]),
                removed: BTreeMap::new(),
                public: None,
            });
            return Some(Outcome::Applied);
        }
        let Some(room) = self.room.as_mut() else {
            return Some(Outcome::Pending); // nothing counts before the genesis
        };
        if let Some(removed_at) = room.removed.get(&who) {
            if at > *removed_at {
                return Some(Outcome::Rejected("removed from the room"));
            }
        }
        match &op.body {
            // Ops made after a removal were refused above; anything made before it still
            // counts, whenever it arrives. That keeps every replica in agreement.
            Body::Join { invite_sig } => {
                if !room::verify_join(&room.invite_key, &room.id, &who, invite_sig) {
                    return Some(Outcome::Rejected("invite proof does not match this room"));
                }
                room.members.entry(who).or_insert(Via::Invite);
                Some(Outcome::Applied)
            }
            Body::Admit { actor } => {
                if who != room.host {
                    return Some(Outcome::Rejected("only the host can admit people"));
                }
                if room.removed.get(actor).map_or(false, |removed_at| at > *removed_at) {
                    return Some(Outcome::Rejected("that person was removed"));
                }
                room.members.entry(*actor).or_insert(Via::Admitted);
                Some(Outcome::Applied)
            }
            Body::Remove { actor } => {
                if who != room.host {
                    return Some(Outcome::Rejected("only the host can remove people"));
                }
                if *actor == room.host {
                    return Some(Outcome::Rejected("the host can't be removed"));
                }
                let first = room.removed.get(actor).map_or(true, |prev| at < *prev);
                if first {
                    // They stay in `members` so their earlier ops keep counting; `removed` marks the cut-off.
                    room.removed.insert(*actor, at);
                    self.rebuild_needed = true;
                }
                Some(Outcome::Applied)
            }
            Body::SetPublic { public } => {
                if who != room.host {
                    return Some(Outcome::Rejected("only the host can make a session public or private"));
                }
                if room.public.map_or(true, |(_, prev)| at > prev) {
                    room.public = Some((*public, at));
                }
                Some(Outcome::Applied)
            }
            _ if !room.members.contains_key(&who) => Some(Outcome::Pending),
            _ => None,
        }
    }

    /// Display name for an actor, or a short hex id if they have not set one.
    pub fn name_of(&self, actor: &Actor) -> String {
        match self.names.get(actor) {
            Some(n) if !n.value.is_empty() => n.value.clone(),
            _ => short_id(actor),
        }
    }

    /// Live effects on a channel, in signal-flow order.
    pub fn fx_chain(&self, channel: &OpId) -> Vec<ResolvedFx> {
        let Some(ch) = self.channels.get(channel) else {
            return Vec::new();
        };
        let mut chain: Vec<(&OpId, &Fx)> = ch.fx.iter().filter(|(_, f)| !f.removed).collect();
        chain.sort_by(|a, b| a.1.position.total_cmp(&b.1.position).then(a.0.cmp(b.0)));
        chain
            .into_iter()
            .map(|(id, f)| ResolvedFx {
                id: *id,
                author: f.author,
                kind: f.kind,
                params: f.params.iter().map(|(k, v)| (k.clone(), v.value)).collect(),
            })
            .collect()
    }
}

pub fn short_id(actor: &Actor) -> String {
    actor[..4].iter().map(|b| format!("{b:02x}")).collect()
}
