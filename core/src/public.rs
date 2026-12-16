//! Public sessions and profiles: what a relay lists for anyone to browse.
//!
//! A host can list a session publicly (`Body::SetPublic`). Their DAW then publishes a
//! [`PublicSession`] to the session's relay: a [`Listing`] (the name, who is in it, its
//! channels) signed by the host, together with the room's genesis op, which proves the
//! signer created the room. The listing carries the room key. That key reads the room
//! and its takes, but proves nothing, so whoever opens a listing can listen and can't
//! join or change anything (see `Peer::view_room`).
//!
//! Anyone can also publish a [`Profile`] (a name and a few lines about themselves),
//! signed with their identity key, so nobody can publish one in someone else's name.
//!
//! The relay keeps both in a [`PublicDirectory`], answers `Browse` frames from DAWs, and
//! serves the same as web pages (`/browse`, `/sessions/…`, `/people/…`) and JSON
//! (`/api/…`), through [`web`].

use crate::crdt::{short_id, Actor, Body, SignedOp};
use crate::peer::Peer;
use crate::room::{self, RoomId, RoomKey};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_NAME: usize = 80;
pub const MAX_BIO: usize = 400;
pub const MAX_MEMBERS: usize = 64;
pub const MAX_CHANNELS: usize = 128;
/// Public sessions one host may have listed at once.
pub const MAX_SESSIONS_PER_HOST: usize = 200;
/// Public sessions one relay lists at most.
pub const MAX_SESSIONS: usize = 20_000;
/// Profiles one relay keeps at most.
pub const MAX_PROFILES: usize = 50_000;
/// Most sessions and people one browse returns.
pub const BROWSE_SESSIONS: usize = 100;
pub const BROWSE_PEOPLE: usize = 60;
/// A record dated further ahead than this is refused, so a fast clock can't lock it.
const MAX_FUTURE_MS: u64 = 24 * 3600 * 1000;
/// How often the relay rereads its block list.
const BLOCK_REREAD: Duration = Duration::from_secs(60);

const LISTING_CONTEXT: &[u8] = b"farwire-public-listing-v1";
const PROFILE_CONTEXT: &[u8] = b"farwire-public-profile-v1";

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

// ---- what is published ------------------------------------------------------------

/// One channel of a public session, summed up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChannelSummary {
    pub name: String,
    pub owner: Actor,
    pub midi: bool,
    /// Finished takes.
    pub takes: u32,
    /// Their total length.
    pub seconds: f32,
}

/// What a public session shows to people browsing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Listing {
    pub room: RoomId,
    /// Reads the room: lets anyone who opens the listing listen. Not an invite.
    pub key: RoomKey,
    pub name: String,
    /// Who is in it, host first, with the names they use in the session.
    pub members: Vec<(Actor, String)>,
    pub channels: Vec<ChannelSummary>,
    /// When the host's DAW made this listing (milliseconds since 1970). A newer one replaces it.
    pub updated_ms: u64,
    /// False takes the session off the list.
    pub public: bool,
}

impl Listing {
    /// The listing for the session `peer` is in, if it is in a room with its history and key.
    /// `public` false makes the listing that takes it off the list.
    pub fn of(peer: &Peer, public: bool) -> Option<(SignedOp, Listing)> {
        let room = peer.session.room.as_ref()?;
        let genesis = peer.session.genesis.clone()?;
        let key = peer.room.as_ref()?.key?;
        let mut members: Vec<(Actor, String)> = room
            .members
            .keys()
            .filter(|a| peer.session.is_member(a))
            .map(|a| (*a, clip(&peer.session.name_of(a), MAX_NAME)))
            .collect();
        members.sort_by_key(|(a, _)| *a != room.host);
        members.truncate(MAX_MEMBERS);
        let channels = peer
            .session
            .channels
            .values()
            .take(MAX_CHANNELS)
            .map(|ch| {
                let done: Vec<_> = ch.takes.values().filter_map(|t| t.end.map(|(len, _)| len as f64 / t.sample_rate.max(1) as f64)).collect();
                ChannelSummary {
                    name: clip(&ch.name.value, MAX_NAME),
                    owner: ch.owner,
                    midi: ch.midi,
                    takes: done.len() as u32,
                    seconds: done.iter().sum::<f64>() as f32,
                }
            })
            .collect();
        Some((
            genesis,
            Listing { room: room.id, key, name: clip(&room.name, MAX_NAME), members, channels, updated_ms: now_ms(), public },
        ))
    }

