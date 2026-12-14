//! The plugin window: connection, mode, channel picker, takes, and the
//! shared effect chain with who added what.

use crate::shared::{Cmd, Mode, Shared};
use crate::FarwireParams;
use farwire::crdt::{FxKind, OpId};
use nih_plug::prelude::*;
use nih_plug_egui::egui::{self, Color32, RichText};
use nih_plug_egui::{create_egui_editor_with_srgb, widgets};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Ui {
    params: Arc<FarwireParams>,
    shared: Arc<Shared>,
    relay: String,
    new_room: String,
    join_input: String,
    name: String,
    channel_name: String,
    /// Values being dragged locally, shown instead of the (slightly older) shared value.
    local: HashMap<(OpId, String), (f32, Instant)>,
    print_gain: Option<(f32, Instant)>,
    /// The saved relay and name as last shown, so the boxes follow changes made elsewhere
    /// (joining with a link sets the relay) without fighting what's being typed.
    seen_relay: String,
    seen_name: String,
    feature_server: String,
    feature_token: String,
}

const GREEN: Color32 = Color32::from_rgb(90, 200, 120);
const AMBER: Color32 = Color32::from_rgb(230, 170, 60);
const RED: Color32 = Color32::from_rgb(230, 80, 80);

pub fn create(params: Arc<FarwireParams>, shared: Arc<Shared>) -> Option<Box<dyn Editor>> {
    let srgb = match crate::gl_probe::probe() {
        crate::gl_probe::GlSupport::Srgb => true,
        crate::gl_probe::GlSupport::NoSrgb => {
            nih_log!("farwire: no sRGB OpenGL framebuffer on this display; opening the window without it");
            false
        }
        crate::gl_probe::GlSupport::Unavailable => {
            // Better the DAW's own parameter panel than a crash.
            nih_log!("farwire: no usable OpenGL on this display; not opening a custom window");
            return None;
        }
    };
    let state = Ui {
        params: params.clone(),
        shared,
        relay: String::new(),
        new_room: String::new(),
        join_input: String::new(),
        name: String::new(),
        channel_name: String::new(),
        local: HashMap::new(),
        print_gain: None,
        seen_relay: String::new(),
        seen_name: String::new(),
        feature_server: String::new(),
        feature_token: String::new(),
    };
    create_egui_editor_with_srgb(
        params.editor_state.clone(),
        state,
        srgb,
        |_ctx, ui| {
            let mut c = ui.params.config.write();
            // Start from the computer's user name, so nobody is nameless if typing doesn't work.
            if c.display_name.trim().is_empty() {
                if let Some(user) = std::env::var("USERNAME").ok().or_else(|| std::env::var("USER").ok()).filter(|u| !u.trim().is_empty()) {
                    c.display_name = user;
                }
            }
            ui.relay = c.relay.clone();
            ui.seen_relay = c.relay.clone();
            ui.new_room = c.room_name.clone();
            ui.name = c.display_name.clone();
            ui.seen_name = c.display_name.clone();
            ui.channel_name = c.channel_name.clone();
            ui.feature_server = c.feature_server.clone();
            ui.feature_token = c.feature_token.clone();
        },
        |ctx, setter, ui| {
            ctx.request_repaint_after(Duration::from_millis(50));
            egui::CentralPanel::default().show(ctx, |pane| {
                egui::ScrollArea::vertical().show(pane, |pane| draw(pane, setter, ui));
            });
        },
    )
}

