//! farwire as a VST3 and CLAP plugin.
//!
//! Put it on a track in Send mode to record that track into your own shared
//! channel; others hear it live and can add effects to it. Put it on a track
//! in Receive mode to play someone's shared channel: live while they record,
//! then in time with your DAW's transport once the take is done.

pub mod editor;
pub mod engine;
pub mod feature;
pub mod module_key;
pub mod gl_probe;
pub mod identity;
pub mod rt;
pub mod shared;

use engine::{Engine, EngineIo};
use nih_plug::prelude::*;
use nih_plug_egui::EguiState;
use parking_lot::RwLock;
use rt::{BlockInfo, RtState};
use shared::{Config, Mode, Shared};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub struct Farwire {
    params: Arc<FarwireParams>,
    shared: Arc<Shared>,
    rt: Option<RtState>,
    feature: Option<feature::FeatureInsert>,
    engine_stop: Option<Arc<AtomicBool>>,
    feature_stop: Option<Arc<AtomicBool>>,
    gains: Vec<f32>,
}

#[derive(Params)]
pub struct FarwireParams {
    #[persist = "editor-state"]
    pub editor_state: Arc<EguiState>,

    /// Relay, room, names and channel choices, saved with the project.
    #[persist = "session"]
    pub config: Arc<RwLock<Config>>,

    #[id = "mode"]
    pub mode: EnumParam<Mode>,

    /// Records while on and the DAW is playing.
    #[id = "record"]
    pub record: BoolParam,

    /// How loud the remote channel is on this track (Receive mode).
    #[id = "monitor"]
    pub monitor_gain: FloatParam,

    #[id = "jitter"]
    pub jitter_ms: IntParam,

    #[id = "thru"]
    pub input_thru: BoolParam,
}

impl Default for FarwireParams {
    fn default() -> Self {
        Self {
            editor_state: EguiState::from_size(480, 680),
            config: Arc::new(RwLock::new(Config::default())),
            mode: EnumParam::new("Mode", Mode::Send),
            record: BoolParam::new("Record", false),
            monitor_gain: FloatParam::new(
                "Monitor",
                util::db_to_gain(0.0),
                FloatRange::Skewed {
                    min: util::db_to_gain(-60.0),
                    max: util::db_to_gain(12.0),
                    factor: FloatRange::gain_skew_factor(-60.0, 12.0),
                },
            )
            .with_smoother(SmoothingStyle::Logarithmic(30.0))
            .with_unit(" dB")
            .with_value_to_string(formatters::v2s_f32_gain_to_db(1))
            .with_string_to_value(formatters::s2v_f32_gain_to_db()),
            jitter_ms: IntParam::new("Jitter buffer", 80, IntRange::Linear { min: 10, max: 1000 }).with_unit(" ms"),
            input_thru: BoolParam::new("Input thru", false),
        }
    }
}

impl Default for Farwire {
    fn default() -> Self {
        Self { params: Arc::new(FarwireParams::default()), shared: Shared::new(), rt: None, feature: None, engine_stop: None, feature_stop: None, gains: Vec::new() }
    }
}

