//! farwire: shared DAW channels at a distance.
//!
//! * `crdt`  - signed, owner-attributed session state that converges on every peer
//! * `audio` - live-stream codec, waveform peaks, built-in effects
//! * `peer`  - one producer's replica: records, streams, receives, renders
//! * `room`  - room ids, invite links, short codes, encryption
//! * `net`   - length-prefixed TCP frames, the relay and its short-code directory
pub mod audio;
pub mod crdt;
pub mod net;
pub mod peer;
pub mod room;
