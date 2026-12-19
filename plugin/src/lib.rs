//! farwire as a VST3 and CLAP plugin.
//!
//! Put it on a track in Send mode to record that track into your own shared
//! channel; others hear it live and can add effects to it. Put it on a track
//! in Receive mode to play someone's shared channel: live while they record,
//! then in time with your DAW's transport once the take is done.
//!
//! Send MIDI and Receive MIDI do the same for MIDI: what you play into the plugin
//! comes out of the plugin on someone else's track, to play their instrument.

pub mod devenv;
pub mod devserver;
pub mod editor;
pub mod engine;
pub mod feature;
pub mod module_key;
pub mod gl_probe;
pub mod host;
pub mod identity;
pub mod liveplay;
pub mod rt;
pub mod settings;
pub mod shared;
pub mod synth;
pub mod update;

use nih_plug::midi::MidiResult;
use nih_plug::prelude::*;
use nih_plug_egui::EguiState;
use parking_lot::RwLock;
use rt::BlockInfo;
use shared::{Config, MidiBuf, MidiMsg, Mode, Shared};
use std::sync::Arc;

pub struct Farwire {
    params: Arc<FarwireParams>,
    shared: Arc<Shared>,
    /// The audio-thread state and the threads behind it; see `host.rs`.
    running: Option<host::Running>,
    gains: Vec<f32>,
    midi_in: Vec<MidiMsg>,
    midi_out: MidiBuf,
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

    /// Receive MIDI: play the notes on farwire's own synth too, so you hear them on this
    /// track even when the DAW doesn't route farwire's MIDI out to an instrument.
    #[id = "synth"]
    pub preview_synth: BoolParam,
}

impl Default for FarwireParams {
    fn default() -> Self {
        Self {
            editor_state: EguiState::from_size(520, 780),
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
            preview_synth: BoolParam::new("Built-in synth", true),
        }
    }
}

impl Default for Farwire {
    fn default() -> Self {
        Self {
            params: Arc::new(FarwireParams::default()),
            shared: Shared::new(),
            running: None,
            gains: Vec::new(),
            midi_in: Vec::with_capacity(rt::MIDI_OUT_CAPACITY),
            midi_out: host::new_midi_out(),
        }
    }
}

/// Headless setup for render servers and automated tests: when the project has no
/// session saved, `FARWIRE_RELAY`, `FARWIRE_NAME` and `FARWIRE_JOIN` (an invite link or
/// code) fill it in, `FARWIRE_RECEIVE` names the channel Receive mode plays, and
/// `FARWIRE_FEATURE_SERVER` (with `FARWIRE_FEATURE_TOKEN`) names the feature server that
/// picks the preloaded effect.
/// A session saved in the project always wins.
/// Returns true when it sent the instance to join a session.
fn apply_env_setup(config: &RwLock<Config>, shared: &Shared) -> bool {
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
    let joining = join.is_some();
    if let Some(join) = join {
        shared.send(shared::Cmd::Join(join));
    }
    joining
}

impl Plugin for Farwire {
    const NAME: &'static str = "farwire";
    const VENDOR: &'static str = "farwire";
    const URL: &'static str = "https://github.com/farwire/farwire";
    const EMAIL: &'static str = "info@example.com";
    const VERSION: &'static str = update::VERSION;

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

    // Controllers (sustain, mod wheel) and pitch bend travel too, not only notes.
    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::MidiCCs;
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
        // Dropping the old instance stops its threads; the network thread finishes any take in progress.
        self.running = None;
        let rate = buffer_config.sample_rate.round().max(1.0) as u32;
        let max_block = buffer_config.max_buffer_size.max(1) as usize;
        self.gains = vec![1.0; max_block];
        let joining = apply_env_setup(&self.params.config, &self.shared);
        let params = self.params.clone();
        self.running = host::Running::start(
            self.shared.clone(),
            self.params.config.clone(),
            Box::new(move || params.mode.value()),
            identity::load_or_create(),
            rate,
            max_block,
        );
        if self.running.is_none() {
            nih_error!("farwire: could not start the network thread");
            return false;
        }
        if let Some(dev) = devenv::get() {
            let params = self.params.clone();
            dev.register(&self.shared, &self.params.config, joining, Box::new(move || params.mode.value()));
        }
        true
    }

    fn process(&mut self, buffer: &mut Buffer, _aux: &mut AuxiliaryBuffers, context: &mut impl ProcessContext<Self>) -> ProcessStatus {
        let Some(running) = self.running.as_mut() else { return ProcessStatus::Normal };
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
            preview: self.params.preview_synth.value(),
        };
        self.midi_in.clear();
        while let Some(event) = context.next_event() {
            let time = event.timing().min(n as u32 - 1);
            if let Some(MidiResult::Basic(data)) = event.as_midi() {
                if self.midi_in.len() < self.midi_in.capacity() {
                    self.midi_in.push(MidiMsg { time, data });
                }
            }
        }
        self.midi_out.clear();
        running.process(buffer.as_slice(), &info, &self.gains[..n], &self.midi_in, &mut self.midi_out);
        for m in self.midi_out.as_slice() {
            if let Ok(event) = NoteEvent::from_midi(m.time.min(n as u32 - 1), &m.data) {
                context.send_event(event);
            }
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
