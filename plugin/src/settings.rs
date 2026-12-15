//! Settings for every farwire instance on this computer (not saved in projects):
//! the public relay new sessions use, and who can join the dev session.
//!
//! Kept as `key = value` lines in `settings.txt` next to the identity key, or in the file
//! `FARWIRE_SETTINGS` names.

use parking_lot::Mutex;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The public relay built into this copy of farwire: farwire's own on Render, unless the
/// build names another with `FARWIRE_PUBLIC_RELAY`.
pub const BUILT_IN_PUBLIC_RELAY: &str = match option_env!("FARWIRE_PUBLIC_RELAY") {
    Some(r) => r,
    None => "wss://farwire-relay.onrender.com",
};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// A relay every computer can reach, e.g. `tls://relay.example.com`. Empty: none set here.
    pub public_relay: String,
    /// Who can join the dev session: `this-computer`, `network` or `internet`.
    pub share: String,
}

static LOCK: Mutex<()> = Mutex::new(());
/// The settings as last read, and when: the dev environment asks several times a second.
static CACHE: Mutex<Option<(Instant, Settings)>> = Mutex::new(None);

pub fn path() -> Option<PathBuf> {
    match std::env::var_os("FARWIRE_SETTINGS").filter(|p| !p.is_empty()) {
        Some(p) => Some(PathBuf::from(p)),
        None => dirs::config_dir().map(|d| d.join("farwire").join("settings.txt")),
    }
}

pub fn load() -> Settings {
    if let Some((at, s)) = CACHE.lock().as_ref() {
        if at.elapsed() < Duration::from_secs(1) {
            return s.clone();
        }
    }
    let s = read();
    *CACHE.lock() = Some((Instant::now(), s.clone()));
    s
}

fn read() -> Settings {
    let _g = LOCK.lock();
    let mut s = Settings::default();
    let Some(text) = path().and_then(|p| std::fs::read_to_string(p).ok()) else { return s };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim().to_string();
        match k.trim() {
            "public_relay" => s.public_relay = v,
            "share" => s.share = v,
            _ => {}
        }
    }
    s
}

/// Changes the settings and saves them. Returns false if they couldn't be saved.
pub fn update(f: impl FnOnce(&mut Settings)) -> bool {
    let mut s = read();
    f(&mut s);
    *CACHE.lock() = Some((Instant::now(), s.clone()));
    let _g = LOCK.lock();
    let Some(p) = path() else { return false };
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text = format!(
        "# farwire settings for this computer\npublic_relay = {}\nshare = {}\n",
        s.public_relay.trim(),
        s.share.trim()
    );
    std::fs::write(p, text).is_ok()
}

/// The public relay to use: this computer's setting, else `FARWIRE_PUBLIC_RELAY` (set but
/// empty: none), else the one built in. None when there isn't one.
pub fn public_relay() -> Option<String> {
    let set = load().public_relay.trim().to_string();
    if !set.is_empty() {
        return Some(set);
    }
    let chosen = match std::env::var("FARWIRE_PUBLIC_RELAY") {
        Ok(env) => env,
        Err(_) => BUILT_IN_PUBLIC_RELAY.to_string(),
    };
    Some(chosen.trim().to_string()).filter(|r| !r.is_empty())
}
