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
//! `feature = module` plays the server's signed WebAssembly module instead: code
//! that changes in place (see `farwire::module`). The poller thread downloads a
//! newer module, checks its signature against the key built into the plugin,
//! instantiates it and runs it once, then hands it to the audio thread through a
//! lock-free ring. The audio thread crossfades from the old module to the new one
//! over 50 ms and sends the old one back to be dropped off the audio thread. A
//! module that traps or runs too long is switched off (the track plays dry) and
//! the status line says so.
//!
//! The insert only touches what this track plays. What Send mode records and
//! shares is the dry input, as before.

use crate::shared::{Config, Shared};
use farwire::feature::{self, Endpoint, FeatureKind, FeatureSpec};
use farwire::module::{ModuleBundle, ModuleInstance, ModuleInfo};
use farwire::reverb::{Reverb, ReverbParams};
use nih_plug::util::permit_alloc;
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
    /// Version of the module the audio thread is running (0: none).
    pub module_running: AtomicU64,
    /// Version of the last module the audio thread had to stop (0: none).
    pub module_faulted: AtomicU64,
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

    fn f_room(&self) -> f32 {
        Self::f(&self.room)
    }

    fn f_damp(&self) -> f32 {
        Self::f(&self.damp)
    }

    fn f_width(&self) -> f32 {
        Self::f(&self.width)
    }

    pub fn reverb(&self) -> ReverbParams {
        ReverbParams { room: Self::f(&self.room), damp: Self::f(&self.damp), width: Self::f(&self.width) }
    }
}

/// Modules on their way to the audio thread, and back.
const MODULE_RING: usize = 8;

/// The audio thread's ends of the module rings.
pub struct ModuleAudioSide {
    incoming: rtrb::Consumer<Box<ModuleInstance>>,
    retired: rtrb::Producer<Box<ModuleInstance>>,
    max_block: usize,
}

/// The poller's half: fetches, checks and loads modules.
pub struct ModuleLoader {
    trusted: [u8; 32],
    rate: u32,
    max_block: usize,
    outgoing: rtrb::Producer<Box<ModuleInstance>>,
    retired: rtrb::Consumer<Box<ModuleInstance>>,
    /// Highest version handed to the audio thread.
    loaded: Option<(String, u64)>,
    /// The last version that could not be used, and why, so it isn't fetched again and again.
    failed: Option<(u64, String, String)>,
}

/// Creates the rings between a `ModuleLoader` (poller thread) and the audio
/// thread's `ModuleAudioSide`. Call from `initialize()`.
pub fn module_link(trusted: [u8; 32], rate: u32, max_block: usize) -> (ModuleLoader, ModuleAudioSide) {
    let (outgoing, incoming) = rtrb::RingBuffer::new(MODULE_RING);
    let (retired_tx, retired_rx) = rtrb::RingBuffer::new(MODULE_RING * 2);
    let max_block = max_block.max(1);
    (
        ModuleLoader { trusted, rate, max_block, outgoing, retired: retired_rx, loaded: None, failed: None },
        ModuleAudioSide { incoming, retired: retired_tx, max_block },
    )
}

impl ModuleLoader {
    /// Drops modules the audio thread is done with.
    fn collect(&mut self) {
        while self.retired.pop().is_ok() {}
    }

    /// Fetches, checks and loads the server's module if it is newer than the one
    /// running. Returns a few words for the status line.
    pub fn poll(&mut self, ep: &Endpoint, slot: &FeatureSlot) -> String {
        self.collect();
        let timeout = Duration::from_millis(1500);
        let info = match feature::fetch_module_info(ep, timeout) {
            Ok(Some(info)) => info,
            Ok(None) => return self.describe(slot, Some("the server has no module yet")),
            Err(e) => return self.describe(slot, Some(&format!("module check failed ({e})"))),
        };
        let newer = self.loaded.as_ref().map_or(true, |(_, v)| info.version > *v);
        let failed_before = self.failed.as_ref().is_some_and(|(v, h, _)| *v == info.version && *h == info.hash);
        if newer && !failed_before {
            if let Err(e) = self.load(ep, &info) {
                self.failed = Some((info.version, info.hash.clone(), e));
            }
        }
        self.describe(slot, None)
    }