    pub fn host(&self) -> Option<Actor> {
        self.members.first().map(|(a, _)| *a)
    }

    pub fn name_of(&self, actor: &Actor) -> String {
        self.members.iter().find(|(a, _)| a == actor).map(|(_, n)| n.clone()).unwrap_or_else(|| short_id(actor))
    }

    /// The link that opens this session in farwire to listen, on `relay`.
    pub fn view_link(&self, relay: &str) -> String {
        room::view_link(relay, &self.room, &self.key)
    }

    fn check(&self) -> Result<(), &'static str> {
        if self.name.chars().count() > MAX_NAME || self.members.iter().any(|(_, n)| n.chars().count() > MAX_NAME) {
            return Err("a name in the listing is too long");
        }
        if self.members.is_empty() || self.members.len() > MAX_MEMBERS || self.channels.len() > MAX_CHANNELS {
            return Err("the listing has too many members or channels");
        }
        if self.channels.iter().any(|c| c.name.chars().count() > MAX_NAME) {
            return Err("a channel name is too long");
        }
        Ok(())
    }
}

/// A listing as the host publishes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicSession {
    /// The room's first op, signed by its host: its hash is the room id.
    pub genesis: SignedOp,
    /// A [`Listing`], serialized.
    pub listing: Vec<u8>,
    /// The host's signature over the listing.
    pub sig: Vec<u8>,
}

impl PublicSession {
    pub fn sign(host: &crate::crdt::Identity, genesis: SignedOp, listing: &Listing) -> Self {
        let bytes = bincode::serialize(listing).expect("listing serializes");
        let sig = host.sign_bytes(&[LISTING_CONTEXT, &bytes].concat()).to_vec();
        Self { genesis, listing: bytes, sig }
    }

    /// The listing, if the genesis is this room's and the room's host signed it.
    pub fn verify(&self) -> Result<Listing, &'static str> {
        if self.listing.len() > 256 * 1024 {
            return Err("the listing is too big");
        }
        let listing: Listing = bincode::deserialize(&self.listing).map_err(|_| "malformed listing")?;
        let op = self.genesis.verify()?;
        if !matches!(op.body, Body::CreateRoom { .. }) {
            return Err("that op isn't a room's genesis");
        }
        if room::room_id_of(&self.genesis) != listing.room {
            return Err("the genesis is another room's");
        }
        let host = op.id.actor;
        if listing.host() != Some(host) {
            return Err("the listing must name the room's host first");
        }
        verify(&host, &[LISTING_CONTEXT, &self.listing].concat(), &self.sig).map_err(|_| "only the room's host can list it")?;
        listing.check()?;
        Ok(listing)
    }
}

/// A person, as they describe themselves to people browsing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub actor: Actor,
    pub name: String,
    pub bio: String,
    /// Shown in the list of people. False takes the profile down.
    pub listed: bool,
    /// When it was made (milliseconds since 1970). A newer one replaces it.
    pub updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SignedProfile {
    pub profile: Vec<u8>,
    pub sig: Vec<u8>,
}

impl SignedProfile {
    pub fn sign(id: &crate::crdt::Identity, profile: &Profile) -> Self {
        let bytes = bincode::serialize(profile).expect("profile serializes");
        let sig = id.sign_bytes(&[PROFILE_CONTEXT, &bytes].concat()).to_vec();
        Self { profile: bytes, sig }
    }

    pub fn verify(&self) -> Result<Profile, &'static str> {
        if self.profile.len() > 16 * 1024 {
            return Err("the profile is too big");
        }
        let p: Profile = bincode::deserialize(&self.profile).map_err(|_| "malformed profile")?;
        verify(&p.actor, &[PROFILE_CONTEXT, &self.profile].concat(), &self.sig).map_err(|_| "a profile must be signed by its owner")?;
        if p.name.trim().is_empty() {
            return Err("a profile needs a name");
        }
        if p.name.chars().count() > MAX_NAME || p.bio.chars().count() > MAX_BIO {
            return Err("the name or the bio is too long");
        }
        Ok(p)
    }
}

