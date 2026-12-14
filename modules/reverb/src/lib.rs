//! The reverb as a farwire module (module ABI 1).
//!
//! A module is WebAssembly that imports nothing and exports:
//!
//! | export | what it does |
//! |---|---|
//! | `memory` | its linear memory |
//! | `fx_abi_version() -> i32` | 1 |
//! | `fx_init(sample_rate: f32, max_block: i32) -> i32` | allocate everything; 0 on success |
//! | `fx_buffer(channel: i32) -> i32` | address of channel 0 or 1's buffer, `max_block` f32s |
//! | `fx_set_param(id: i32, value: f32)` | 0 mix, 1 room, 2 damp, 3 width, all 0..1 |
//! | `fx_process(frames: i32)` | process both buffers in place |
//!
//! The host writes the track's audio into the buffers, calls `fx_process`, and
//! reads the result back. `fx_process` must not allocate: everything is set up
//! in `fx_init`.

// The same reverb the plugin has built in, so the two can be compared directly.
#[path = "../../../core/src/reverb.rs"]
#[allow(dead_code)]
mod reverb;

use reverb::{Reverb, ReverbParams};

/// Freeverb's customary wet scale, as in the plugin's built-in insert.
const WET_SCALE: f32 = 3.0;

struct State {
    reverb: Reverb,
    params: ReverbParams,
    mix: f32,
    buffers: [Vec<f32>; 2],
}

static mut STATE: Option<State> = None;

#[allow(static_mut_refs)]
fn state() -> Option<&'static mut State> {
    // SAFETY: WebAssembly modules are single-threaded and the host never re-enters.
    unsafe { STATE.as_mut() }
}

#[no_mangle]
pub extern "C" fn fx_abi_version() -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn fx_init(sample_rate: f32, max_block: i32) -> i32 {
    if !(sample_rate > 0.0) || max_block <= 0 {
        return 1;
    }
    let n = max_block as usize;
    let s = State {
        reverb: Reverb::new(sample_rate as u32),
        params: ReverbParams::default(),
        mix: 0.3,
        buffers: [vec![0.0; n], vec![0.0; n]],
    };
    // SAFETY: see `state()`.
    unsafe { STATE = Some(s) };
    0
}

#[no_mangle]
pub extern "C" fn fx_buffer(channel: i32) -> i32 {
    match state() {
        Some(s) if (0..2).contains(&channel) => s.buffers[channel as usize].as_mut_ptr() as i32,
        _ => 0,
    }
}

#[no_mangle]
pub extern "C" fn fx_set_param(id: i32, value: f32) {
    let Some(s) = state() else { return };
    let v = if value.is_finite() { value.clamp(0.0, 1.0) } else { 0.0 };
    match id {
        0 => s.mix = v,
        1 => s.params.room = v,
        2 => s.params.damp = v,
        3 => s.params.width = v,
        _ => return,
    }
    let p = s.params;
    s.reverb.set_params(p);
}

#[no_mangle]
pub extern "C" fn fx_process(frames: i32) {
    let Some(s) = state() else { return };
    let n = (frames.max(0) as usize).min(s.buffers[0].len());
    let g = s.mix * WET_SCALE;
    let [l, r] = &mut s.buffers;
    for i in 0..n {
        let (wl, wr) = s.reverb.tick(l[i], r[i]);
        l[i] += wl * g;
        r[i] += wr * g;
    }
}
