//! The network thread. Owns the replica (`Peer`) and the relay connection,
//! turns recorded audio and MIDI from the audio thread into a take, feeds live
//! audio, live MIDI and finished takes back to the audio thread, and keeps the
//! editor's snapshot current.

use crate::shared::{
    ChannelView, Clip, Cmd, Config, FxView, LiveMidi, MemberView, MidiClip, Mode, RoomView, Shared, Snapshot, TakeView, Timeline, ToNet,
};
use arc_swap::ArcSwap;
use farwire::audio::{self, FxState, Resampler};
use farwire::crdt::{short_id, FxKind, Identity, OpId, ResolvedFx, Via};
use farwire::midi::{HeldNotes, MidiEvent};
use farwire::net::Client;
use farwire::peer::{Peer, RoomStatus};
use farwire::room::{self, Invite, JoinTarget};
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Recorded audio is sent to the relay in pieces of about 10 ms.
const SEND_PIECE_MS: u32 = 10;
const PARAM_SEND_INTERVAL: Duration = Duration::from_millis(50);
const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(50);
const PEAK_POINTS: usize = 240;

pub struct EngineIo {
    pub from_rt: rtrb::Consumer<ToNet>,
    pub live: rtrb::Producer<f32>,
    pub live_midi: rtrb::Producer<LiveMidi>,
}

struct CachedMidiClip {
    lossless: bool,
    len: usize,
    clip: Arc<[MidiEvent]>,
    start: i64,
}

struct LiveMidiFeed {
    take: OpId,
    /// Events of the take already handed to the audio thread.
    forwarded: usize,
    rate: u32,
}

struct CachedClip {
    lossless: bool,
    len: usize,
    chain: Vec<ResolvedFx>,
    gain_db: f32,
    clip_samples: Arc<[f32]>,
    start: i64,
}

struct LiveFeed {
    take: OpId,
    forwarded: usize,
    rate: u32,
    chain: Vec<ResolvedFx>,
    gain_db: f32,
    fx: FxState,
    resampler: Resampler,
}

pub struct Engine {
    shared: Arc<Shared>,
    config: Arc<RwLock<Config>>,
    mode: Box<dyn Fn() -> Mode + Send>,
    io: EngineIo,
    host_rate: u32,
    secret: [u8; 32],

    peer: Peer,
    client: Option<Client>,
    conn_key: (String, String),
    next_attempt: Instant,
    status: String,
    last_profile_try: Instant,
    code_registered: bool,
    next_code_try: Instant,
    /// What this connection has listed publicly: (code, title, tags, host name, people).
    listed: Option<(String, String, Vec<String>, String, u32)>,
    last_listing: Instant,

    rec_take: Option<OpId>,
    /// The audio thread is recording but the take couldn't start yet (still joining the
    /// session): (where it started, rate, MIDI, audio samples let go since). Retried each tick.
    rec_waiting: Option<(u64, u32, bool, u64)>,
    /// Where the take being recorded started: (position, rate, MIDI).
    rec_params: Option<(u64, u32, bool)>,
    rec_rate: u32,
    pending_audio: Vec<f32>,
    pending_midi: Vec<MidiEvent>,
    record_status: String,

    timeline_key: Option<(u64, u64, Option<OpId>, Option<OpId>)>,
    clip_cache: HashMap<OpId, CachedClip>,
    graveyard: Vec<(Instant, Arc<Timeline>)>,
    live: Option<LiveFeed>,
    live_tmp: Vec<f32>,
    live_out: Vec<f32>,
    midi_clip_cache: HashMap<OpId, CachedMidiClip>,
    live_midi: Option<LiveMidiFeed>,
    /// The audio thread must be told to release held notes before anything else.
    midi_reset_pending: bool,

    /// Headless setup: the name of a channel to play in Receive mode (`FARWIRE_RECEIVE`).
    receive_hint: Option<String>,
    param_pending: HashMap<(OpId, String), f32>,
    param_sent: HashMap<(OpId, String), Instant>,
    last_snapshot: Instant,
}

impl Engine {
    pub fn new(
        shared: Arc<Shared>,
        config: Arc<RwLock<Config>>,
        mode: Box<dyn Fn() -> Mode + Send>,
        io: EngineIo,
        host_rate: u32,
        identity: Identity,
    ) -> Self {
        let secret = identity.secret();
        let now = Instant::now();
        Self {
            shared,
            config,
            mode,
            io,
            host_rate: host_rate.max(1),
            secret,
            peer: Peer::with_identity(identity),
            client: None,
            conn_key: (String::new(), String::new()),
            next_attempt: now,
            status: "not connected".into(),
            last_profile_try: now - Duration::from_secs(10),
            code_registered: false,
            next_code_try: now,
            listed: None,
            last_listing: now - Duration::from_secs(10),
            rec_take: None,
            rec_waiting: None,
            rec_params: None,
            rec_rate: host_rate.max(1),
            pending_audio: Vec::new(),
            pending_midi: Vec::new(),
            record_status: String::new(),
            timeline_key: None,
            clip_cache: HashMap::new(),
            graveyard: Vec::new(),
            live: None,
            live_tmp: Vec::new(),
            live_out: Vec::new(),
            midi_clip_cache: HashMap::new(),
            live_midi: None,
            midi_reset_pending: false,
            receive_hint: std::env::var("FARWIRE_RECEIVE").ok().filter(|s| !s.trim().is_empty()),
            param_pending: HashMap::new(),
            param_sent: HashMap::new(),
            last_snapshot: now - SNAPSHOT_INTERVAL,
        }
    }