    fn load(&mut self, ep: &Endpoint, info: &ModuleInfo) -> Result<(), String> {
        let bundle: ModuleBundle = feature::fetch_module(ep, Duration::from_secs(20))?;
        bundle.verify(&self.trusted).map_err(|e| format!("{} v{} refused: {e}", bundle.name, bundle.version))?;
        if let Some((_, v)) = &self.loaded {
            if bundle.version <= *v {
                return Err(format!("{} v{} is older than the running v{v}", bundle.name, bundle.version));
            }
        }
        if bundle.version != info.version {
            return Err(format!("the server announced v{} but sent v{}", info.version, bundle.version));
        }
        let instance = ModuleInstance::load(&bundle, self.rate, self.max_block).map_err(|e| format!("{} v{}: {e}", bundle.name, bundle.version))?;
        self.outgoing.push(Box::new(instance)).map_err(|_| "the audio thread isn't taking modules (is the plugin processing?)".to_string())?;
        self.loaded = Some((bundle.name, bundle.version));
        Ok(())
    }

    fn describe(&self, slot: &FeatureSlot, problem: Option<&str>) -> String {
        let mut out = match &self.loaded {
            Some((name, v)) if slot.module_faulted.load(Ordering::Relaxed) == *v => {
                format!("module {name} v{v} stopped (it crashed or ran too long): playing dry")
            }
            Some((name, v)) => format!("module {name} v{v} (signed)"),
            None => "no module loaded".to_string(),
        };
        if let Some((v, _, why)) = &self.failed {
            if self.loaded.as_ref().map_or(true, |(_, cur)| v > cur) {
                out.push_str(&format!("; v{v} not used: {why}"));
            }
        }
        if let Some(p) = problem {
            out.push_str("; ");
            out.push_str(p);
        }
        out
    }
}

/// The audio thread's modules: the one playing, the one fading out, and their buffers.
struct ModulePlayer {
    side: ModuleAudioSide,
    current: Option<Box<ModuleInstance>>,
    old: Option<Box<ModuleInstance>>,
    /// 0..1: how far the crossfade from `old` to `current` has got.
    xfade: f32,
    /// 0..1: how much of the module output replaces the track.
    amount: f32,
    dry: [Vec<f32>; 2],
    new_out: [Vec<f32>; 2],
    old_out: [Vec<f32>; 2],
}

impl ModulePlayer {
    fn new(side: ModuleAudioSide) -> Self {
        let buf = || [vec![0.0; side.max_block], vec![0.0; side.max_block]];
        Self { current: None, old: None, xfade: 1.0, amount: 0.0, dry: buf(), new_out: buf(), old_out: buf(), side }
    }

    /// Hands a module back to the poller to be dropped. If the ring is full the
    /// poller has stopped, so the plugin is shutting down: leak rather than free
    /// on the audio thread.
    fn retire(&mut self, m: Box<ModuleInstance>) {
        if let Err(rtrb::PushError::Full(m)) = self.side.retired.push(m) {
            std::mem::forget(m);
        }
    }

    fn receive(&mut self, slot: &FeatureSlot) {
        while let Ok(m) = self.side.incoming.pop() {
            slot.module_running.store(m.version, Ordering::Relaxed);
            if let Some(old) = self.old.take() {
                self.retire(old);
            }
            self.old = self.current.replace(m);
            self.xfade = 0.0;
            // Not audible right now: nothing to crossfade from.
            if self.amount == 0.0 || self.old.is_none() {
                if let Some(old) = self.old.take() {
                    self.retire(old);
                }
                self.xfade = 1.0;
            }
        }
    }

    fn run(m: &mut Option<Box<ModuleInstance>>, out: &mut [Vec<f32>; 2], dry: &[Vec<f32>; 2], n: usize, params: [f32; 4], slot: &FeatureSlot) -> Option<Box<ModuleInstance>> {
        let [l, r] = out;
        l[..n].copy_from_slice(&dry[0][..n]);
        r[..n].copy_from_slice(&dry[1][..n]);
        let inst = m.as_mut()?;
        // Trapping builds an error message (allocates); the normal path does not.
        let ok = permit_alloc(|| inst.set_params(params).and_then(|_| inst.process(&mut l[..n], &mut r[..n])));
        if ok.is_err() {
            slot.module_faulted.store(inst.version, Ordering::Relaxed);
            slot.module_running.store(0, Ordering::Relaxed);
            l[..n].copy_from_slice(&dry[0][..n]);
            r[..n].copy_from_slice(&dry[1][..n]);
            return m.take();
        }
        None
    }

