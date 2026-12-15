//! farwire addition: keys the host hands to the plugin instead of the window.
//!
//! On Windows, Ableton Live, Cubase, FL Studio and others keep keyboard input in
//! their own message loop and pass it to a VST3 plugin through
//! `IPlugView::onKeyDown`, which nih-plug used to refuse. The window then never sees
//! a keystroke and nothing can be typed. Those keys come here, and go into egui's
//! input at the start of the next frame, but only while a text field has focus, so
//! the space bar still starts the host's transport otherwise.
//!
//! A host that both passes the key and lets the window have it would type twice: a
//! character the window delivers just after the same one came this way is dropped.

use crate::egui::{self, Event, Key, Modifiers};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct KeyBridge {
    /// egui wants the keyboard (a text field has focus); updated every frame.
    pub(crate) wants_keyboard: AtomicBool,
    queue: Mutex<Vec<Event>>,
    recent: Mutex<VecDeque<(Event, Instant)>>,
}

const SAME_KEY_WINDOW: Duration = Duration::from_millis(250);

// VST3 `KeyModifier` bits.
const SHIFT: i16 = 1 << 0;
const ALT: i16 = 1 << 1;
const COMMAND: i16 = 1 << 2; // Ctrl on Windows and Linux, Cmd on macOS
const CONTROL: i16 = 1 << 3; // the Ctrl key on macOS

fn modifiers(bits: i16) -> Modifiers {
    let command = bits & COMMAND != 0;
    Modifiers {
        alt: bits & ALT != 0,
        shift: bits & SHIFT != 0,
        ctrl: if cfg!(target_os = "macos") { bits & CONTROL != 0 } else { command },
        mac_cmd: cfg!(target_os = "macos") && command,
        command,
    }
}

/// VST3 `VirtualKeyCodes` to egui keys.
fn virtual_key(code: i16) -> Option<Key> {
    Some(match code {
        1 => Key::Backspace,
        2 => Key::Tab,
        4 | 19 => Key::Enter,
        6 => Key::Escape,
        7 => Key::Space,
        8 => Key::PageDown,
        9 => Key::End,
        10 => Key::Home,
        11 => Key::ArrowLeft,
        12 => Key::ArrowUp,
        13 => Key::ArrowRight,
        14 => Key::ArrowDown,
        15 => Key::PageUp,
        16 => Key::PageDown,
        21 => Key::Insert,
        22 => Key::Delete,
        _ => return None,
    })
}

fn letter_key(c: char) -> Option<Key> {
    Key::from_name(&c.to_ascii_uppercase().to_string())
}

impl KeyBridge {
    /// A key from the host. True when it was taken.
    pub(crate) fn on_key(&self, character: Option<char>, code: i16, bits: i16, pressed: bool) -> bool {
        if !self.wants_keyboard.load(Ordering::Relaxed) {
            return false;
        }
        let mods = modifiers(bits);
        let key = virtual_key(code).or_else(|| character.and_then(letter_key));
        let mut events = Vec::new();
        if pressed && mods.command {
            match character.map(|c| c.to_ascii_lowercase()) {
                Some('c') => events.push(Event::Copy),
                Some('x') => events.push(Event::Cut),
                Some('v') => {
                    if let Some(text) = read_clipboard() {
                        events.push(Event::Paste(text));
                    }
                }
                _ => {}
            }
        }
        if let Some(key) = key {
            events.push(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: mods });
        }
        if pressed && !mods.command && !(cfg!(target_os = "macos") && mods.ctrl) {
            if let Some(c) = character.filter(|c| !c.is_control()) {
                events.push(Event::Text(c.to_string()));
            }
        }
        if events.is_empty() {
            return false;
        }
        self.queue.lock().extend(events);
        true
    }

    /// At the start of a frame: drops what the window delivered that already came
    /// from the host, then adds what came from the host.
    pub(crate) fn feed(&self, ctx: &egui::Context) {
        let queued = std::mem::take(&mut *self.queue.lock());
        let mut recent = self.recent.lock();
        let now = Instant::now();
        while recent.front().map_or(false, |(_, t)| now.duration_since(*t) > SAME_KEY_WINDOW) {
            recent.pop_front();
        }
        ctx.input_mut(|i| {
            if !recent.is_empty() {
                i.events.retain(|e| {
                    let dup = recent.iter().position(|(r, _)| same(r, e));
                    if let Some(k) = dup {
                        recent.remove(k);
                    }
                    dup.is_none()
                });
            }
            for e in &queued {
                if matches!(e, Event::Text(_) | Event::Key { .. }) {
                    recent.push_back((e.clone(), now));
                }
            }
            i.events.extend(queued);
        });
    }

    pub(crate) fn after_frame(&self, ctx: &egui::Context) {
        self.wants_keyboard.store(ctx.wants_keyboard_input(), Ordering::Relaxed);
    }
}

fn same(a: &Event, b: &Event) -> bool {
    match (a, b) {
        (Event::Text(x), Event::Text(y)) => x == y,
        (Event::Key { key: k1, pressed: p1, .. }, Event::Key { key: k2, pressed: p2, .. }) => k1 == k2 && p1 == p2,
        _ => false,
    }
}

fn read_clipboard() -> Option<String> {
    use copypasta::{ClipboardContext, ClipboardProvider};
    ClipboardContext::new().ok()?.get_contents().ok()
}
