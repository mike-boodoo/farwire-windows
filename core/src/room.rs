//! Rooms: the "meeting" two or more DAWs meet in.
//!
//! * A room's id is the hash of its creator's signed `CreateRoom` op (the
//!   genesis). It is 32 bytes, needs no registry, and cannot be faked.
//! * An invite link carries the relay, the room id and a 32-byte secret. The
//!   secret never reaches a server (it sits after `#` in the link). From it
//!   come the room key, which encrypts everything sent in the room, and the
//!   invite key, which lets a link holder admit themselves.
//! * A short code (`482-913-0571`) is a server-side alias for a room id. It
//!   carries no secret, so joining by code means knocking and waiting for the
//!   host to admit you; the host then hands over the room key in a sealed box.

use crate::crdt::{Actor, Identity, SignedOp};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};

pub type RoomId = [u8; 32];
pub type Secret = [u8; 32];
pub type RoomKey = [u8; 32];

/// Frames that travel unencrypted, so people who are not in a room yet can use them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Door {
    /// "Let me in": signed by the person knocking.
    Knock { room: RoomId, actor: Actor, name: String, sig: Vec<u8> },
    /// The host's answer to a knock: the room key and genesis, sealed to the newcomer.
    Welcome { room: RoomId, to: Actor, from: Actor, nonce: [u8; 24], sealed: Vec<u8> },
}

pub fn room_id_of(genesis: &SignedOp) -> RoomId {
    blake3::Hasher::new_derive_key("farwire room id v1").update(&genesis.payload).finalize().into()
}

pub fn new_secret() -> Secret {
    let mut s = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut s);
    s
}

pub fn room_key(secret: &Secret) -> RoomKey {
    blake3::derive_key("farwire room key v1", secret)
}

fn invite_signing_key(secret: &Secret) -> SigningKey {
    SigningKey::from_bytes(&blake3::derive_key("farwire invite key v1", secret))
}

/// Public half of the invite key, recorded in the room's genesis.
pub fn invite_public_key(secret: &Secret) -> [u8; 32] {
    invite_signing_key(secret).verifying_key().to_bytes()
}

fn join_message(room: &RoomId, actor: &Actor) -> Vec<u8> {
    [b"farwire-join-v1".as_slice(), room, actor].concat()
}

/// Proof that `actor` holds the room's invite link. Binds to that actor, so it can't be reused by anyone else.
pub fn sign_join(secret: &Secret, room: &RoomId, actor: &Actor) -> Vec<u8> {
    invite_signing_key(secret).sign(&join_message(room, actor)).to_bytes().to_vec()
}

pub fn verify_join(invite_key: &[u8; 32], room: &RoomId, actor: &Actor, sig: &[u8]) -> bool {
    let (Ok(key), Ok(sig)) = (VerifyingKey::from_bytes(invite_key), Signature::from_slice(sig)) else {
        return false;
    };
    key.verify(&join_message(room, actor), &sig).is_ok()
}

fn knock_message(room: &RoomId, name: &str) -> Vec<u8> {
    [b"farwire-knock-v1".as_slice(), room, name.as_bytes()].concat()
}

pub fn knock(id: &Identity, room: &RoomId, name: &str) -> Door {
    Door::Knock { room: *room, actor: id.actor(), name: name.to_string(), sig: id.sign_bytes(&knock_message(room, name)).to_vec() }
}

pub fn verify_knock(room: &RoomId, actor: &Actor, name: &str, sig: &[u8]) -> bool {
    let (Ok(key), Ok(sig)) = (VerifyingKey::from_bytes(actor), Signature::from_slice(sig)) else {
        return false;
    };
    key.verify(&knock_message(room, name), &sig).is_ok()
}

// ---- encryption of room traffic -------------------------------------------

/// Encrypts with the room key. The nonce is derived from the content, so the same
/// frame always encrypts to the same bytes: the relay can then drop resent copies
/// without being able to read them. (It learns only that two frames are equal.)
pub fn seal(key: &RoomKey, plaintext: &[u8]) -> ([u8; 24], Vec<u8>) {
    let n: [u8; 32] = blake3::keyed_hash(key, plaintext).into();
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&n[..24]);
    let ct = XChaCha20Poly1305::new(key.into()).encrypt(XNonce::from_slice(&nonce), plaintext).expect("encryption cannot fail");
    (nonce, ct)
}

pub fn open(key: &RoomKey, nonce: &[u8; 24], ct: &[u8]) -> Option<Vec<u8>> {
    XChaCha20Poly1305::new(key.into()).decrypt(XNonce::from_slice(nonce), ct).ok()
}

/// What a Welcome carries, sealed to the newcomer.
#[derive(Serialize, Deserialize)]
pub struct WelcomeBody {
    pub key: RoomKey,
    pub genesis: SignedOp,
}

/// Seals `plaintext` so only `to` can read it and they can tell it came from `from`.
/// Uses each side's ed25519 identity converted to X25519.
pub fn box_seal(from: &Identity, to: &Actor, plaintext: &[u8]) -> Option<([u8; 24], Vec<u8>)> {
    let their = crypto_box::PublicKey::from(x25519_public(to)?);
    let mine = crypto_box::SecretKey::from(from.x25519_secret());
    let mut nonce = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let ct = crypto_box::SalsaBox::new(&their, &mine).encrypt(&nonce.into(), plaintext).ok()?;
    Some((nonce, ct))
}

pub fn box_open(me: &Identity, from: &Actor, nonce: &[u8; 24], ct: &[u8]) -> Option<Vec<u8>> {
    let their = crypto_box::PublicKey::from(x25519_public(from)?);
    let mine = crypto_box::SecretKey::from(me.x25519_secret());
    crypto_box::SalsaBox::new(&their, &mine).decrypt(&(*nonce).into(), ct).ok()
}