    pub fn peer(&self) -> &Peer {
        &self.peer
    }

    pub fn is_connected(&self) -> bool {
        self.client.is_some()
    }

    /// Runs until `stop` is set, then finishes any take in progress.
    pub fn run(mut self, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::Relaxed) {
            self.tick();
            std::thread::sleep(Duration::from_millis(2));
        }
        self.shutdown();
    }

    pub fn tick(&mut self) {
        self.handle_connection();
        self.handle_commands();
        self.drain_audio_thread();
        self.flush_params();
        self.keep_profile();
        self.sync_network();
        self.room_upkeep();
        self.update_receive();
        self.update_snapshot(false);
        let now = Instant::now();
        // Old timelines are dropped here, never on the audio thread.
        self.graveyard.retain(|(at, _)| now.duration_since(*at) < Duration::from_secs(2));
    }

    /// Ends a take that was still recording and gives the network a moment to send it.
    pub fn shutdown(&mut self) {
        self.drain_audio_thread();
        if self.rec_take.is_some() {
            self.finish_take(None);
        }
        if let Some(c) = self.client.as_mut() {
            let _ = c.sync(&mut self.peer);
        }
    }

    // ---- connection -------------------------------------------------------

    fn handle_connection(&mut self) {
        let (relay, room) = {
            let c = self.config.read();
            (c.relay.trim().to_string(), c.room.trim().to_string())
        };
        if (relay.clone(), room.clone()) != self.conn_key {
            // A different room is a different session: start a fresh replica.
            if room != self.conn_key.1 {
                // Still recording: the take goes on in the new session.
                let resume = self.rec_take.is_some().then_some(self.rec_params).flatten();
                if self.rec_take.is_some() {
                    self.finish_take(None);
                }
                self.reset_replica();
                if let Some((pos, rate, midi)) = resume {
                    self.rec_waiting = Some((pos, rate, midi, 0));
                }
            }
            if relay != self.conn_key.0 {
                // The session moved to another relay: claim its code there too.
                self.code_registered = false;
            }
            self.client = None;
            self.conn_key = (relay.clone(), room.clone());
            self.next_attempt = Instant::now();
        }
        if self.client.is_some() {
            return;
        }
        if room.is_empty() {
            self.status = "start a session or join one".into();
            return;
        }
        if relay.is_empty() {
            self.status = "enter a relay address (host:7447 or tls://host)".into();
            return;
        }
        if Instant::now() < self.next_attempt {
            return;
        }
        match Client::connect_timeout(&relay, &room, Duration::from_secs(2)) {
            Ok(mut client) => {
                // Anything authored while offline (or before a dropped connection) goes out now;
                // the relay ignores what it already has.
                let mut ok = true;
                for frame in self.peer.authored().to_vec() {
                    if client.send(&frame).is_err() {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    self.status = format!("connected to {relay}");
                    self.client = Some(client);
                    // A listing lasts as long as the connection it was sent on.
                    self.listed = None;
                } else {
                    self.status = format!("connection to {relay} dropped; retrying");
                    self.next_attempt = Instant::now() + Duration::from_secs(2);
                }
            }
            Err(e) => {
                self.status = format!("can't reach {relay}: {e}; retrying");
                self.next_attempt = Instant::now() + Duration::from_secs(3);
            }
        }
    }

    /// A fresh replica for the room in the config: admits itself if the invite
    /// secret is known, otherwise knocks once connected.
    /// The replica is the session the config names (not one being left while joining another).
    fn replica_matches_room(&self) -> bool {
        let room = self.config.read().room.trim().to_string();
        !room.is_empty() && room == self.conn_key.1
    }

    fn reset_replica(&mut self) {
        let (room_hex, secret) = {
            let c = self.config.read();
            (c.room.trim().to_string(), c.secret.trim().to_string())
        };
        let identity = Identity::from_secret(&self.secret);
        self.peer = match room::parse_room_hex(&room_hex) {
            Some(id) => Peer::open_room(identity, id, room::unb32(&secret)),
            None => Peer::with_identity(identity),
        };
        self.code_registered = false;
        self.clip_cache.clear();
        self.timeline_key = None;
        self.live = None;
        self.shared.live_active.store(false, Ordering::Release);
        self.midi_clip_cache.clear();
        if self.live_midi.take().is_some() {
            self.midi_reset_pending = true;
        }
        self.shared.live_midi_active.store(false, Ordering::Release);
        let old = self.shared.timeline.swap(Arc::new(Timeline::default()));
        self.graveyard.push((Instant::now(), old));
    }

    fn sync_network(&mut self) {
        match self.client.as_mut() {
            Some(client) => {
                if let Err(e) = client.sync(&mut self.peer) {
                    self.client = None;
                    self.status = format!("disconnected ({e}); retrying");
                    self.next_attempt = Instant::now() + Duration::from_secs(1);
                }
            }
            // Offline: ops and blobs are kept in `authored` and resent on connect;
            // live audio has nowhere to go.
            None => self.peer.outbox.clear(),
        }
    }

    /// Joins or knocks as needed, and (host) keeps the short code claimed on the relay.
    fn room_upkeep(&mut self) {
        if self.client.is_none() {
            return;
        }
        let name = self.config.read().display_name.trim().to_string();
        self.peer.ensure_membership(if name.is_empty() { "someone" } else { &name });
        let (relay, room_hex, code) = {
            let c = self.config.read();
            (c.relay.trim().to_string(), c.room.clone(), c.code.clone())
        };
        if self.peer.is_host() && !code.is_empty() && !self.code_registered && Instant::now() >= self.next_code_try {
            let Some(room_id) = room::parse_room_hex(&room_hex) else { return };
            match Client::register(&relay, &code, room_id) {
                Ok(true) => self.code_registered = true,
                Ok(false) => {
                    // Someone else's session has this code: pick another.
                    self.config.write().code = room::new_code();
                }
                Err(_) => self.next_code_try = Instant::now() + Duration::from_secs(5),
            }
        }
        self.keep_listing();
    }

    /// Host of a public session: keeps it in the relay's public list, current with its
    /// title, tags and head count. A private session (or not the host) is taken down.
    fn keep_listing(&mut self) {
        let (public, title, tags, name, code, room_name) = {
            let c = self.config.read();
            (c.public, c.public_title.trim().to_string(), c.public_tags.clone(), c.display_name.trim().to_string(), c.code.clone(), c.room_name.clone())
        };
        let genesis = self.peer.session.genesis.clone();
        let want = match genesis {
            Some(genesis) if public && self.peer.is_host() && self.code_registered && !code.is_empty() => {
                let s = &self.peer.session;
                let people = s.room.as_ref().map_or(1, |r| r.members.keys().filter(|a| !s.is_removed(a)).count() as u32);
                let room_name = s.room.as_ref().map_or(room_name, |r| r.name.clone());
                let title = if title.is_empty() { room_name } else { title };
                let title = if title.trim().is_empty() { "farwire session".to_string() } else { title };
                let host = if name.is_empty() { s.name_of(&self.peer.actor()) } else { name };
                Some((genesis, (code, title, room::parse_tags(&tags), host, people)))
            }
            _ => None,
        };
        let Some(client) = self.client.as_mut() else { return };
        match want {
            Some((genesis, key)) => {
                // Not more than once a second while the title or tags are being typed.
                if self.listed.as_ref() == Some(&key) || self.last_listing.elapsed() < Duration::from_secs(1) {
                    return;
                }
                let (code, title, tags, host, people) = &key;
                let listing = room::sign_listing(&Identity::from_secret(&self.secret), &genesis, code, title, tags, host, *people);
                if client.send(&farwire::peer::Frame::Listing(listing)).is_ok() {
                    self.listed = Some(key);
                    self.last_listing = Instant::now();
                }
            }
            None if self.listed.is_some() => {
                if client.send(&farwire::peer::Frame::Unlist).is_ok() {
                    self.listed = None;
                }
            }
            None => {}
        }
    }

    fn create_room(&mut self, name: &str) {
        if self.rec_take.is_some() {
            self.finish_take(None);
        }
        let name = if name.trim().is_empty() { "farwire session".to_string() } else { name.trim().to_string() };
        let (peer, invite) = Peer::create_room(Identity::from_secret(&self.secret), &name);
        let room_hex = room::room_hex(&invite.room);
        {
            let mut c = self.config.write();
            c.room = room_hex.clone();
            c.room_name = name;
            c.secret = room::b32(&invite.secret);
            c.code = room::new_code();
            // Every session starts private.
            c.public = false;
            c.public_title.clear();
            c.clear_channels();
        }
        self.reset_replica();
        self.peer = peer;
        self.conn_key.1 = room_hex;
        self.client = None;
        self.next_attempt = Instant::now();
    }

    fn join(&mut self, input: &str) {
        match room::parse_join(input) {
            Ok(JoinTarget::Invite(invite)) => {
                let mut c = self.config.write();
                if !invite.relay.is_empty() {
                    c.relay = invite.relay.clone();
                }
                c.room = room::room_hex(&invite.room);
                c.room_name.clear();
                c.secret = room::b32(&invite.secret);
                c.code.clear();
                // Every session starts private.
                c.public = false;
                c.public_title.clear();
                c.clear_channels();
            }
            Ok(JoinTarget::Code { relay, code }) => {
                let relay = relay.unwrap_or_else(|| self.config.read().relay.trim().to_string());
                if relay.is_empty() {
                    self.status = "enter the relay address first, then the code".into();
                    return;
                }
                match Client::lookup(&relay, &code) {
                    Ok(Some(room_id)) => {
                        let mut c = self.config.write();
                        c.relay = relay;
                        c.room = room::room_hex(&room_id);
                        c.room_name.clear();
                        c.secret.clear();
                        c.code = code;
                        // Every session starts private.
                        c.public = false;
                        c.public_title.clear();
                        c.clear_channels();
                    }
                    Ok(None) => self.status = format!("no session with code {code} on {relay}"),
                    Err(e) => self.status = format!("can't reach {relay}: {e}"),
                }
            }
            Err(why) => self.status = why.to_string(),
        }
    }

    fn leave(&mut self) {
        if self.rec_take.is_some() {
            self.finish_take(None);
        }
        if let Some(c) = self.client.as_mut() {
            let _ = c.sync(&mut self.peer);
        }
        let mut c = self.config.write();
        c.room.clear();
        c.room_name.clear();
        c.secret.clear();
        c.code.clear();
        // Every session starts private.
        c.public = false;
        c.public_title.clear();
        c.clear_channels();
    }

    fn keep_profile(&mut self) {
        let name = self.config.read().display_name.trim().to_string();
        if name.is_empty() || self.client.is_none() {
            return;
        }
        if !matches!(self.peer.room_status(), RoomStatus::Member | RoomStatus::Unscoped) {
            return; // names are session changes, so they wait until we're in
        }
        let me = self.peer.actor();
        let current = self.peer.session.names.get(&me).map(|n| n.value.clone());
        // Retried slowly: right after joining, an older name from the history may still win.
        if current.as_deref() != Some(name.as_str()) && self.last_profile_try.elapsed() > Duration::from_secs(2) {
            if self.peer.set_profile(&name).is_ok() {
                self.last_profile_try = Instant::now();
            }
        }
    }

    // ---- editor commands --------------------------------------------------

    /// The channel the current mode records into or plays, if it exists and is the right kind.
    fn focus(&self) -> Option<OpId> {
        let mode = (self.mode)();
        self.config
            .read()
            .channel_for(mode)
            .filter(|id| self.peer.session.channels.get(id).map_or(false, |ch| ch.midi == mode.is_midi()))
    }

    /// The mode that records into this instance's own channel of the current kind.
    fn own_mode(&self) -> Mode {
        if (self.mode)().is_midi() {
            Mode::SendMidi
        } else {
            Mode::Send
        }
    }

    fn handle_commands(&mut self) {
        let cmds = std::mem::take(&mut *self.shared.commands.lock());
        for cmd in cmds {
            let focus = self.focus();
            match cmd {
                Cmd::Reconnect => {
                    self.client = None;
                    self.next_attempt = Instant::now();
                }
                Cmd::CreateRoom(name) => self.create_room(&name),
                Cmd::Join(input) => self.join(&input),
                Cmd::Leave => self.leave(),
                Cmd::Admit(actor) => {
                    if let Err(why) = self.peer.admit(actor) {
                        self.status = format!("couldn't admit: {why}");
                    }
                }
                Cmd::Deny(actor) => self.peer.deny(actor),
                Cmd::RemoveMember(actor) => {
                    if let Err(why) = self.peer.remove_member(actor) {
                        self.status = format!("couldn't remove: {why}");
                    }
                }
                Cmd::RenameOwn(name) => {
                    self.config.write().channel_name = name.clone();
                    let own = self.config.read().channel_for(self.own_mode());
                    if let Some(own) = own {
                        if self.peer.session.channels.contains_key(&own) {
                            let _ = self.peer.rename_channel(own, &name);
                        }
                    }
                }
                Cmd::NewOwnChannel => {
                    if self.rec_take.is_none() {
                        let mode = self.own_mode();
                        self.config.write().set_channel_for(mode, None);
                        self.ensure_own_channel(mode == Mode::SendMidi);
                    }
                }
                Cmd::AddFx(kind) => {
                    if let Some(ch) = focus {
                        let position = self.peer.session.fx_chain(&ch).len() as f64 + 1.0;
                        if let Ok(fx) = self.peer.add_fx(ch, kind, position) {
                            let (param, value) = default_param(kind);
                            let _ = self.peer.set_fx_param(ch, fx, param, value);
                        }
                    }
                }
                Cmd::SetFxParam { fx, param, value } => {
                    self.param_pending.insert((fx, param), value);
                }
                Cmd::RemoveFx(fx) => {
                    if let Some(ch) = focus {
                        let _ = self.peer.remove_fx(ch, fx);
                    }
                }
                Cmd::SetPrintGain(db) => {
                    if let Some(ch) = focus {
                        let _ = self.peer.set_print_gain(ch, db);
                    }
                }
            }
        }
    }

    /// Slider drags become at most one op per parameter every 50 ms; the last value always goes out.
    fn flush_params(&mut self) {
        if self.param_pending.is_empty() {
            return;
        }
        let Some(ch) = self.focus() else {
            self.param_pending.clear();
            return;
        };
        let now = Instant::now();
        let ready: Vec<(OpId, String)> = self
            .param_pending
            .keys()
            .filter(|k| self.param_sent.get(*k).map_or(true, |t| now.duration_since(*t) >= PARAM_SEND_INTERVAL))
            .cloned()
            .collect();
        for key in ready {
            if let Some(value) = self.param_pending.remove(&key) {
                let _ = self.peer.set_fx_param(ch, key.0, &key.1, value);
                self.param_sent.insert(key, now);
            }
        }
    }

    // ---- recording (Send mode) -------------------------------------------

    fn ensure_own_channel(&mut self, midi: bool) -> Option<OpId> {
        let mode = if midi { Mode::SendMidi } else { Mode::Send };
        let (own, room, name, me) = {
            let c = self.config.read();
            (c.channel_for(mode), c.room.trim().to_string(), c.channel_name.trim().to_string(), c.display_name.trim().to_string())
        };
        if let Some(own) = own {
            if self.peer.session.channels.contains_key(&own) {
                return Some(own);
            }
            self.record_status = "waiting for the session to load from the relay".into();
            return None;
        }
        if room.is_empty() {
            self.record_status = "join a room before recording".into();
            return None;
        }
        if !self.replica_matches_room() {
            // Joining: the replica is still the old session's, so a channel made now would be lost.
            self.record_status = "waiting to be in the session before recording".into();
            return None;
        }
        let what = if midi { "MIDI" } else { "channel" };
        let name = match (name.is_empty(), me.is_empty()) {
            (false, _) => name,
            (true, false) => format!("{me}'s {what}"),
            (true, true) => format!("{}'s {what}", short_id(&self.peer.actor())),
        };
        match self.peer.try_create_channel(&name, midi) {
            Ok(id) => {
                self.config.write().set_channel_for(mode, Some(id));
                Some(id)
            }
            Err(_) => {
                self.record_status = "waiting to be in the session before recording".into();
                None
            }
        }
    }

    fn drain_audio_thread(&mut self) {
        let piece = (self.rec_rate * SEND_PIECE_MS / 1000).max(1) as usize;
        while let Ok(msg) = self.io.from_rt.pop() {
            match msg {
                ToNet::Start { pos, rate, midi } => {
                    if self.rec_take.is_some() {
                        self.finish_take(None);
                    }
                    self.pending_audio.clear();
                    self.pending_midi.clear();
                    self.rec_rate = rate.max(1);
                    self.rec_waiting = Some((pos, rate, midi, 0));
                    self.try_start_take();
                }
                ToNet::Audio { len, data } => {
                    if let Some(w) = self.rec_waiting.as_mut() {
                        w.3 += len as u64; // not recorded: the take starts this much later
                    }
                    if self.rec_take.is_some() {
                        self.pending_audio.extend_from_slice(&data[..len as usize]);
                        if self.pending_audio.len() >= piece {
                            let _ = self.peer.push_audio(&self.pending_audio);
                            self.pending_audio.clear();
                        }
                    }
                }
                ToNet::Midi { at, data } => {
                    if self.rec_take.is_some() {
                        self.pending_midi.push(MidiEvent { at, data });
                    }
                }
                ToNet::Stop { len } => {
                    self.rec_waiting = None;
                    if self.rec_take.is_some() {
                        self.finish_take(Some(len));
                    }
                }
            }
        }
        if self.rec_waiting.is_some() && self.rec_take.is_none() {
            self.try_start_take();
        }
        // MIDI goes out every tick: a few milliseconds matter when someone is playing.
        if !self.pending_midi.is_empty() {
            let _ = self.peer.push_midi(&self.pending_midi);
            self.pending_midi.clear();
        }
    }

    /// Starts the take the audio thread is recording, once there is a channel to put it in.
    /// Audio that went by while waiting is not in the take, so the take starts later; MIDI
    /// positions count from when the audio thread started, so a MIDI take keeps that start.
    fn try_start_take(&mut self) {
        let Some((pos, rate, midi, skipped)) = self.rec_waiting else { return };
        // Not in a session yet (say, armed while joining): wait for it.
        if !self.replica_matches_room() {
            return;
        }
        let Some(ch) = self.ensure_own_channel(midi) else { return };
        let start = if midi { pos } else { pos + skipped };
        match self.peer.start_take(ch, start, rate) {
            Ok(take) => {
                self.rec_take = Some(take);
                self.rec_params = Some((start, rate, midi));
                self.rec_waiting = None;
                self.record_status = if midi { "playing live, recording".into() } else { "recording".into() };
            }
            Err(why) => {
                // Not something waiting fixes (say, another take still open): give up on this one.
                self.rec_waiting = None;
                self.record_status = format!("can't record: {why}");
            }
        }
    }

    /// `len`: how many samples the take ran, when the audio thread said so.
    fn finish_take(&mut self, len: Option<u64>) {
        if !self.pending_audio.is_empty() {
            let _ = self.peer.push_audio(&self.pending_audio);
            self.pending_audio.clear();
        }
        if !self.pending_midi.is_empty() {
            let _ = self.peer.push_midi(&self.pending_midi);
            self.pending_midi.clear();
        }
        let ended = if self.peer.recording_midi() { self.peer.end_midi_take(len.unwrap_or(0)) } else { self.peer.end_take() };
        self.record_status = match ended {
            Ok(_) => "take saved and sent".into(),
            Err(why) => format!("couldn't end take: {why}"),
        };
        self.rec_take = None;
    }

    // ---- playback (Receive mode) ------------------------------------------

    fn update_receive(&mut self) {
        let mode = (self.mode)();
        if let Some(hint) = &self.receive_hint {
            if matches!(mode, Mode::Receive | Mode::ReceiveMidi) && self.config.read().channel_for(mode).is_none() {
                let found = self
                    .peer
                    .session
                    .channels
                    .iter()
                    .find(|(_, ch)| ch.name.value == *hint && ch.midi == mode.is_midi())
                    .map(|(id, _)| *id);
                if let Some(id) = found {
                    self.config.write().set_channel_for(mode, Some(id));
                }
            }
        }
        let audio = if mode == Mode::Receive { self.focus() } else { None };
        let midi = if mode == Mode::ReceiveMidi { self.focus() } else { None };
        self.update_timeline(audio, midi);
        self.update_live(audio);
        self.update_live_midi(midi);
    }

    fn update_timeline(&mut self, focus: Option<OpId>, midi_focus: Option<OpId>) {
        let key = Some((self.peer.session.version, self.peer.blob_version, focus, midi_focus));
        if key == self.timeline_key {
            return;
        }
        self.timeline_key = key;
        let mut clips = Vec::new();
        if let Some(ch_id) = focus {
            let ch = &self.peer.session.channels[&ch_id];
            let chain = self.peer.session.fx_chain(&ch_id);
            let gain_db = ch.print_gain_db.value;
            for (take_id, take) in &ch.takes {
                if take.end.is_none() {
                    continue; // still live: played from the live stream
                }
                let Some(buf) = self.peer.takes.get(take_id) else { continue };
                let fresh = match self.clip_cache.get(take_id) {
                    Some(c) => !(c.lossless == buf.lossless && c.len == buf.samples.len() && c.chain == chain && c.gain_db == gain_db),
                    None => true,
                };
                if fresh {
                    let Some(rendered) = self.peer.render_print(take_id) else { continue };
                    let at_host = audio::resample(&rendered, take.sample_rate, self.host_rate);
                    let start = (take.start_sample as f64 * self.host_rate as f64 / take.sample_rate as f64).round() as i64;
                    self.clip_cache.insert(
                        *take_id,
                        CachedClip {
                            lossless: buf.lossless,
                            len: buf.samples.len(),
                            chain: chain.clone(),
                            gain_db,
                            clip_samples: at_host.into(),
                            start,
                        },
                    );
                }
                let c = &self.clip_cache[take_id];
                clips.push(Clip { take: *take_id, start: c.start, samples: c.clip_samples.clone() });
            }
        }
        let keep: std::collections::HashSet<OpId> = clips.iter().map(|c| c.take).collect();
        self.clip_cache.retain(|id, _| keep.contains(id));
        clips.sort_by_key(|c| c.take); // later takes win where they overlap
        let midi = self.midi_clips(midi_focus);
        let old = self.shared.timeline.swap(Arc::new(Timeline { clips, midi }));
        self.graveyard.push((Instant::now(), old));
    }

    /// The finished takes on a MIDI channel, at the host's sample rate. A take that
    /// ended with notes still down gets note offs at its end, so nothing hangs.
    fn midi_clips(&mut self, focus: Option<OpId>) -> Vec<MidiClip> {
        let mut clips = Vec::new();
        if let Some(ch_id) = focus {
            let host = self.host_rate as f64;
            for (take_id, take) in &self.peer.session.channels[&ch_id].takes {
                let Some((len, _)) = take.end else { continue }; // still live: played from the live stream
                let Some(buf) = self.peer.midi_takes.get(take_id) else { continue };
                let fresh = self.midi_clip_cache.get(take_id).map_or(true, |c| c.lossless != buf.lossless || c.len != buf.events.len());
                if fresh {
                    let ratio = host / take.sample_rate as f64;
                    let mut events: Vec<MidiEvent> =
                        buf.events.iter().map(|e| MidiEvent { at: (e.at as f64 * ratio).round() as u64, data: e.data }).collect();
                    let mut held = HeldNotes::new();
                    events.iter().for_each(|e| held.track(&e.data));
                    let end = ((len as f64 * ratio).round() as u64).max(events.last().map_or(0, |e| e.at));
                    held.release(|data| {
                        events.push(MidiEvent { at: end, data });
                        true
                    });
                    let start = (take.start_sample as f64 * ratio).round() as i64;
                    self.midi_clip_cache.insert(*take_id, CachedMidiClip { lossless: buf.lossless, len: buf.events.len(), clip: events.into(), start });
                }
                let c = &self.midi_clip_cache[take_id];
                clips.push(MidiClip { take: *take_id, start: c.start, events: c.clip.clone() });
            }
        }
        let keep: std::collections::HashSet<OpId> = clips.iter().map(|c| c.take).collect();
        self.midi_clip_cache.retain(|id, _| keep.contains(id));
        clips
    }

    /// Hands the selected MIDI channel's live take to the audio thread as it arrives.
    fn update_live_midi(&mut self, focus: Option<OpId>) {
        if self.midi_reset_pending {
            if self.io.live_midi.push(LiveMidi::Reset).is_err() {
                return; // try again next tick; nothing may overtake the reset
            }
            self.midi_reset_pending = false;
        }
        let live_take = focus.and_then(|ch_id| {
            self.peer.session.channels[&ch_id]
                .takes
                .iter()
                // Unlike audio, a MIDI take is live before anything arrives: no one has played yet.
                .filter(|(_, t)| t.end.is_none())
                .map(|(id, t)| (*id, t.sample_rate))
                .last()
        });
        let Some((take, rate)) = live_take else {
            if self.live_midi.take().is_some() {
                self.midi_reset_pending = self.io.live_midi.push(LiveMidi::Reset).is_err();
            }
            self.shared.live_midi_active.store(false, Ordering::Release);
            return;
        };
        if self.live_midi.as_ref().map_or(true, |f| f.take != take) {
            if self.live_midi.is_some() && self.io.live_midi.push(LiveMidi::Reset).is_err() {
                self.midi_reset_pending = true;
                return;
            }
            // Join near the live edge: only the last second of playing is passed on, so
            // the first notes of a take that has only just started aren't lost.
            let events = self.peer.midi_takes.get(&take).map_or(&[][..], |t| &t.events[..]);
            let recent = events.last().map_or(0, |e| e.at).saturating_sub(rate.max(1) as u64);
            let from = events.partition_point(|e| e.at < recent);
            self.live_midi = Some(LiveMidiFeed { take, forwarded: from, rate: rate.max(1) });
        }
        let feed = self.live_midi.as_mut().expect("just set");
        let events = self.peer.midi_takes.get(&take).map_or(&[][..], |t| &t.events[..]);
        let ratio = self.host_rate as f64 / feed.rate as f64;
        while feed.forwarded < events.len() {
            let e = events[feed.forwarded];
            let at = (e.at as f64 * ratio).round() as u64;
            if self.io.live_midi.push(LiveMidi::Event { at, data: e.data }).is_err() {
                self.shared.midi_dropped.fetch_add(1, Ordering::Relaxed);
                break; // the audio thread is behind; the rest goes next tick
            }
            feed.forwarded += 1;
        }
        self.shared.live_midi_active.store(true, Ordering::Release);
    }

    fn update_live(&mut self, focus: Option<OpId>) {
        let live_take = focus.and_then(|ch_id| {
            let ch = &self.peer.session.channels[&ch_id];
            ch.takes
                .iter()
                .filter(|(id, t)| t.end.is_none() && self.peer.takes.contains_key(id))
                .map(|(id, t)| (*id, t.sample_rate))
                .last()
        });
        let Some((take, rate)) = live_take else {
            self.live = None;
            self.shared.live_active.store(false, Ordering::Release);
            return;
        };
        let ch_id = focus.expect("live take implies a focus channel");
        let chain = self.peer.session.fx_chain(&ch_id);
        let gain_db = self.peer.session.channels[&ch_id].print_gain_db.value;
        let have = self.peer.takes[&take].samples.len();

        let restart = self.live.as_ref().map_or(true, |l| l.take != take);
        if restart {
            // Join at the live edge rather than replaying what was already recorded.
            self.live = Some(LiveFeed {
                take,
                forwarded: have,
                rate,
                chain: chain.clone(),
                gain_db,
                fx: FxState::new(&chain, rate),
                resampler: Resampler::new(rate, self.host_rate),
            });
        }
        let feed = self.live.as_mut().expect("just set");
        if feed.chain != chain || feed.gain_db != gain_db {
            feed.fx = FxState::new(&chain, feed.rate);
            feed.chain = chain;
            feed.gain_db = gain_db;
        }
        if have > feed.forwarded {
            let gain = audio::db_to_lin(feed.gain_db);
            self.live_tmp.clear();
            self.live_tmp.extend_from_slice(&self.peer.takes[&take].samples[feed.forwarded..have]);
            feed.fx.process(&mut self.live_tmp);
            self.live_tmp.iter_mut().for_each(|s| *s *= gain);
            self.live_out.clear();
            feed.resampler.process(&self.live_tmp, &mut self.live_out);
            feed.forwarded = have;
            let room = self.io.live.slots().min(self.live_out.len());
            if let Ok(chunk) = self.io.live.write_chunk_uninit(room) {
                chunk.fill_from_iter(self.live_out.iter().copied());
            }
        }
        self.shared.live_active.store(true, Ordering::Release);
    }

    // ---- editor snapshot --------------------------------------------------

    pub fn update_snapshot(&mut self, force: bool) {
        if !force && self.last_snapshot.elapsed() < SNAPSHOT_INTERVAL {
            return;
        }
        self.last_snapshot = Instant::now();
        let s = &self.peer.session;
        let me = self.peer.actor();
        let view = |id: &OpId| {
            let ch = &s.channels[id];
            ChannelView {
                id: *id,
                name: ch.name.value.clone(),
                owner: s.name_of(&ch.owner),
                mine: ch.owner == me,
                takes: ch.takes.len(),
                live: ch.takes.values().any(|t| t.end.is_none()),
                midi: ch.midi,
            }
        };
        let focus = self.focus();
        let room_view = self.peer.room.as_ref().map(|ctx| {
            let c = self.config.read();
            let status = match self.peer.room_status() {
                _ if self.client.is_none() => "not connected".to_string(),
                RoomStatus::Loading => "loading the session".into(),
                RoomStatus::WaitingForHost => "waiting for the host to let you in".into(),
                RoomStatus::NotJoined => "joining".into(),
                RoomStatus::Member if self.peer.is_host() => "you're the host".into(),
                RoomStatus::Member => "you're in".into(),
                RoomStatus::Removed => "the host removed you from this session".into(),
                RoomStatus::Unscoped => String::new(),
            };
            let mut members = Vec::new();
            let mut removed = Vec::new();
            if let Some(r) = &s.room {
                for (actor, via) in &r.members {
                    if r.removed.contains_key(actor) {
                        removed.push(s.name_of(actor));
                        continue;
                    }
                    members.push(MemberView {
                        actor: *actor,
                        name: s.name_of(actor),
                        via: match via {
                            Via::Host => "host",
                            Via::Invite => "invite link",
                            Via::Admitted => "let in by host",
                        },
                        is_me: *actor == me,
                    });
                }
            }
            RoomView {
                name: s.room.as_ref().map(|r| r.name.clone()).unwrap_or_else(|| c.room_name.clone()),
                short_id: room::room_hex(&ctx.id)[..8].to_string(),
                status,
                is_member: self.peer.room_status() == RoomStatus::Member,
                is_host: self.peer.is_host(),
                invite_link: ctx.secret.map(|secret| Invite { relay: c.relay.trim().to_string(), room: ctx.id, secret }.to_link()),
                code: (!c.code.is_empty() && (self.code_registered || !self.peer.is_host())).then(|| c.code.clone()),
                members,
                removed,
                knocks: self.peer.knocks.iter().map(|(a, n)| (*a, n.clone())).collect(),
                public: c.public,
                listing: match (c.public, &self.listed) {
                    (false, _) => String::new(),
                    (true, Some(_)) => "listed: anyone can find this session and ask to join".into(),
                    (true, None) if self.client.is_none() => "listed again once connected".into(),
                    (true, None) => "listing once the session's code is claimed on the relay".into(),
                },
            }
        });
        let mut snap = Snapshot {
            connected: self.client.is_some(),
            status: self.status.clone(),
            me: s.name_of(&me),
            room: room_view,
            channels: s.channels.keys().map(view).collect(),
            focus: focus.as_ref().map(view),
            record_status: self.record_status.clone(),
            ..Snapshot::default()
        };
        if let Some(ch_id) = focus {
            let ch = &s.channels[&ch_id];
            snap.print_gain_db = ch.print_gain_db.value;
            snap.fx = s
                .fx_chain(&ch_id)
                .into_iter()
                .map(|fx| {
                    let (dp, dv) = default_param(fx.kind);
                    let mut params: Vec<(String, f32)> = fx.params.iter().map(|(k, v)| (k.clone(), *v)).collect();
                    if params.is_empty() {
                        params.push((dp.to_string(), dv));
                    }
                    FxView { id: fx.id, kind: fx.kind, author: s.name_of(&fx.author), can_remove: fx.author == me || ch.owner == me, params }
                })
                .collect();
            snap.takes = ch
                .takes
                .iter()
                .map(|(id, t)| {
                    let (have, lossless) = match (self.peer.takes.get(id), self.peer.midi_takes.get(id)) {
                        (Some(b), _) => (Some(b.samples.len()), b.lossless),
                        (None, Some(m)) => (m.events.last().map(|e| e.at as usize + 1), m.lossless),
                        (None, None) => (None, false),
                    };
                    let len = t.end.map(|(l, _)| l as usize).or(have).unwrap_or(0);
                    TakeView {
                        author: s.name_of(&t.author),
                        start_secs: t.start_sample as f64 / t.sample_rate as f64,
                        len_secs: len as f64 / t.sample_rate as f64,
                        lossless,
                        live: t.end.is_none(),
                    }
                })
                .collect();
            if let Some((newest_id, newest)) = ch.takes.iter().last() {
                if let Some(m) = self.peer.midi_takes.get(newest_id) {
                    snap.notes = piano_roll(&m.events, newest.end.map(|(l, _)| l));
                }
            }
            if let Some(newest) = ch.takes.keys().last().and_then(|id| self.peer.takes.get(id)) {
                let bucket = (newest.samples.len() / PEAK_POINTS).max(1);
                snap.peaks = audio::peaks(&newest.samples, bucket);
            }
        }
        *self.shared.snapshot.lock() = snap;
    }
}