fn verify(actor: &Actor, msg: &[u8], sig: &[u8]) -> Result<(), ()> {
    let key = VerifyingKey::from_bytes(actor).map_err(|_| ())?;
    let sig = Signature::from_slice(sig).map_err(|_| ())?;
    key.verify(msg, &sig).map_err(|_| ())
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

// ---- what browsing returns ----------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub listing: Listing,
    /// When the relay first listed it, and last got an update (seconds since 1970, relay clock).
    pub listed_since: u64,
    pub last_update: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersonEntry {
    pub profile: Profile,
    /// Public sessions they are in, and how many different people they made them with.
    pub sessions: u32,
    pub collaborators: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BrowseResult {
    /// Newest first.
    pub sessions: Vec<SessionEntry>,
    /// Most public sessions first.
    pub people: Vec<PersonEntry>,
}

// ---- the relay's directory -------------------------------------------------------------

struct StoredSession {
    listing: Listing,
    record: PublicSession,
    listed_since: u64,
    last_update: u64,
}

#[derive(Serialize, Deserialize)]
enum Record {
    Session(PublicSession, u64, u64),
    Profile(SignedProfile),
}

/// What one relay lists. With a data directory it survives restarts (`public.log`), and
/// `blocked.txt` there (room ids or people's ids in hex, one per line) hides sessions and
/// people; so does `FARWIRE_RELAY_BLOCK` (the same, separated by commas).
pub struct PublicDirectory {
    /// Includes withdrawn listings (`public` false), so an older copy can't bring one back.
    sessions: HashMap<RoomId, StoredSession>,
    profiles: HashMap<Actor, (Profile, SignedProfile)>,
    file: Option<File>,
    path: Option<PathBuf>,
    /// Everything hidden: `manual` plus what `blocked.txt` and `FARWIRE_RELAY_BLOCK` say.
    blocked: HashSet<[u8; 32]>,
    manual: HashSet<[u8; 32]>,
    blocked_read: Option<Instant>,
}

impl PublicDirectory {
    pub fn open(data_dir: Option<&Path>) -> Self {
        let mut dir = Self {
            sessions: HashMap::new(),
            profiles: HashMap::new(),
            file: None,
            path: data_dir.map(|d| d.join("public.log")),
            blocked: HashSet::new(),
            manual: HashSet::new(),
            blocked_read: None,
        };
        let Some(path) = dir.path.clone() else { return dir };
        if let Ok(f) = File::open(&path) {
            let mut r = BufReader::new(f);
            while let Some(rec) = read_record(&mut r) {
                match rec {
                    Record::Session(s, since, last) => {
                        let _ = dir.add_session(s, u64::MAX, since, last);
                    }
                    Record::Profile(p) => {
                        let _ = dir.add_profile(p, u64::MAX);
                    }
                }
            }
        }
        // Rewrite it with only what is current, so it doesn't grow with every update.
        let tmp = path.with_extension("log.tmp");
        if let Ok(mut f) = File::create(&tmp) {
            let mut ok = true;
            for s in dir.sessions.values() {
                ok &= write_record(&mut f, &Record::Session(s.record.clone(), s.listed_since, s.last_update));
            }
            for (_, p) in dir.profiles.values() {
                ok &= write_record(&mut f, &Record::Profile(p.clone()));
            }
            if ok && f.sync_all().is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
        dir.file = OpenOptions::new().create(true).append(true).open(&path).ok();
        dir
    }

    /// Lists, updates or withdraws a public session. `now_ms` is the relay's clock.
    pub fn publish_session(&mut self, s: PublicSession, now_ms: u64) -> Result<(), String> {
        let now = now_ms / 1000;
        let since = self.sessions.get(&room_of(&s)).map_or(now, |e| e.listed_since);
        self.add_session(s.clone(), now_ms, since, now)?;
        self.persist(&Record::Session(s, since, now));
        Ok(())
    }

    pub fn publish_profile(&mut self, p: SignedProfile, now_ms: u64) -> Result<(), String> {
        self.add_profile(p.clone(), now_ms)?;
        self.persist(&Record::Profile(p));
        Ok(())
    }

    fn add_session(&mut self, s: PublicSession, now_ms: u64, listed_since: u64, last_update: u64) -> Result<(), String> {
        let listing = s.verify()?;
        let host = listing.host().expect("verified listings have a host");
        if self.is_blocked(&listing.room) || self.is_blocked(&host) {
            return Err("this relay doesn't list that session".into());
        }
        if listing.updated_ms > now_ms.saturating_add(MAX_FUTURE_MS) {
            return Err("the listing is dated in the future; check this computer's clock".into());
        }
        if let Some(old) = self.sessions.get(&listing.room) {
            if listing.updated_ms <= old.listing.updated_ms {
                return Err("this relay already has a newer listing for that session".into());
            }
        } else {
            if self.sessions.len() >= MAX_SESSIONS {
                return Err("this relay's list of public sessions is full".into());
            }
            if listing.public && self.sessions.values().filter(|e| e.listing.public && e.listing.host() == Some(host)).count() >= MAX_SESSIONS_PER_HOST {
                return Err(format!("one person can list at most {MAX_SESSIONS_PER_HOST} public sessions here"));
            }
        }
        self.sessions.insert(listing.room, StoredSession { listing, record: s, listed_since, last_update });
        Ok(())
    }

    fn add_profile(&mut self, p: SignedProfile, now_ms: u64) -> Result<(), String> {
        let profile = p.verify()?;
        if self.is_blocked(&profile.actor) {
            return Err("this relay doesn't list that person".into());
        }
        if profile.updated_ms > now_ms.saturating_add(MAX_FUTURE_MS) {
            return Err("the profile is dated in the future; check this computer's clock".into());
        }
        match self.profiles.get(&profile.actor) {
            Some((old, _)) if profile.updated_ms <= old.updated_ms => return Err("this relay already has a newer profile for you".into()),
            None if self.profiles.len() >= MAX_PROFILES => return Err("this relay's list of people is full".into()),
            _ => {}
        }
        self.profiles.insert(profile.actor, (profile, p));
        Ok(())
    }

    fn persist(&mut self, rec: &Record) {
        if let Some(f) = self.file.as_mut() {
            write_record(f, rec);
        }
    }

    /// Hides these sessions and people (room ids or actors), on top of `blocked.txt`.
    pub fn block(&mut self, ids: impl IntoIterator<Item = [u8; 32]>) {
        self.manual.extend(ids);
        self.blocked_read = None;
        self.refresh_blocked();
    }

    fn refresh_blocked(&mut self) {
        if self.blocked_read.map_or(false, |t| t.elapsed() < BLOCK_REREAD) {
            return;
        }
        self.blocked_read = Some(Instant::now());
        let mut text = std::env::var("FARWIRE_RELAY_BLOCK").unwrap_or_default().replace(',', "\n");
        if let Some(p) = self.path.as_ref().and_then(|p| p.parent()).map(|d| d.join("blocked.txt")) {
            text.push('\n');
            text.push_str(&std::fs::read_to_string(p).unwrap_or_default());
        }
        let mut fresh: HashSet<[u8; 32]> =
            text.lines().filter_map(|l| room::parse_room_hex(l.split('#').next().unwrap_or("").trim())).collect();
        fresh.extend(self.manual.iter().copied());
        self.blocked = fresh;
    }

    fn is_blocked(&mut self, id: &[u8; 32]) -> bool {
        self.refresh_blocked();
        self.blocked.contains(id)
    }

    fn visible(&self, e: &StoredSession) -> bool {
        e.listing.public && !self.blocked.contains(&e.listing.room) && e.listing.host().map_or(true, |h| !self.blocked.contains(&h))
    }

    fn visible_sessions(&mut self) -> Vec<&StoredSession> {
        self.refresh_blocked();
        let mut v: Vec<&StoredSession> = self.sessions.values().filter(|e| self.visible(e)).collect();
        v.sort_by(|a, b| b.last_update.cmp(&a.last_update).then(b.listing.updated_ms.cmp(&a.listing.updated_ms)));
        v
    }

    fn entry(e: &StoredSession) -> SessionEntry {
        SessionEntry { listing: e.listing.clone(), listed_since: e.listed_since, last_update: e.last_update }
    }

    /// Public sessions and listed people matching `query` (any words, in names, channel
    /// names or bios; empty: everything), newest sessions and busiest people first.
    pub fn browse(&mut self, query: &str) -> BrowseResult {
        let words: Vec<String> = query.split_whitespace().take(8).map(|w| w.to_lowercase()).collect();
        let hit = |texts: &[&str]| words.is_empty() || words.iter().all(|w| texts.iter().any(|t| t.to_lowercase().contains(w.as_str())));
        let (sessions_of, partners) = self.activity();
        let sessions = self
            .visible_sessions()
            .into_iter()
            .filter(|e| {
                let l = &e.listing;
                let mut texts: Vec<&str> = vec![&l.name];
                texts.extend(l.members.iter().map(|(_, n)| n.as_str()));
                texts.extend(l.channels.iter().map(|c| c.name.as_str()));
                hit(&texts)
            })
            .take(BROWSE_SESSIONS)
            .map(Self::entry)
            .collect();
        let mut people: Vec<PersonEntry> = self
            .profiles
            .values()
            .filter(|(p, _)| p.listed && !self.blocked.contains(&p.actor) && hit(&[&p.name, &p.bio]))
            .map(|(p, _)| PersonEntry {
                profile: p.clone(),
                sessions: sessions_of.get(&p.actor).copied().unwrap_or(0),
                collaborators: partners.get(&p.actor).map_or(0, |s| s.len() as u32),
            })
            .collect();
        people.sort_by(|a, b| {
            (b.sessions, b.collaborators, b.profile.updated_ms).cmp(&(a.sessions, a.collaborators, a.profile.updated_ms))
        });
        people.truncate(BROWSE_PEOPLE);
        BrowseResult { sessions, people }
    }

    /// Public sessions per person, and the people they made them with.
    fn activity(&mut self) -> (HashMap<Actor, u32>, HashMap<Actor, BTreeSet<Actor>>) {
        let mut sessions_of: HashMap<Actor, u32> = HashMap::new();
        let mut partners: HashMap<Actor, BTreeSet<Actor>> = HashMap::new();
        for e in self.visible_sessions() {
            for (a, _) in &e.listing.members {
                *sessions_of.entry(*a).or_default() += 1;
                let set = partners.entry(*a).or_default();
                set.extend(e.listing.members.iter().map(|(b, _)| *b).filter(|b| b != a));
            }
        }
        (sessions_of, partners)
    }

    /// One public session.
    pub fn session(&mut self, room: &RoomId) -> Option<SessionEntry> {
        self.refresh_blocked();
        self.sessions.get(room).filter(|e| self.visible(e)).map(Self::entry)
    }

    /// One person: their profile if they published one (listed or not), and the public
    /// sessions they are in. None if there's neither.
    pub fn person(&mut self, actor: &Actor) -> Option<(Option<PersonEntry>, Vec<SessionEntry>)> {
        self.refresh_blocked();
        if self.blocked.contains(actor) {
            return None;
        }
        let (sessions_of, partners) = self.activity();
        let sessions: Vec<SessionEntry> =
            self.visible_sessions().into_iter().filter(|e| e.listing.members.iter().any(|(a, _)| a == actor)).map(Self::entry).collect();
        let profile = self.profiles.get(actor).map(|(p, _)| PersonEntry {
            profile: p.clone(),
            sessions: sessions_of.get(actor).copied().unwrap_or(0),
            collaborators: partners.get(actor).map_or(0, |s| s.len() as u32),
        });
        if profile.is_none() && sessions.is_empty() {
            return None;
        }
        Some((profile, sessions))
    }

    /// The profile `actor` published, listed or not.
    pub fn profile(&self, actor: &Actor) -> Option<&Profile> {
        self.profiles.get(actor).map(|(p, _)| p)
    }
}

fn room_of(s: &PublicSession) -> RoomId {
    room::room_id_of(&s.genesis)
}

fn write_record(f: &mut File, rec: &Record) -> bool {
    let body = bincode::serialize(rec).expect("record serializes");
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&body);
    f.write_all(&out).and_then(|_| f.flush()).is_ok()
}

fn read_record(r: &mut impl Read) -> Option<Record> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).ok()?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok()?;
    bincode::deserialize(&body).ok()
}

