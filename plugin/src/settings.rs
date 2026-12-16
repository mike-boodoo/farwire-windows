//! Settings for every farwire instance on this computer (not saved in projects):
//! the public relay new sessions use, who can join the dev session, and your public profile.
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
    /// The public profile people see when browsing (see `crate::public`).
    pub profile_name: String,
    pub bio: String,
    /// Show the profile in the public relay's list of people.
    pub show_profile: bool,
    /// The public relay was last told to show it, so turning it off must take it down.
    pub profile_shown: bool,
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
            "profile_name" => s.profile_name = v,
            "bio" => s.bio = v.replace("\\n", "\n"),
            "show_profile" => s.show_profile = v == "yes",
            "profile_shown" => s.profile_shown = v == "yes",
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
    let yes = |b: bool| if b { "yes" } else { "no" };
    let line = |v: &str| v.replace(['\r', '\n'], " ").trim().to_string();
    let text = format!(
        "# farwire settings for this computer\npublic_relay = {}\nshare = {}\nprofile_name = {}\nbio = {}\nshow_profile = {}\nprofile_shown = {}\n",
        line(&s.public_relay),
        line(&s.share),
        line(&s.profile_name),
        s.bio.trim().replace('\r', "").replace('\n', "\\n"),
        yes(s.show_profile),
        yes(s.profile_shown),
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
