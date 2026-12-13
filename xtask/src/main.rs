//! `cargo xtask bundle farwire-plugin --release` builds target/bundled/farwire.vst3 and farwire.clap.
//! On macOS, `cargo xtask bundle-universal farwire-plugin --release` builds for Intel and Apple Silicon.
fn main() -> nih_plug_xtask::Result<()> {
    nih_plug_xtask::main()
}