// ---- web pages -------------------------------------------------------------------------

/// A web request to the relay.
pub struct WebRequest<'a> {
    pub method: &'a str,
    /// The path and query, as sent: `/browse?q=bass`.
    pub target: &'a str,
    /// The `Host` header, used to write links back to this relay.
    pub host: Option<&'a str>,
    /// The request reached the proxy in front over HTTPS.
    pub https: bool,
}

pub struct WebReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
    pub location: Option<String>,
}

impl WebReply {
    fn html(status: u16, body: String) -> Self {
        Self { status, content_type: "text/html; charset=utf-8", body, location: None }
    }
    fn json(status: u16, body: String) -> Self {
        Self { status, content_type: "application/json; charset=utf-8", body, location: None }
    }
    pub fn text(status: u16, body: &str) -> Self {
        Self { status, content_type: "text/plain; charset=utf-8", body: body.to_string(), location: None }
    }
}

/// Answers a web request from the directory: the pages people browse, and the same as JSON.
pub fn web(dir: &mut PublicDirectory, req: &WebRequest) -> WebReply {
    if req.method != "GET" && req.method != "HEAD" {
        return WebReply::text(405, "only GET here\n");
    }
    let (path, query) = req.target.split_once('?').unwrap_or((req.target, ""));
    let q = query_param(query, "q").unwrap_or_default();
    let q: String = q.chars().take(100).collect();
    // How DAWs reach this relay, for the links that open a session in farwire.
    let relay = req.host.filter(|h| valid_host(h)).map(|h| format!("{}://{h}", if req.https { "wss" } else { "ws" }));
    let now = now_ms() / 1000;
    let segments: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["healthz"] => WebReply::text(200, "ok\n"),
        [] | ["browse"] => WebReply::html(200, page_browse(&dir.browse(&q), &q, now)),
        ["sessions", hex] => match room::parse_room_hex(hex).and_then(|r| dir.session(&r)) {
            Some(e) => {
                let profiles: Vec<Actor> = e.listing.members.iter().map(|(a, _)| *a).filter(|a| dir.profile(a).is_some()).collect();
                WebReply::html(200, page_session(&e, &profiles, relay.as_deref(), now))
            }
            None => WebReply::html(404, page_missing("That session isn't listed here. Its host may have made it private.")),
        },
        ["people", hex] => match room::parse_room_hex(hex).and_then(|a| dir.person(&a).map(|p| (a, p))) {
            Some((actor, (profile, sessions))) => WebReply::html(200, page_person(&actor, profile.as_ref(), &sessions, now)),
            None => WebReply::html(404, page_missing("Nobody with that id has a profile or a public session here.")),
        },
        ["api", "browse"] => WebReply::json(200, json_browse(&dir.browse(&q), relay.as_deref())),
        ["api", "sessions", hex] => match room::parse_room_hex(hex).and_then(|r| dir.session(&r)) {
            Some(e) => WebReply::json(200, json_session(&e, relay.as_deref())),
            None => WebReply::json(404, "{\"error\":\"not listed\"}".into()),
        },
        ["api", "people", hex] => match room::parse_room_hex(hex).and_then(|a| dir.person(&a).map(|p| (a, p))) {
            Some((actor, (profile, sessions))) => WebReply::json(200, json_person(&actor, profile.as_ref(), &sessions, relay.as_deref())),
            None => WebReply::json(404, "{\"error\":\"not found\"}".into()),
        },
        _ => WebReply::html(404, page_missing("There's no page here.")),
    }
}