fn draw(ui: &mut egui::Ui, setter: &ParamSetter, st: &mut Ui) {
    let snap = st.shared.snapshot.lock().clone();
    let params = st.params.clone();
    {
        let c = params.config.read();
        if c.relay != st.seen_relay {
            st.relay = c.relay.clone();
            st.seen_relay = c.relay.clone();
        }
        if c.display_name != st.seen_name {
            st.name = c.display_name.clone();
            st.seen_name = c.display_name.clone();
        }
    }

    let messages = st.shared.messages.lock().clone();
    draw_ticker(ui, &messages);
    ui.heading("farwire");
    ui.label(RichText::new(format!("You are {}", snap.me)).weak());
    ui.add_space(4.0);

    // ---- session: like a meeting app ----
    egui::Grid::new("you").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
        ui.label("Relay");
        ui.horizontal(|ui| {
            if ui.add(egui::TextEdit::singleline(&mut st.relay).hint_text("host:7447").desired_width(200.0)).changed() {
                st.seen_relay = st.relay.trim().to_string();
                params.config.write().relay = st.seen_relay.clone();
            }
            if ui.small_button("Paste").on_hover_text("Paste the relay address from the clipboard").clicked() {
                if let Some(text) = read_clipboard() {
                    st.relay = text.trim().to_string();
                    st.seen_relay = st.relay.clone();
                    params.config.write().relay = st.relay.clone();
                }
            }
        });
        ui.end_row();
        ui.label("Your name");
        if ui.add(egui::TextEdit::singleline(&mut st.name).hint_text("shown on your takes").desired_width(200.0)).changed() {
            st.seen_name = st.name.trim().to_string();
            params.config.write().display_name = st.seen_name.clone();
        }
        ui.end_row();
        ui.label("Feature server");
        if ui
            .add(egui::TextEdit::singleline(&mut st.feature_server).hint_text("host:7450 or https://host (optional)").desired_width(200.0))
            .on_hover_text("A farwire feature server picks which preloaded effect (e.g. reverb) runs on this track, and can swap it at any time")
            .changed()
        {
            params.config.write().feature_server = st.feature_server.trim().to_string();
        }
        ui.end_row();
        ui.label("Feature token");
        if ui
            .add(egui::TextEdit::singleline(&mut st.feature_token).password(true).hint_text("only if the server needs one").desired_width(200.0))
            .on_hover_text("The token the feature server's owner gave you, if it requires one to read")
            .changed()
        {
            params.config.write().feature_token = st.feature_token.trim().to_string();
        }
        ui.end_row();
    });
    {
        let status = st.shared.feature_status.lock().clone();
        if !status.is_empty() {
            let kind = st.shared.feature.kind();
            let color = if kind == farwire::feature::FeatureKind::None { Color32::GRAY } else { GREEN };
            ui.horizontal(|ui| {
                status_dot(ui, color);
                ui.label(RichText::new(format!("Feature: {status}")).weak());
            });
        }
    }
    let save_identity = |st: &Ui| {
        let mut c = st.params.config.write();
        c.relay = st.relay.trim().to_string();
        c.display_name = st.name.trim().to_string();
    };
    ui.add_space(4.0);

    match snap.room.clone() {
        None => {
            ui.group(|ui| {
                ui.label(RichText::new("Start a session").strong());
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut st.new_room).hint_text("session name").desired_width(220.0));
                    if ui.button("Start").clicked() {
                        save_identity(st);
                        st.shared.send(Cmd::CreateRoom(st.new_room.trim().to_string()));
                    }
                });
                ui.label(RichText::new("You'll get an invite link and a short code to send.").weak());
            });
            ui.group(|ui| {
                ui.label(RichText::new("Join a session").strong());
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut st.join_input).hint_text("a link, or a code like 482-913-0571").desired_width(220.0));
                    if ui.button("Join").clicked() {
                        save_identity(st);
                        st.shared.send(Cmd::Join(st.join_input.trim().to_string()));
                    }
                });
                if ui.button("Paste invite and join").on_hover_text("Copy the invite link or code first, then click here").clicked() {
                    match read_clipboard() {
                        Some(text) if !text.trim().is_empty() => {
                            st.join_input = text.trim().to_string();
                            save_identity(st);
                            st.shared.send(Cmd::Join(st.join_input.clone()));
                        }
                        _ => {}
                    }
                }
                ui.label(RichText::new("A link lets you straight in. A code asks the host first.").weak());
            });
            ui.label(RichText::new(&snap.status).weak());
        }
        Some(room) => {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&room.name).strong());
                    ui.label(RichText::new(format!("· {}", room.short_id)).weak());
                    let color = if room.is_member && snap.connected { GREEN } else if snap.connected { AMBER } else { RED };
                    status_dot(ui, color);
                    ui.label(&room.status);
                });
                if let Some(link) = &room.invite_link {
                    ui.horizontal(|ui| {
                        ui.label("Invite link");
                        let short = if link.len() > 44 { format!("{}…", &link[..44]) } else { link.clone() };
                        ui.label(RichText::new(short).monospace().weak());
                        if ui.small_button("Copy").on_hover_text("Anyone with this link joins without asking").clicked() {
                            ui.ctx().copy_text(link.clone());
                        }
                    });
                }
                if let Some(code) = &room.code {
                    ui.horizontal(|ui| {
                        ui.label("Code");
                        ui.label(RichText::new(code).monospace().strong());
                        if room.is_host && ui.small_button("Copy").on_hover_text("Copies a short link with the code; people joining with it wait for you to let them in").clicked() {
                            ui.ctx().copy_text(format!("farwire://{}/c/{code}", st.relay.trim()));
                        }
                    });
                }
                for (actor, name) in &room.knocks {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("{name} is waiting to join")).color(AMBER));
                        if ui.button("Let in").clicked() {
                            st.shared.send(Cmd::Admit(*actor));
                        }
                        if ui.small_button("Deny").clicked() {
                            st.shared.send(Cmd::Deny(*actor));
                        }
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("In the session:");
                    for m in &room.members {
                        let label = if m.is_me { format!("{} (you, {})", m.name, m.via) } else { format!("{} ({})", m.name, m.via) };
                        ui.label(label);
                        if room.is_host && !m.is_me && ui.small_button("Remove").clicked() {
                            st.shared.send(Cmd::RemoveMember(m.actor));
                        }
                    }
                });
                if !room.removed.is_empty() {
                    ui.label(RichText::new(format!("Removed: {}", room.removed.join(", "))).weak());
                }
                ui.horizontal(|ui| {
                    if ui.button(if snap.connected { "Reconnect" } else { "Retry now" }).clicked() {
                        save_identity(st);
                        st.shared.send(Cmd::Reconnect);
                    }
                    if ui.button("Leave session").clicked() {
                        st.shared.send(Cmd::Leave);
                    }
                    ui.label(RichText::new(&snap.status).weak());
                });
            });
            if !room.is_member {
                return;
            }
        }
    }
    if snap.room.is_none() {
        return;
    }
    ui.separator();

    // ---- mode ----
    let mode = params.mode.value();
    ui.horizontal(|ui| {
        ui.label("Mode");
        for (m, label) in [(Mode::Send, "Send: record into my channel"), (Mode::Receive, "Receive: play a shared channel")] {
            if ui.selectable_label(mode == m, label).clicked() && mode != m {
                setter.begin_set_parameter(&params.mode);
                setter.set_parameter(&params.mode, m);
                setter.end_set_parameter(&params.mode);
            }
        }
    });
    ui.add_space(4.0);

    match mode {
        Mode::Send => draw_send(ui, setter, st, &snap),
        Mode::Receive => draw_receive(ui, setter, st, &snap),
    }

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("Monitor level");
        ui.add(widgets::ParamSlider::for_param(&params.monitor_gain, setter));
    });
    ui.separator();

    // ---- focus channel: takes, waveform, shared effects ----
    let Some(focus) = snap.focus.clone() else {
        ui.label(RichText::new(match mode {
            Mode::Send => "Your channel appears here once you record or connect.",
            Mode::Receive => "Pick a channel to play.",
        })
        .weak());
        return;
    };
    ui.label(RichText::new(format!("{} — owned by {}", focus.name, focus.owner)).strong());
    waveform(ui, &snap.peaks, focus.live);
    if snap.takes.is_empty() {
        ui.label(RichText::new("No takes yet").weak());
    }
    for t in snap.takes.iter().rev().take(6) {
        let state = if t.live {
            RichText::new("recording live").color(RED)
        } else if t.lossless {
            RichText::new("lossless").color(GREEN)
        } else {
            RichText::new("live copy, lossless on the way").color(AMBER)
        };
        ui.horizontal(|ui| {
            ui.label(format!("{} · at {:.2}s · {:.2}s long ·", t.author, t.start_secs, t.len_secs));
            ui.label(state);
        });
    }
    ui.separator();

    ui.label(RichText::new("Shared effects (everyone hears these)").strong());
    let mut print_db = match st.print_gain {
        Some((v, at)) if at.elapsed() < Duration::from_millis(600) => v,
        _ => snap.print_gain_db,
    };
    ui.horizontal(|ui| {
        ui.label("Channel level");
        if ui.add(egui::Slider::new(&mut print_db, -60.0..=12.0).suffix(" dB")).changed() {
            st.print_gain = Some((print_db, Instant::now()));
            st.shared.send(Cmd::SetPrintGain(print_db));
        }
    });
    for fx in &snap.fx {
        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(fx_name(fx.kind)).strong());
                ui.label(RichText::new(format!("added by {}", fx.author)).weak());
                if fx.can_remove && ui.small_button("Remove").clicked() {
                    st.shared.send(Cmd::RemoveFx(fx.id));
                }
            });
            for (param, shared_value) in &fx.params {
                let key = (fx.id, param.clone());
                let mut v = match st.local.get(&key) {
                    Some((v, at)) if at.elapsed() < Duration::from_millis(600) => *v,
                    _ => *shared_value,
                };
                let slider = match param.as_str() {
                    "cutoff_hz" => egui::Slider::new(&mut v, 20.0..=20_000.0).logarithmic(true).suffix(" Hz"),
                    "db" => egui::Slider::new(&mut v, -30.0..=30.0).suffix(" dB"),
                    _ => egui::Slider::new(&mut v, -100.0..=100.0),
                };
                if ui.add(slider).changed() {
                    st.local.insert(key, (v, Instant::now()));
                    st.shared.send(Cmd::SetFxParam { fx: fx.id, param: param.clone(), value: v });
                }
            }
        });
    }
    ui.horizontal(|ui| {
        ui.label("Add");
        for kind in [FxKind::LowPass, FxKind::HighPass, FxKind::Gain] {
            if ui.button(fx_name(kind)).clicked() {
                st.shared.send(Cmd::AddFx(kind));
            }
        }
    });
    st.local.retain(|_, (_, at)| at.elapsed() < Duration::from_secs(2));
}

