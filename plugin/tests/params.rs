//! What DAWs see of farwire's parameters. They save and automate a parameter as a
//! value from 0 to 1, so these values must not move between versions.

use farwire_plugin::shared::Mode;
use nih_plug::prelude::*;

#[test]
fn send_and_receive_keep_their_saved_values() {
    let mode = EnumParam::new("Mode", Mode::Send);
    // As saved by versions with only Send and Receive.
    assert_eq!(mode.preview_plain(0.0), Mode::Send);
    assert_eq!(mode.preview_plain(1.0), Mode::Receive);
    assert_eq!(mode.preview_normalized(Mode::Send), 0.0);
    assert_eq!(mode.preview_normalized(Mode::Receive), 1.0);
    // The MIDI modes sit between them.
    assert_eq!(mode.preview_plain(1.0 / 3.0), Mode::SendMidi);
    assert_eq!(mode.preview_plain(2.0 / 3.0), Mode::ReceiveMidi);
}