fn valid_host(h: &str) -> bool {
    !h.is_empty() && h.len() < 256 && h.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| percent_decode(v))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Text made safe for HTML, in elements and quoted attributes.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn ago(now: u64, then: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => plural(d / 60, "minute"),
        3600..=86_399 => plural(d / 3600, "hour"),
        86_400..=2_591_999 => plural(d / 86_400, "day"),
        _ => plural(d / 2_592_000, "month"),
    }
}

fn plural(n: u64, unit: &str) -> String {
    format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
}

fn length(secs: f32) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

const STYLE: &str = "body{font:15px/1.5 system-ui,sans-serif;margin:0;background:#f6f6f4;color:#1d1d1f}\
main{max-width:860px;margin:0 auto;padding:24px 20px 60px}a{color:#1f5fbf;text-decoration:none}a:hover{text-decoration:underline}\
header{display:flex;align-items:baseline;gap:16px;flex-wrap:wrap}h1{font-size:22px;margin:0}h2{font-size:17px;margin:28px 0 8px}\
.muted{color:#6b6b70}.card{background:#fff;border:1px solid #e3e3e0;border-radius:8px;padding:12px 14px;margin:8px 0}\
.row{display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap}.tag{font-size:12px;border:1px solid #d0d0cc;border-radius:10px;padding:0 7px;margin-left:6px;color:#55555a}\
form{margin:16px 0}input[type=search]{font:inherit;padding:6px 10px;width:min(420px,70vw);border:1px solid #c9c9c5;border-radius:6px}\
button{font:inherit;padding:6px 12px;border:1px solid #c9c9c5;border-radius:6px;background:#fff}\
footer{margin-top:40px;font-size:13px}table{border-collapse:collapse;width:100%}td,th{text-align:left;padding:4px 8px;border-bottom:1px solid #ecece9}\
code{display:block;word-break:break-all;background:#fff;border:1px solid #e3e3e0;border-radius:6px;padding:8px;font-size:13px}\
@media (prefers-color-scheme:dark){body{background:#18181a;color:#e8e8ea}.card,code{background:#222225;border-color:#333337}\
a{color:#7fb0ff}.muted,.tag{color:#9a9aa0}input[type=search],button{background:#222225;color:inherit;border-color:#3a3a3f}td,th{border-color:#2c2c30}}";

