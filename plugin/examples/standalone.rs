//! farwire without a DAW: the plugin's window and engine in a program of their own.
//!
//!     cargo run --release -p farwire-plugin --features standalone --example standalone -- --backend dummy
//!
//! `--backend dummy` needs no audio device; see `--help` for JACK, ALSA, CoreAudio or WASAPI.
fn main() {
    nih_plug::wrapper::standalone::nih_export_standalone::<farwire_plugin::Farwire>();
}
