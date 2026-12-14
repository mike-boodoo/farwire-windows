//! The remote feature insert.
//!
//! A feature server (see `farwire::feature`) picks which preloaded effect runs
//! on this plugin's output. `run_poller` asks the server once a second on its
//! own thread and publishes the answer through atomics in `FeatureSlot`;
//! `FeatureInsert` reads them on the audio thread and fades the effect in or
//! out over 50 ms, so a swap never clicks. The effect's memory is allocated in
//! `initialize()`, so swapping allocates nothing on the audio thread.
//!
//! The same poll fetches the server's banner messages, which the editor scrolls
//! across the top of the window.
//!
//! The insert only touches what this track plays. What Send mode records and
//! shares is the dry input, as before.

use crate::shared::{Config, Shared};
use farwire::feature::{self, Endpoint, FeatureKind, FeatureSpec};
use farwire::reverb::{Reverb, ReverbParams};
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the plugin asks the feature server.
pub const POLL_INTERVAL: Duration = Duration::from_millis(1000);
const FADE_SECS: f32 = 0.05;
/// Freeverb's customary wet scale: its raw output is quiet.
const WET_SCALE: f32 = 3.0;

/// The active feature, as the audio thread sees it.
#[derive(Default)]
pub struct FeatureSlot {
    kind: AtomicU8,
    mix: AtomicU32,
    room: AtomicU32,
    damp: AtomicU32,
    width: AtomicU32,
    pub version: AtomicU64,
}

impl FeatureSlot {
    pub fn store(&self, spec: &FeatureSpec) {
        self.mix.store(spec.mix.to_bits(), Ordering::Relaxed);
        self.room.store(spec.reverb.room.to_bits(), Ordering::Relaxed);
        self.damp.store(spec.reverb.damp.to_bits(), Ordering::Relaxed);
        self.width.store(spec.reverb.width.to_bits(), Ordering::Relaxed);
        self.version.store(spec.version, Ordering::Relaxed);
        self.kind.store(spec.kind.to_u8(), Ordering::Release);
    }

    pub fn kind(&self) -> FeatureKind {
        FeatureKind::from_u8(self.kind.load(Ordering::Acquire))
    }

    fn f(a: &AtomicU32) -> f32 {
        f32::from_bits(a.load(Ordering::Relaxed))
    }

    pub fn mix(&self) -> f32 {
        Self::f(&self.mix)
    }

    pub fn reverb(&self) -> ReverbParams {
        ReverbParams { room: Self::f(&self.room), damp: Self::f(&self.damp), width: Self::f(&self.width) }
    }
}

/// Audio-thread half: the preloaded effects and the fade between them.
pub struct FeatureInsert {
    reverb: Reverb,
    /// Current wet amount, ramping toward the slot's target.
    wet: f32,
    step: f32,
}

impl FeatureInsert {
    /// Allocates every preloaded effect. Call from `initialize()`.
    pub fn new(sample_rate: u32) -> Self {
        Self { reverb: Reverb::new(sample_rate), wet: 0.0, step: 1.0 / (FADE_SECS * sample_rate.max(1) as f32) }
    }

    /// How much effect is mixed in right now (0 when fully off).
    pub fn wet(&self) -> f32 {
        self.wet
    }

    /// Adds the active feature to `channels` in place. No allocation, no locks.
    pub fn process(&mut self, channels: &mut [&mut [f32]], slot: &FeatureSlot) {
        let target = match slot.kind() {
            FeatureKind::Reverb => slot.mix().clamp(0.0, 1.0),
            FeatureKind::None => 0.0,
        };
        if self.wet == 0.0 && target == 0.0 {
            return;
        }
        self.reverb.set_params(slot.reverb());
        let n = channels.first().map_or(0, |c| c.len());
        let stereo = channels.len() >= 2;
        for i in 0..n {
            let (l, r) = if stereo { (channels[0][i], channels[1][i]) } else { (channels[0][i], channels[0][i]) };
            let (wl, wr) = self.reverb.tick(l, r);
            let g = self.wet * WET_SCALE;
            if stereo {
                channels[0][i] = l + wl * g;
                channels[1][i] = r + wr * g;
                for ch in channels.iter_mut().skip(2) {
                    ch[i] += (wl + wr) * 0.5 * g;
                }
            } else {
                channels[0][i] = l + (wl + wr) * 0.5 * g;
            }
            if self.wet < target {
                self.wet = (self.wet + self.step).min(target);
            } else if self.wet > target {
                self.wet = (self.wet - self.step).max(target);
            }
        }
        if self.wet == 0.0 {
            // Fully swapped out: drop the old tail so swapping back in starts clean.
            self.reverb.clear();
        }
    }
}

/// How to reach the feature server: the project's address and token, else
/// `FARWIRE_FEATURE_SERVER` and `FARWIRE_FEATURE_TOKEN`. `FARWIRE_FEATURE_CA` names
/// extra certificates to trust for https (a self-signed server's).
pub fn server_endpoint(config: &RwLock<Config>) -> Endpoint {
    let env = |name: &str| std::env::var(name).unwrap_or_default().trim().to_string();
    let (url, token) = {
        let c = config.read();
        (c.feature_server.trim().to_string(), c.feature_token.trim().to_string())
    };
    let url = if url.is_empty() { env("FARWIRE_FEATURE_SERVER") } else { url };
    let token = if token.is_empty() { env("FARWIRE_FEATURE_TOKEN") } else { token };
    let ca = env("FARWIRE_FEATURE_CA");
    Endpoint { url, token, ca_file: (!ca.is_empty()).then(|| ca.into()) }
}

/// One poll: asks the server and publishes the result. Returns the status line.
pub fn poll_once(ep: &Endpoint, shared: &Shared, last: &mut Option<FeatureSpec>) -> String {
    let addr = ep.url.as_str();
    if addr.is_empty() {
        if last.take().is_some() {
            shared.feature.store(&FeatureSpec::default());
        }
        shared.messages.lock().clear();
        return "no feature server set: nothing preloaded is active".into();
    }
    // Banner messages: kept as they are while the server can't be reached.
    if let Ok(list) = feature::fetch_messages(ep, Duration::from_millis(1500)) {
        let mut shown = shared.messages.lock();
        if *shown != list {
            *shown = list;
        }
    }
    match feature::fetch(ep, Duration::from_millis(1500)) {
        Ok(spec) => {
            shared.feature.store(&spec);
            *last = Some(spec);
            format!("{} from {addr}{}", spec.summary(), if ep.is_https() { " (secure)" } else { "" })
        }
        // Keep running whatever was swapped in last: it is preloaded, so it works offline.
        Err(e) => {
            let why = if e.contains(" 401 ") { "refused the token: set the feature token".to_string() } else { format!("unreachable ({e})") };
            match last {
                Some(spec) => format!("{addr} {why}; keeping {}", spec.summary()),
                None => format!("{addr} {why}"),
            }
        }
    }
}

/// Polls the feature server until `stop` is set.
pub fn run_poller(shared: Arc<Shared>, config: Arc<RwLock<Config>>, stop: Arc<AtomicBool>) {
    let mut last = None;
    let mut last_ep = Endpoint::default();
    let mut next = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let ep = server_endpoint(&config);
        if ep != last_ep {
            last_ep = ep.clone();
            next = Instant::now();
        }
        if Instant::now() >= next {
            let status = poll_once(&ep, &shared, &mut last);
            *shared.feature_status.lock() = status;
            next = Instant::now() + POLL_INTERVAL;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