fn page(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<title>{} · farwire</title><style>{STYLE}</style></head><body><main><header><h1><a href=\"/browse\">farwire</a></h1>\
<span class=\"muted\">public sessions and the people who make them</span></header>{body}\
<footer class=\"muted\"><p>This is a farwire relay: DAWs connect to it with the farwire plug-in.</p></footer></main></body></html>",
        esc(title)
    )
}

fn page_missing(why: &str) -> String {
    page("Not found", &format!("<p>{}</p><p><a href=\"/browse\">Browse public sessions</a></p>", esc(why)))
}

fn session_card(e: &SessionEntry, now: u64) -> String {
    let l = &e.listing;
    let host = l.members.first().map(|(_, n)| n.as_str()).unwrap_or("");
    let others = l.members.len().saturating_sub(1);
    let takes: u32 = l.channels.iter().map(|c| c.takes).sum();
    let midi = if l.channels.iter().any(|c| c.midi) { "<span class=\"tag\">MIDI</span>" } else { "" };
    format!(
        "<div class=\"card\"><div class=\"row\"><a href=\"/sessions/{}\"><b>{}</b></a><span class=\"muted\">{}</span></div>\
<div class=\"muted\">hosted by {}{} · {} channel{} · {} take{}{midi}</div></div>",
        room::room_hex(&l.room),
        esc(&l.name),
        ago(now, e.last_update),
        esc(host),
        if others > 0 { format!(" with {others} other{}", if others == 1 { "" } else { "s" }) } else { String::new() },
        l.channels.len(),
        if l.channels.len() == 1 { "" } else { "s" },
        takes,
        if takes == 1 { "" } else { "s" },
    )
}

