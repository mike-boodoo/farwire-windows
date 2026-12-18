//! What a host does with farwire, separate from nih-plug: start the network and
//! feature threads for an instance, then run each audio block through it.
//!
//! The VST3/CLAP plugin (`lib.rs`) and the dev host's virtual DAWs (`devhost/`) both
//! use this, so a virtual DAW runs farwire exactly the way a real DAW does.

use crate::engine::{Engine, EngineIo};
use crate::feature::{self, FeatureInsert};
use crate::module_key;
use crate::rt::{self, BlockInfo, RtState};
use crate::shared::{Config, MidiBuf, MidiMsg, Mode, Shared};
use farwire::crdt::Identity;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// One activated farwire instance: its audio-thread state plus the threads behind it.
/// Dropping it stops the threads (the network thread finishes any take in progress first).
pub struct Running {
    rt: RtState,
    feature: FeatureInsert,
    shared: Arc<Shared>,
    engine_stop: Arc<AtomicBool>,
    feature_stop: Option<Arc<AtomicBool>>,
}

impl Running {
    /// Allocates everything the audio thread needs for blocks of up to `max_block`
    /// samples at `rate`, and starts the network and feature threads.
    /// `mode` is read by the network thread to know what the instance is doing.
    /// Returns `None` if the network thread could not be started.
    pub fn start(
        shared: Arc<Shared>,
        config: Arc<RwLock<Config>>,
        mode: Box<dyn Fn() -> Mode + Send>,
        identity: Identity,
        rate: u32,
        max_block: usize,
    ) -> Option<Self> {
        let rate = rate.max(1);
        let max_block = max_block.max(1);
        let (to_net_size, live_size) = rt::ring_sizes(rate);
        let (to_net, from_rt) = rtrb::RingBuffer::new(to_net_size);
        let (live_tx, live_rx) = rtrb::RingBuffer::new(live_size);
        let (live_midi_tx, live_midi_rx) = rtrb::RingBuffer::new(rt::LIVE_MIDI_RING);
        let rt = RtState::new(shared.clone(), to_net, live_rx, live_midi_rx, rate, max_block);

        // Every preloaded feature is allocated now, so the server can swap them in at any time.
        // Modules (code from the server) arrive through a ring set up now, too.
        let (feature, loader) = match module_key::trusted() {
            Ok(key) => {
                let (loader, side) = feature::module_link(key, rate, max_block);
                (FeatureInsert::new(rate).with_modules(side), Some(loader))
            }
            Err(e) => {
                nih_plug::nih_error!("farwire: modules are off: {e}");
                (FeatureInsert::new(rate), None)
            }
        };

        let engine = Engine::new(shared.clone(), config.clone(), mode, EngineIo { from_rt, live: live_tx, live_midi: live_midi_tx }, rate, identity);
        let engine_stop = Arc::new(AtomicBool::new(false));
        let thread_stop = engine_stop.clone();
        std::thread::Builder::new().name("farwire-net".into()).spawn(move || engine.run(thread_stop)).ok()?;

        let stop = Arc::new(AtomicBool::new(false));
        let (s, c, thread_stop) = (shared.clone(), config, stop.clone());
        let feature_stop = match std::thread::Builder::new().name("farwire-feature".into()).spawn(move || feature::run_poller(s, c, thread_stop, loader)) {
            Ok(_) => Some(stop),
            Err(_) => {
                nih_plug::nih_error!("farwire: could not start the feature thread");
                None
            }
        };
        Some(Self { rt, feature, shared, engine_stop, feature_stop })
    }

    /// The most samples one block may hold.
    pub fn max_block(&self) -> usize {
        self.rt.max_block()
    }

    /// Runs one block, in place. Audio thread: never allocates or locks.
    /// `gains` is the monitor gain per sample, at least as long as the block.
    /// `midi_in` is the block's incoming MIDI in time order; the plugin's MIDI output
    /// for the block is added to `midi_out` (make it with `new_midi_out`).
    pub fn process(&mut self, channels: &mut [&mut [f32]], info: &BlockInfo, gains: &[f32], midi_in: &[MidiMsg], midi_out: &mut MidiBuf) {
        self.shared.audio_in_peak.fetch_max(peak(channels).to_bits(), Ordering::Relaxed);
        if !midi_in.is_empty() {
            self.shared.midi_in_count.fetch_add(midi_in.len() as u64, Ordering::Relaxed);
        }
        self.rt.process(channels, info, gains, midi_in, midi_out);
        self.feature.process(channels, &self.shared.feature);
        self.shared.audio_out_peak.fetch_max(peak(channels).to_bits(), Ordering::Relaxed);
    }
}

/// The loudest sample in a block, never negative (so its bits order like the values).
fn peak(channels: &[&mut [f32]]) -> f32 {
    channels.iter().flat_map(|c| c.iter()).fold(0.0f32, |m, s| if s.abs() > m { s.abs() } else { m })
}

/// A buffer big enough for one block of the plugin's MIDI output.
pub fn new_midi_out() -> MidiBuf {
    MidiBuf::with_capacity(rt::MIDI_OUT_CAPACITY)
}

impl Drop for Running {
    fn drop(&mut self) {
        self.engine_stop.store(true, Ordering::Relaxed);
        if let Some(stop) = &self.feature_stop {
            stop.store(true, Ordering::Relaxed);
        }
    }
}