fn x25519_public(actor: &Actor) -> Option<[u8; 32]> {
    Some(VerifyingKey::from_bytes(actor).ok()?.to_montgomery().to_bytes())
}

// ---- links and codes --------------------------------------------------------

/// Everything needed to join a room without anyone's approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub relay: String,
    pub room: RoomId,
    pub secret: Secret,
}

impl Invite {
    /// `farwire://relay.example.net:7447/<room id>#<secret>`, or `farwires://…` when the
    /// relay speaks TLS (`tls://relay.example.net`).
    pub fn to_link(&self) -> String {
        format!("{}/{}#{}", relay_prefix(&self.relay), room_hex(&self.room), b32(&self.secret))
    }
}

/// A link with a short code: `farwire://relay:7447/c/482-913-0571`. People who join
/// with it knock and wait for the host.
/// A link that opens a public session to listen to it: the room and its key, no invite.
pub fn view_link(relay: &str, room: &RoomId, key: &RoomKey) -> String {
    format!("{}/view/{}#{}", relay_prefix(relay), room_hex(room), b32(key))
}

/// What a view link names: where a public session is, and the key that reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub relay: String,
    pub room: RoomId,
    pub key: RoomKey,
}

pub fn code_link(relay: &str, code: &str) -> String {
    format!("{}/c/{code}", relay_prefix(relay))
}

/// `farwire://host:port`, `farwires://host[:port]` for a TLS relay, or
/// `farwire+wss://host[:port]` for one reached through a WebSocket.
fn relay_prefix(relay: &str) -> String {
    let relay = relay.trim();
    let lower = relay.to_ascii_lowercase();
    for (scheme, link) in [("tls://", "farwires://"), ("wss://", "farwire+wss://"), ("ws://", "farwire+ws://")] {
        if lower.starts_with(scheme) {
            return format!("{link}{}", &relay[scheme.len()..]);
        }
    }
    format!("farwire://{relay}")
}

/// What someone pasted into the Join box.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinTarget {
    Invite(Invite),
    /// A short code, optionally with the relay it lives on.
    Code { relay: Option<String>, code: String },
    /// A public session to listen to, from a view link.
    View(View),
}

pub fn parse_join(input: &str) -> Result<JoinTarget, &'static str> {
    let s = input.trim();
    if let Some(code) = normalize_code(s) {
        return Ok(JoinTarget::Code { relay: None, code });
    }
    // Accept a link anywhere in pasted text ("join me: farwire://…").
    let lower = s.to_ascii_lowercase();
    // The link's scheme says how to reach its relay.
    let (start, scheme, prefix) = [("farwire://", ""), ("farwires://", "tls://"), ("farwire+wss://", "wss://"), ("farwire+ws://", "ws://")]
        .iter()
        .filter_map(|(scheme, prefix)| lower.find(scheme).map(|i| (i, *scheme, *prefix)))
        .min_by_key(|(i, ..)| *i)
        .ok_or("paste a farwire:// link or a 10-digit code")?;
    let link = s[start..]
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_end_matches(|c: char| matches!(c, ')' | ']' | '>' | '.' | ',' | ';' | '"' | '\''));
    let rest = &link[scheme.len()..];
    let (path, fragment) = match rest.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (rest, None),
    };
    let (relay, tail) = path.split_once('/').ok_or("the link is missing its room")?;
    if relay.is_empty() {
        return Err("the link is missing its relay address");
    }
    let relay = format!("{prefix}{relay}");
    let relay = relay.as_str();
    if let Some(code) = tail.strip_prefix("c/") {
        let code = normalize_code(code).ok_or("that code should be 10 digits")?;
        return Ok(JoinTarget::Code { relay: Some(relay.to_string()), code });
    }
    if let Some(hex) = tail.strip_prefix("view/") {
        let room = parse_room_hex(hex.trim_end_matches('/')).ok_or("the room id in the link is damaged")?;
        let key = fragment.and_then(unb32).ok_or("the link is missing its key (the part after #)")?;
        return Ok(JoinTarget::View(View { relay: relay.to_string(), room, key }));
    }
    let room = parse_room_hex(tail.trim_end_matches('/')).ok_or("the room id in the link is damaged")?;
    let secret = fragment.and_then(unb32).ok_or("the link is missing its secret (the part after #)")?;
    Ok(JoinTarget::Invite(Invite { relay: relay.to_string(), room, secret }))
}

/// A new random 10-digit code, formatted `123-456-7890`.
pub fn new_code() -> String {
    let n = rand::random::<u64>() % 10_000_000_000;
    let d = format!("{n:010}");
    format!("{}-{}-{}", &d[..3], &d[3..6], &d[6..])
}

/// Accepts `1234567890`, `123-456-7890`, `123 456 7890`; returns the dashed form.
pub fn normalize_code(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(|c| !matches!(c, '-' | ' ')).collect();
    if digits.len() != 10 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(format!("{}-{}-{}", &digits[..3], &digits[3..6], &digits[6..]))
}

pub fn room_hex(room: &RoomId) -> String {
    room.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_room_hex(s: &str) -> Option<RoomId> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in s.as_bytes().chunks(2).enumerate() {
        out[i] = u8::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
    }
    Some(out)
}

pub fn b32(bytes: &[u8]) -> String {
    data_encoding::BASE32_NOPAD.encode(bytes).to_ascii_lowercase()
}

pub fn unb32(s: &str) -> Option<Secret> {
    let v = data_encoding::BASE32_NOPAD.decode(s.trim().to_ascii_uppercase().as_bytes()).ok()?;
    v.try_into().ok()
}