fn person_card(p: &PersonEntry) -> String {
    let bio: String = p.profile.bio.chars().take(140).collect();
    format!(
        "<div class=\"card\"><div class=\"row\"><a href=\"/people/{}\"><b>{}</b></a><span class=\"muted\">{} public session{} · {} collaborator{}</span></div>{}</div>",
        room::room_hex(&p.profile.actor),
        esc(&p.profile.name),
        p.sessions,
        if p.sessions == 1 { "" } else { "s" },
        p.collaborators,
        if p.collaborators == 1 { "" } else { "s" },
        if bio.is_empty() { String::new() } else { format!("<div>{}</div>", esc(&bio)) }
    )
}

fn page_browse(r: &BrowseResult, q: &str, now: u64) -> String {
    let mut body = format!(
        "<form action=\"/browse\" method=\"get\"><input type=\"search\" name=\"q\" value=\"{}\" placeholder=\"Search sessions, channels and people\"> <button>Search</button></form>",
        esc(q)
    );
    body.push_str("<h2>People</h2>");
    if r.people.is_empty() {
        body.push_str("<p class=\"muted\">Nobody has a public profile here yet. Turn on <b>Show me in the browser</b> in the plugin window to appear here.</p>");
    }
    for p in &r.people {
        body.push_str(&person_card(p));
    }
    body.push_str("<h2>Public sessions</h2>");
    if r.sessions.is_empty() {
        body.push_str("<p class=\"muted\">No public sessions here yet. A host makes one public with <b>Make public</b> in the plugin window.</p>");
    }
    for e in &r.sessions {
        body.push_str(&session_card(e, now));
    }
    page(if q.is_empty() { "Browse" } else { q }, &body)
}

fn page_session(e: &SessionEntry, with_profile: &[Actor], relay: Option<&str>, now: u64) -> String {
    let l = &e.listing;
    let person = |a: &Actor, name: &str| {
        if with_profile.contains(a) {
            format!("<a href=\"/people/{}\">{}</a>", room::room_hex(a), esc(name))
        } else {
            esc(name)
        }
    };
    let mut body = format!(
        "<h2>{}</h2><p class=\"muted\">listed {} · updated {}</p><h2>People</h2><p>{}</p>",
        esc(&l.name),
        ago(now, e.listed_since),
        ago(now, e.last_update),
        l.members
            .iter()
            .enumerate()
            .map(|(i, (a, n))| format!("{}{}", person(a, n), if i == 0 { " <span class=\"tag\">host</span>" } else { "" }))
            .collect::<Vec<_>>()
            .join(", ")
    );
    body.push_str("<h2>Channels</h2>");
    if l.channels.is_empty() {
        body.push_str("<p class=\"muted\">No channels yet.</p>");
    } else {
        body.push_str("<table><tr><th>Channel</th><th>Owner</th><th>Kind</th><th>Takes</th><th>Length</th></tr>");
        for c in &l.channels {
            body.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                esc(&c.name),
                person(&c.owner, &l.name_of(&c.owner)),
                if c.midi { "MIDI" } else { "audio" },
                c.takes,
                length(c.seconds)
            ));
        }
        body.push_str("</table>");
    }
    if let Some(relay) = relay {
        body.push_str(&format!(
            "<h2>Listen in farwire</h2><p>Paste this link into the <b>Join</b> box in the farwire plug-in. You can listen to every channel and take; you can't join or change anything.</p><code>{}</code>",
            esc(&l.view_link(relay))
        ));
    }
    page(&l.name, &body)
}