fn draw_send(ui: &mut egui::Ui, setter: &ParamSetter, st: &mut Ui, snap: &crate::shared::Snapshot) {
    let params = &st.params;
    ui.horizontal(|ui| {
        ui.label("Channel name");
        let edit = ui.add(egui::TextEdit::singleline(&mut st.channel_name).hint_text("e.g. Mike: vocals"));
        if edit.lost_focus() {
            st.shared.send(Cmd::RenameOwn(st.channel_name.trim().to_string()));
        }
        if ui.small_button("New channel").on_hover_text("Record future takes into a fresh channel").clicked() {
            st.shared.send(Cmd::NewOwnChannel);
        }
    });
    let armed = params.record.value();
    let recording = st.shared.recording.load(Ordering::Relaxed);
    ui.horizontal(|ui| {
        let label = if armed { RichText::new("Record armed").color(RED).strong() } else { RichText::new("Arm record") };
        if ui.add(egui::Button::new(label).min_size(egui::vec2(140.0, 28.0))).clicked() {
            setter.begin_set_parameter(&params.record);
            setter.set_parameter(&params.record, !armed);
            setter.end_set_parameter(&params.record);
        }
        if recording {
            ui.label(RichText::new("recording, others hear it live").color(RED));
        } else if armed {
            ui.label("starts when the DAW plays");
        }
    });
    if !snap.record_status.is_empty() {
        ui.label(RichText::new(&snap.record_status).weak());
    }
    let dropped = st.shared.dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        ui.label(RichText::new(format!("{dropped} audio blocks dropped (network thread fell behind)")).color(AMBER));
    }
}