/// Notes of a take as (start, end, note), as fractions of `len` (or of the last event).
fn piano_roll(events: &[MidiEvent], len: Option<u64>) -> Vec<(f32, f32, u8)> {
    const MAX_NOTES: usize = 400;
    let span = len.unwrap_or(0).max(events.last().map_or(0, |e| e.at)).max(1) as f32;
    let mut on: HashMap<(u8, u8), u64> = HashMap::new();
    let mut notes = Vec::new();
    for e in events {
        let key = (e.data[0] & 0x0F, e.data[1]);
        match e.data[0] & 0xF0 {
            0x90 if e.data[2] > 0 => {
                on.insert(key, e.at);
            }
            0x80 | 0x90 => {
                if let Some(start) = on.remove(&key) {
                    notes.push((start as f32 / span, e.at as f32 / span, e.data[1]));
                }
            }
            _ => {}
        }
    }
    // Still held (a live take): drawn to the end so far.
    notes.extend(on.into_iter().map(|((_, note), start)| (start as f32 / span, 1.0, note)));
    let skip = notes.len().saturating_sub(MAX_NOTES);
    notes.drain(..skip);
    notes
}

pub fn default_param(kind: FxKind) -> (&'static str, f32) {
    match kind {
        FxKind::Gain => ("db", 0.0),
        FxKind::LowPass => ("cutoff_hz", 2000.0),
        FxKind::HighPass => ("cutoff_hz", 120.0),
    }
}

/// Swap in for tests and tools that want to inspect the timeline directly.
pub fn timeline_of(shared: &Shared) -> arc_swap::Guard<Arc<Timeline>> {
    let t: &ArcSwap<Timeline> = &shared.timeline;
    t.load()
}