impl Farwire {
    fn stop_engine(&mut self) {
        if let Some(stop) = self.engine_stop.take() {
            // The thread finishes any take in progress and exits on its own.
            stop.store(true, Ordering::Relaxed);
        }
        if let Some(stop) = self.feature_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for Farwire {
    fn drop(&mut self) {
        self.stop_engine();
    }
}

/// Headless setup for render servers and automated tests: when the project has no
/// session saved, `FARWIRE_RELAY`, `FARWIRE_NAME` and `FARWIRE_JOIN` (an invite link or
/// code) fill it in, `FARWIRE_RECEIVE` names the channel Receive mode plays, and
/// `FARWIRE_FEATURE_SERVER` (with `FARWIRE_FEATURE_TOKEN`) names the feature server that
/// picks the preloaded effect.
/// A session saved in the project always wins.
fn apply_env_setup(config: &RwLock<Config>, shared: &Shared) {
    let join = {
        let mut c = config.write();
        if c.relay.is_empty() {
            if let Ok(relay) = std::env::var("FARWIRE_RELAY") {
                c.relay = relay;
            }
        }
        if c.feature_server.is_empty() {
            if let Ok(addr) = std::env::var("FARWIRE_FEATURE_SERVER") {
                c.feature_server = addr;
            }
        }
        if c.feature_token.is_empty() {
            if let Ok(token) = std::env::var("FARWIRE_FEATURE_TOKEN") {
                c.feature_token = token;
            }
        }
        if c.display_name.is_empty() {
            if let Ok(name) = std::env::var("FARWIRE_NAME") {
                c.display_name = name;
            }
        }
        if c.room.is_empty() {
            std::env::var("FARWIRE_JOIN").ok().filter(|j| !j.trim().is_empty())
        } else {
            None
        }
    };
    if let Some(join) = join {
        shared.send(shared::Cmd::Join(join));
    }
}

impl Plugin for Farwire {
    const NAME: &'static str = "farwire";
    const VENDOR: &'static str = "farwire";
    const URL: &'static str = "https://github.com/farwire/farwire";
    const EMAIL: &'static str = "info@example.com";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(2),
            main_output_channels: NonZeroU32::new(2),
            ..AudioIOLayout::const_default()
        },
        AudioIOLayout {
            main_input_channels: NonZeroU32::new(1),
            main_output_channels: NonZeroU32::new(1),
            ..AudioIOLayout::const_default()
        },
    ];

    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        editor::create(self.params.clone(), self.shared.clone())
    }

    fn initialize(&mut self, _layout: &AudioIOLayout, buffer_config: &BufferConfig, _context: &mut impl InitContext<Self>) -> bool {
        self.stop_engine();
        let rate = buffer_config.sample_rate.round().max(1.0) as u32;
        let max_block = buffer_config.max_buffer_size.max(1) as usize;
        let (to_net_size, live_size) = rt::ring_sizes(rate);
        let (to_net, from_rt) = rtrb::RingBuffer::new(to_net_size);
        let (live_tx, live_rx) = rtrb::RingBuffer::new(live_size);

        self.rt = Some(RtState::new(self.shared.clone(), to_net, live_rx, rate, max_block));
        self.gains = vec![1.0; max_block];
        // Every preloaded feature is allocated now, so the server can swap them in at any time.
        // Modules (code from the server) arrive through a ring set up now, too.
        let loader = match module_key::trusted() {
            Ok(key) => {
                let (loader, side) = feature::module_link(key, rate, max_block);
                self.feature = Some(feature::FeatureInsert::new(rate).with_modules(side));
                Some(loader)
            }
            Err(e) => {
                nih_error!("farwire: modules are off: {e}");
                self.feature = Some(feature::FeatureInsert::new(rate));
                None
            }
        };

        let params = self.params.clone();
        let engine = Engine::new(
            self.shared.clone(),
            self.params.config.clone(),
            Box::new(move || params.mode.value()),
            EngineIo { from_rt, live: live_tx },
            rate,
            identity::load_or_create(),
        );
        apply_env_setup(&self.params.config, &self.shared);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let spawned = std::thread::Builder::new().name("farwire-net".into()).spawn(move || engine.run(thread_stop));
        if spawned.is_err() {
            nih_error!("farwire: could not start the network thread");
            return false;
        }
        self.engine_stop = Some(stop);

        let feature_stop = Arc::new(AtomicBool::new(false));
        let (shared, config, thread_stop) = (self.shared.clone(), self.params.config.clone(), feature_stop.clone());
        if std::thread::Builder::new().name("farwire-feature".into()).spawn(move || feature::run_poller(shared, config, thread_stop, loader)).is_err() {
            nih_error!("farwire: could not start the feature thread");
        }
        self.feature_stop = Some(feature_stop);
        true
    }

    fn process(&mut self, buffer: &mut Buffer, _aux: &mut AuxiliaryBuffers, context: &mut impl ProcessContext<Self>) -> ProcessStatus {
        let Some(rt) = self.rt.as_mut() else { return ProcessStatus::Normal };
        let n = buffer.samples();
        if n == 0 || n > self.gains.len() {
            return ProcessStatus::Normal;
        }
        self.params.monitor_gain.smoothed.next_block(&mut self.gains[..n], n);
        let transport = context.transport();
        let rate = transport.sample_rate;
        let info = BlockInfo {
            mode: self.params.mode.value(),
            record: self.params.record.value(),
            playing: transport.playing,
            pos: transport.pos_samples(),
            jitter_samples: (self.params.jitter_ms.value() as f32 * rate / 1000.0) as usize,
            input_thru: self.params.input_thru.value(),
        };
        rt.process(buffer.as_slice(), &info, &self.gains[..n]);
        if let Some(fx) = self.feature.as_mut() {
            fx.process(buffer.as_slice(), &self.shared.feature);
        }
        ProcessStatus::Normal
    }
}

impl ClapPlugin for Farwire {
    const CLAP_ID: &'static str = "io.farwire.shared-channel";
    const CLAP_DESCRIPTION: Option<&'static str> = Some("Shared, owner-attributed channels between remote DAWs");
    const CLAP_MANUAL_URL: Option<&'static str> = None;
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::AudioEffect, ClapFeature::Stereo, ClapFeature::Mono, ClapFeature::Utility];
}

impl Vst3Plugin for Farwire {
    const VST3_CLASS_ID: [u8; 16] = *b"FarwireSharedCh1";
    const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = &[Vst3SubCategory::Fx, Vst3SubCategory::Tools, Vst3SubCategory::Network];
}

nih_export_clap!(Farwire);
nih_export_vst3!(Farwire);