fn draw_receive(ui: &mut egui::Ui, setter: &ParamSetter, st: &mut Ui, snap: &crate::shared::Snapshot) {
    let params = st.params.clone();
    let selected = params.config.read().receive_in_room();
    let current = snap
        .channels
        .iter()
        .find(|c| Some(c.id) == selected)
        .map(|c| channel_label(c))
        .unwrap_or_else(|| "choose a channel".into());
    ui.horizontal(|ui| {
        ui.label("Channel");
        egui::ComboBox::from_id_salt("receive-channel").width(260.0).selected_text(current).show_ui(ui, |ui| {
            if snap.channels.is_empty() {
                ui.label("No channels in this room yet");
            }
            for c in &snap.channels {
                if ui.selectable_label(Some(c.id) == selected, channel_label(c)).clicked() {
                    let mut cfg = params.config.write();
                    cfg.receive_channel = Some((cfg.room.clone(), c.id));
                }
            }
        });
    });
    ui.horizontal(|ui| {
        ui.label("Jitter buffer");
        ui.add(widgets::ParamSlider::for_param(&params.jitter_ms, setter));
    });
    let thru = params.input_thru.value();
    if ui.checkbox(&mut thru.clone(), "Keep this track's own input too").clicked() {
        setter.begin_set_parameter(&params.input_thru);
        setter.set_parameter(&params.input_thru, !thru);
        setter.end_set_parameter(&params.input_thru);
    }
    let live = st.shared.live_active.load(Ordering::Relaxed);
    if live {
        ui.horizontal(|ui| {
            status_dot(ui, RED);
            ui.label(RichText::new("Hearing the take live").color(RED));
        });
    } else {
        ui.label(RichText::new("Finished takes play in time with the DAW transport").weak());
    }
    let underruns = st.shared.underruns.load(Ordering::Relaxed);
    if underruns > 0 {
        ui.label(RichText::new(format!("{underruns} live dropouts; raise the jitter buffer if this keeps climbing")).color(AMBER));
    }
}

