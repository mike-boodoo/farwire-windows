//! Public sessions and profiles, from the plugin's side: browsing the public relay,
//! keeping this computer's profile published there, and listing a session the host
//! made public on the session's relay. Everything here talks to relays on its own
//! threads, so neither the window nor the network thread waits on them.
//!
//! See `farwire::public` for what is published and what the relay keeps.

use farwire::crdt::Identity;
use farwire::net::Client;
use farwire::public::{now_ms, BrowseResult, Profile, PublicSession, SignedProfile};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

// ---- browsing --------------------------------------------------------------------------

/// What the Browse section shows.
#[derive(Clone, Debug, Default)]
pub struct BrowseView {
    /// The relay browsed: this computer's public relay.
    pub relay: Option<String>,
    pub query: String,
    pub loading: bool,
    pub result: Option<BrowseResult>,
    pub error: String,
    pub fetched: Option<Instant>,
}

static BROWSE: Mutex<Option<BrowseView>> = Mutex::new(None);

pub fn browse_view() -> BrowseView {
    BROWSE.lock().clone().unwrap_or_default()
}

/// Asks the public relay for sessions and people matching `query` (empty: all).
pub fn browse(query: &str) {
    let relay = crate::settings::public_relay();
    let query = query.trim().to_string();
    {
        let mut b = BROWSE.lock();
        let v = b.get_or_insert_with(BrowseView::default);
        if v.loading && v.query == query && v.relay == relay {
            return;
        }
        v.loading = true;
        v.query = query.clone();
        v.relay = relay.clone();
        v.error.clear();
    }
    let Some(relay) = relay else {
        let mut b = BROWSE.lock();
        let v = b.get_or_insert_with(BrowseView::default);
        v.loading = false;
        v.error = "No public relay is set (Connection settings, Public relay).".into();
        return;
    };
    let _ = std::thread::Builder::new().name("farwire-browse".into()).spawn(move || {
        let found = Client::browse(&relay, &query);
        let mut b = BROWSE.lock();
        let v = b.get_or_insert_with(BrowseView::default);
        if v.query != query || v.relay.as_deref() != Some(relay.as_str()) {
            return; // a newer search took over
        }
        v.loading = false;
        v.fetched = Some(Instant::now());
        match found {
            Ok(r) => {
                v.result = Some(r);
                v.error.clear();
            }
            Err(e) => v.error = format!("Couldn't browse {relay}: {e}"),
        }
    });
}

/// The web address of a page on a relay reached over the web (`wss://host` → `https://host/path`).
/// None for relays that only DAWs can reach (plain TCP and TLS).
pub fn web_url(relay: &str, path: &str) -> Option<String> {
    let r = farwire::net::RelayAddr::parse(relay).ok()?;
    if !r.ws {
        return None;
    }
    let host = if r.host.contains(':') { format!("[{}]", r.host) } else { r.host.clone() };
    let default = if r.tls { 443 } else { 80 };
    let port = if r.port == default { String::new() } else { format!(":{}", r.port) };
    Some(format!("{}://{host}{port}{path}", if r.tls { "https" } else { "http" }))
}

// ---- this computer's profile -------------------------------------------------------

static PROFILE_STATUS: Mutex<String> = Mutex::new(String::new());
static PROFILE_KICK: AtomicBool = AtomicBool::new(false);
static PROFILE_THREAD: OnceLock<()> = OnceLock::new();
/// A shown profile is published again this often, so a relay that restarted without
/// its data lists it again.
const PROFILE_REFRESH: Duration = Duration::from_secs(30 * 60);

/// What publishing the profile last said.
pub fn profile_status() -> String {
    PROFILE_STATUS.lock().clone()
}

/// Saves the profile on this computer and publishes it (or takes it down) soon.
pub fn save_profile(name: &str, bio: &str, show: bool) -> bool {
    let name: String = name.trim().chars().take(farwire::public::MAX_NAME).collect();
    let bio: String = bio.trim().chars().take(farwire::public::MAX_BIO).collect();
    let saved = crate::settings::update(|s| {
        s.profile_name = name;
        s.bio = bio;
        s.show_profile = show;
    });
    PROFILE_KICK.store(true, Ordering::Relaxed);
    start_profile();
    saved
}

/// Starts the thread that keeps this computer's profile published (once per process).
pub fn start_profile() {
    PROFILE_THREAD.get_or_init(|| {
        let _ = std::thread::Builder::new().name("farwire-profile".into()).spawn(profile_loop);
    });
}

