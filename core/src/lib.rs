//! farwire: shared DAW channels at a distance.
//!
//! * `crdt`  - signed, owner-attributed session state that converges on every peer
//! * `audio` - live-stream codec, waveform peaks, built-in effects
//! * `midi`  - MIDI events on MIDI channels, and releasing held notes
//! * `peer`  - one producer's replica: records, streams, receives, renders
//! * `room`  - room ids, invite links, short codes, encryption
//! * `net`   - length-prefixed TCP frames, the relay and its short-code directory
//! * `feature` - remote selection of preloaded effects (the feature server and its client)
//! * `reverb`  - the preloaded reverb
//! * `module`  - signed WebAssembly modules: plugin code that changes in place
pub mod audio;
pub mod crdt;
pub mod feature;
pub mod midi;
pub mod module;
pub mod net;
pub mod peer;
pub mod public;
pub mod reverb;
pub mod room;
pub mod tls;
pub mod update;
pub mod ws;