fn channel_label(c: &crate::shared::ChannelView) -> String {
    let mut s = format!("{} — {}", c.name, if c.mine { "you".to_string() } else { c.owner.clone() });
    if c.live {
        s.push_str(" · live");
    }
    s
}

/// Reads text from the system clipboard. Clicking a button works even in DAWs that
/// keep the keyboard to themselves, so pasting never depends on typing.
fn read_clipboard() -> Option<String> {
    use copypasta::ClipboardProvider;
    copypasta::ClipboardContext::new().ok()?.get_contents().ok()
}

/// A filled status circle. Drawn rather than typed: the window's font has no "●".
/// Banner scroll speed, in points per second.
const TICKER_SPEED: f32 = 60.0;
const TICKER_SEPARATOR: &str = "     •     ";

/// The feature server's messages, scrolling right to left like a news ticker.
fn draw_ticker(ui: &mut egui::Ui, messages: &[String]) {
    if messages.is_empty() {
        return;
    }
    let text = format!("{}{TICKER_SEPARATOR}", messages.join(TICKER_SEPARATOR));
    let color = Color32::from_rgb(240, 240, 240);
    let galley = ui.painter().layout_no_wrap(text, egui::FontId::proportional(13.0), color);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), galley.size().y + 8.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 3.0, Color32::from_rgb(38, 58, 92));
    let width = galley.size().x.max(1.0);
    let offset = (ui.input(|i| i.time) as f32 * TICKER_SPEED) % width;
    // Draw the strip as many times as it takes to fill the bar, so it wraps without a gap.
    let mut x = rect.left() - offset;
    while x < rect.right() {
        painter.galley(egui::pos2(x, rect.top() + 4.0), galley.clone(), color);
        x += width;
    }
    ui.ctx().request_repaint_after(Duration::from_millis(16));
    ui.add_space(4.0);
}

fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

fn fx_name(kind: FxKind) -> &'static str {
    match kind {
        FxKind::LowPass => "Low-pass",
        FxKind::HighPass => "High-pass",
        FxKind::Gain => "Gain",
    }
}

fn waveform(ui: &mut egui::Ui, peaks: &[f32], live: bool) {
    let size = egui::vec2(ui.available_width().max(100.0), 56.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::from_gray(28));
    if peaks.is_empty() {
        return;
    }
    let color = if live { RED } else { Color32::from_rgb(110, 170, 255) };
    let mid = rect.center().y;
    let step = rect.width() / peaks.len() as f32;
    for (i, p) in peaks.iter().enumerate() {
        let x = rect.left() + (i as f32 + 0.5) * step;
        let h = (p.min(1.0) * rect.height() * 0.5).max(0.5);
        painter.line_segment([egui::pos2(x, mid - h), egui::pos2(x, mid + h)], egui::Stroke::new(step.max(1.0), color));
    }
}