fn profile_loop() {
    let id = crate::identity::load_or_create();
    // (what was published, when): name, bio, shown.
    let mut last: Option<((String, String, bool), Instant)> = None;
    let mut retry_at = Instant::now();
    loop {
        let kicked = PROFILE_KICK.swap(false, Ordering::Relaxed);
        let s = crate::settings::load();
        let want = (s.profile_name.trim().to_string(), s.bio.trim().to_string(), s.show_profile && !s.profile_name.trim().is_empty());
        let needed = if want.2 {
            last.as_ref().map_or(true, |(w, at)| *w != want || at.elapsed() > PROFILE_REFRESH)
        } else {
            // Not shown: only take it down if it was up.
            s.profile_shown && last.as_ref().map_or(true, |(w, _)| *w != want)
        };
        if needed && (kicked || Instant::now() >= retry_at) {
            match publish_profile(&id, &want) {
                Ok(msg) => {
                    *PROFILE_STATUS.lock() = msg;
                    last = Some((want.clone(), Instant::now()));
                    if s.profile_shown != want.2 {
                        crate::settings::update(|s| s.profile_shown = want.2);
                    }
                }
                Err(msg) => {
                    *PROFILE_STATUS.lock() = msg;
                    retry_at = Instant::now() + Duration::from_secs(60);
                }
            }
        } else if !needed && !want.2 && !s.profile_shown && PROFILE_STATUS.lock().is_empty() {
            *PROFILE_STATUS.lock() = "Not shown in the browser.".into();
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn publish_profile(id: &Identity, (name, bio, show): &(String, String, bool)) -> Result<String, String> {
    let relay = crate::settings::public_relay().ok_or("No public relay is set, so there's nowhere to show your profile.")?;
    let name = if name.is_empty() { "someone".to_string() } else { name.clone() };
    let profile = Profile { actor: id.actor(), name, bio: bio.clone(), listed: *show, updated_ms: now_ms() };
    match Client::publish_profile(&relay, &SignedProfile::sign(id, &profile)) {
        Ok(Ok(())) if *show => Ok(format!("Shown in the browser on {relay}.")),
        Ok(Ok(())) => Ok("Taken out of the browser.".into()),
        Ok(Err(why)) => Err(format!("{relay} didn't take your profile: {why}")),
        Err(e) => Err(format!("Couldn't reach {relay} to publish your profile: {e}. Trying again in a minute.")),
    }
}

// ---- listing a session ----------------------------------------------------------------

/// Keeps a public session's listing up to date on its relay, for the network thread.
/// Each publish runs on its own thread; `upkeep` never blocks.
#[derive(Default)]
pub struct SessionLister {
    /// What was last sent: (public, session version, when).
    last: Option<(bool, u64, Instant)>,
    busy: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    /// After a failure: when to send again.
    retry_at: Option<Instant>,
    status: Arc<Mutex<String>>,
}

/// Changes are listed at most this often...
const LIST_EVERY: Duration = Duration::from_secs(15);
/// ...and a public listing is sent again this often anyway, in case the relay forgot it.
const LIST_REFRESH: Duration = Duration::from_secs(10 * 60);
/// After a failure, the next try waits this long.
const LIST_RETRY: Duration = Duration::from_secs(30);

impl SessionLister {
    /// What listing it last said, for the host.
    pub fn status(&self) -> String {
        self.status.lock().clone()
    }

    /// Call often, as the session's host. `public`: what the session says (None: never
    /// made public, so nothing to list or withdraw). `version` changes with the session.
    pub fn upkeep(&mut self, relay: &str, public: Option<bool>, version: u64, make: impl FnOnce(bool) -> Option<PublicSession>) {
        let Some(want) = public else { return };
        if self.busy.load(Ordering::Acquire) {
            return;
        }
        if self.failed.swap(false, Ordering::AcqRel) {
            self.retry_at = Some(Instant::now() + LIST_RETRY);
        }
        if let Some(at) = self.retry_at {
            if Instant::now() < at {
                return;
            }
            // Send again, whatever was sent before.
            self.retry_at = None;
            self.last = None;
        }
        let due = match self.last {
            None => true,
            Some((w, _, _)) if w != want => true,
            Some((false, _, _)) => false, // withdrawn: nothing more to say
            Some((true, v, at)) => (v != version && at.elapsed() >= LIST_EVERY) || at.elapsed() >= LIST_REFRESH,
        };
        if !due {
            return;
        }
        let Some(session) = make(want) else { return };
        self.last = Some((want, version, Instant::now()));
        self.busy.store(true, Ordering::Release);
        let (busy, failed, status, relay) = (self.busy.clone(), self.failed.clone(), self.status.clone(), relay.to_string());
        let _ = std::thread::Builder::new().name("farwire-list".into()).spawn(move || {
            let msg = match Client::publish_session(&relay, &session) {
                Ok(Ok(())) if want => format!("Listed on {relay}."),
                Ok(Ok(())) => "Taken off the public list.".to_string(),
                Ok(Err(why)) => {
                    failed.store(true, Ordering::Release);
                    format!("{relay} didn't list it: {why}")
                }
                Err(e) => {
                    failed.store(true, Ordering::Release);
                    format!("Couldn't reach {relay} to list it: {e}. Trying again.")
                }
            };
            *status.lock() = msg;
            busy.store(false, Ordering::Release);
        });
    }
}