fn page_person(actor: &Actor, p: Option<&PersonEntry>, sessions: &[SessionEntry], now: u64) -> String {
    let name = p.map(|p| p.profile.name.clone()).or_else(|| sessions.first().map(|e| e.listing.name_of(actor))).unwrap_or_else(|| short_id(actor));
    let mut body = format!("<h2>{}</h2><p class=\"muted\">id {}</p>", esc(&name), short_id(actor));
    if let Some(p) = p {
        if !p.profile.bio.is_empty() {
            body.push_str(&format!("<p>{}</p>", esc(&p.profile.bio)));
        }
        body.push_str(&format!(
            "<p class=\"muted\">{} public session{} with {} collaborator{}</p>",
            p.sessions,
            if p.sessions == 1 { "" } else { "s" },
            p.collaborators,
            if p.collaborators == 1 { "" } else { "s" }
        ));
    }
    // People they made public sessions with.
    let mut partners: Vec<(Actor, String)> = Vec::new();
    for e in sessions {
        for (a, n) in &e.listing.members {
            if a != actor && !partners.iter().any(|(b, _)| b == a) {
                partners.push((*a, n.clone()));
            }
        }
    }
    if !partners.is_empty() {
        body.push_str("<h2>Made sessions with</h2><p>");
        body.push_str(
            &partners.iter().map(|(a, n)| format!("<a href=\"/people/{}\">{}</a>", room::room_hex(a), esc(n))).collect::<Vec<_>>().join(", "),
        );
        body.push_str("</p>");
    }
    body.push_str("<h2>Public sessions</h2>");
    if sessions.is_empty() {
        body.push_str("<p class=\"muted\">None yet.</p>");
    }
    for e in sessions {
        body.push_str(&session_card(e, now));
    }
    page(&name, &body)
}

// ---- JSON ------------------------------------------------------------------------------

fn js(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_session(e: &SessionEntry, relay: Option<&str>) -> String {
    let l = &e.listing;
    let members = l.members.iter().map(|(a, n)| format!("{{\"id\":{},\"name\":{}}}", js(&room::room_hex(a)), js(n))).collect::<Vec<_>>().join(",");
    let channels = l
        .channels
        .iter()
        .map(|c| {
            format!(
                "{{\"name\":{},\"owner\":{},\"midi\":{},\"takes\":{},\"seconds\":{:.1}}}",
                js(&c.name),
                js(&room::room_hex(&c.owner)),
                c.midi,
                c.takes,
                c.seconds
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "{{\"id\":{},\"name\":{},\"members\":[{members}],\"channels\":[{channels}],\"listed_since\":{},\"last_update\":{},\"listen_link\":{}}}",
        js(&room::room_hex(&l.room)),
        js(&l.name),
        e.listed_since,
        e.last_update,
        relay.map_or("null".into(), |r| js(&l.view_link(r)))
    )
}

fn json_person_entry(p: &PersonEntry) -> String {
    format!(
        "{{\"id\":{},\"name\":{},\"bio\":{},\"sessions\":{},\"collaborators\":{}}}",
        js(&room::room_hex(&p.profile.actor)),
        js(&p.profile.name),
        js(&p.profile.bio),
        p.sessions,
        p.collaborators
    )
}

fn json_browse(r: &BrowseResult, relay: Option<&str>) -> String {
    format!(
        "{{\"sessions\":[{}],\"people\":[{}]}}",
        r.sessions.iter().map(|e| json_session(e, relay)).collect::<Vec<_>>().join(","),
        r.people.iter().map(json_person_entry).collect::<Vec<_>>().join(",")
    )
}

fn json_person(actor: &Actor, p: Option<&PersonEntry>, sessions: &[SessionEntry], relay: Option<&str>) -> String {
    format!(
        "{{\"id\":{},\"profile\":{},\"sessions\":[{}]}}",
        js(&room::room_hex(actor)),
        p.map_or("null".into(), json_person_entry),
        sessions.iter().map(|e| json_session(e, relay)).collect::<Vec<_>>().join(",")
    )
}