    /// Blends the module's output into `channels` (frames `at..at + n`).
    fn process(&mut self, channels: &mut [&mut [f32]], at: usize, n: usize, target: f32, step: f32, slot: &FeatureSlot) {
        if self.amount == 0.0 && target == 0.0 {
            return;
        }
        let stereo = channels.len() >= 2;
        for i in 0..n {
            self.dry[0][i] = channels[0][at + i];
            self.dry[1][i] = if stereo { channels[1][at + i] } else { channels[0][at + i] };
        }
        let params = [slot.mix(), slot.f_room(), slot.f_damp(), slot.f_width()];
        if let Some(dead) = Self::run(&mut self.current, &mut self.new_out, &self.dry, n, params, slot) {
            self.retire(dead);
        }
        if self.xfade < 1.0 {
            if let Some(dead) = Self::run(&mut self.old, &mut self.old_out, &self.dry, n, params, slot) {
                self.retire(dead);
            }
        }
        for i in 0..n {
            let x = self.xfade;
            let a = self.amount;
            let ml = self.old_out[0][i] * (1.0 - x) + self.new_out[0][i] * x;
            let mr = self.old_out[1][i] * (1.0 - x) + self.new_out[1][i] * x;
            if stereo {
                channels[0][at + i] = channels[0][at + i] * (1.0 - a) + ml * a;
                channels[1][at + i] = channels[1][at + i] * (1.0 - a) + mr * a;
            } else {
                channels[0][at + i] = channels[0][at + i] * (1.0 - a) + (ml + mr) * 0.5 * a;
            }
            if x < 1.0 {
                self.xfade = (x + step).min(1.0);
            }
            if a < target {
                self.amount = (a + step).min(target);
            } else if a > target {
                self.amount = (a - step).max(target);
            }
        }
        if self.xfade >= 1.0 {
            if let Some(old) = self.old.take() {
                self.retire(old);
            }
        }
    }
}

/// Audio-thread half: the preloaded effects, the module, and the fades between them.
pub struct FeatureInsert {
    reverb: Reverb,
    /// Current wet amount, ramping toward the slot's target.
    wet: f32,
    step: f32,
    modules: Option<ModulePlayer>,
}

impl FeatureInsert {
    /// Allocates every preloaded effect. Call from `initialize()`.
    pub fn new(sample_rate: u32) -> Self {
        Self { reverb: Reverb::new(sample_rate), wet: 0.0, step: 1.0 / (FADE_SECS * sample_rate.max(1) as f32), modules: None }
    }

    /// Also plays modules the `ModuleLoader` sends.
    pub fn with_modules(mut self, side: ModuleAudioSide) -> Self {
        self.modules = Some(ModulePlayer::new(side));
        self
    }

    /// How much of the module replaces the track right now (0: none).
    pub fn module_amount(&self) -> f32 {
        self.modules.as_ref().map_or(0.0, |m| m.amount)
    }

    /// How much effect is mixed in right now (0 when fully off).
    pub fn wet(&self) -> f32 {
        self.wet
    }

    /// Adds the active feature to `channels` in place. No allocation, no locks.
    pub fn process(&mut self, channels: &mut [&mut [f32]], slot: &FeatureSlot) {
        let kind = slot.kind();
        if let Some(player) = self.modules.as_mut() {
            player.receive(slot);
            let target = if kind == FeatureKind::Module && player.current.is_some() { 1.0 } else { 0.0 };
            let n = channels.first().map_or(0, |c| c.len());
            let mut at = 0;
            while at < n {
                let len = (n - at).min(player.side.max_block);
                player.process(channels, at, len, target, self.step, slot);
                at += len;
            }
        }
        self.process_reverb(channels, slot, kind);
    }

    fn process_reverb(&mut self, channels: &mut [&mut [f32]], slot: &FeatureSlot, kind: FeatureKind) {
        let target = match kind {
            FeatureKind::Reverb => slot.mix().clamp(0.0, 1.0),
            FeatureKind::None | FeatureKind::Module => 0.0,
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

/// Polls the feature server until `stop` is set. With a `loader`, also fetches
/// the server's module while the feature is `module`.
pub fn run_poller(shared: Arc<Shared>, config: Arc<RwLock<Config>>, stop: Arc<AtomicBool>, mut loader: Option<ModuleLoader>) {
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
            let mut status = poll_once(&ep, &shared, &mut last);
            if let Some(loader) = loader.as_mut() {
                if !ep.url.is_empty() && shared.feature.kind() == FeatureKind::Module {
                    status.push_str(": ");
                    status.push_str(&loader.poll(&ep, &shared.feature));
                } else {
                    loader.collect();
                }
            }
            *shared.feature_status.lock() = status;
            next = Instant::now() + POLL_INTERVAL;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
