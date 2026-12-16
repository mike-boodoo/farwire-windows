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
    /// The public relay box, and what saving it said.
    public_relay: String,
    public_note: String,
    /// The Browse section's search box, and whether it has searched since the window opened.
    browse_query: String,
    browsed: bool,
    /// Listen was clicked while in a session: (the listen link, the session's name), waiting for a yes.
    pending_listen: Option<(String, String)>,
    /// The profile boxes, and what saving said.
    profile_name: String,
    profile_bio: String,
    profile_show: bool,
    profile_note: String,
}

const GREEN: Color32 = Color32::from_rgb(90, 200, 120);
const AMBER: Color32 = Color32::from_rgb(230, 170, 60);
const RED: Color32 = Color32::from_rgb(230, 80, 80);
const BLUE: Color32 = Color32::from_rgb(120, 170, 240);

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
    crate::update::start();
    crate::public::start_profile();
    let profile = crate::settings::load();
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
        public_relay: crate::settings::public_relay().unwrap_or_default(),
        public_note: String::new(),
        browse_query: String::new(),
        browsed: false,
        pending_listen: None,
        profile_name: profile.profile_name.clone(),
        profile_bio: profile.bio.clone(),
        profile_show: profile.show_profile,
        profile_note: String::new(),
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
            if ui.profile_name.trim().is_empty() {
                ui.profile_name = c.display_name.clone();
            }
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
    let update = crate::update::state();
    ui.horizontal(|ui| {
        ui.heading("farwire");
        let version = ui.label(RichText::new(format!("v{}", crate::update::VERSION)).weak());
        match &update {
            crate::update::State::UpToDate { latest } => {
                version.on_hover_text(if crate::update::VERSION == latest { "The newest version".to_string() } else { format!("The newest release is v{latest}") });
            }
            crate::update::State::Unknown | crate::update::State::Checking => {
                version.on_hover_text("This build's version");
            }
            _ => {}
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(format!("You are {}", if snap.me.is_empty() { st.name.as_str() } else { snap.me.as_str() })).weak());
        });
    });
    draw_update(ui, &update);
    ui.add_space(4.0);

    let save_identity = |st: &Ui| {
        let mut c = st.params.config.write();
        c.relay = st.relay.trim().to_string();
        c.display_name = st.name.trim().to_string();
    };

    // ---- the meeting: everything about the session at a glance ----
    card(ui, "Meeting", |ui| match snap.room.clone() {
        None => {
            ui.horizontal(|ui| {
                status_dot(ui, if snap.connected { AMBER } else { Color32::GRAY });
                ui.label(RichText::new("Not in a session").strong());
            });
            ui.label(RichText::new(&snap.status).weak());
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut st.new_room).hint_text("session name").desired_width(220.0));
                if ui.button("Start a session").clicked() {
                    save_identity(st);
                    {
                        // No relay yet: the dev environment's (it knows who can join), or the public one.
                        let mut c = st.params.config.write();
                        if c.relay.trim().is_empty() {
                            if let Some(r) = crate::devenv::running().map(|d| d.session_relay()).or_else(crate::settings::public_relay) {
                                c.relay = r;
                            }
                        }
                    }
                    st.shared.send(Cmd::CreateRoom(st.new_room.trim().to_string()));
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut st.join_input).hint_text("invite link, or a code like 482-913-0571").desired_width(220.0));
                if ui.button("Join").clicked() {
                    save_identity(st);
                    st.shared.send(Cmd::Join(st.join_input.trim().to_string()));
                }
                if ui.button("Paste & join").on_hover_text("Copy the invite link or code first, then click here").clicked() {
                    if let Some(text) = read_clipboard().filter(|t| !t.trim().is_empty()) {
                        st.join_input = text.trim().to_string();
                        save_identity(st);
                        st.shared.send(Cmd::Join(st.join_input.clone()));
                    }
                }
            });
            ui.label(RichText::new("A link lets you straight in. A code asks the host first. A listen link from Browse opens a public session to listen to.").weak());
        }
        Some(room) => {
            let color = if room.is_member && snap.connected { GREEN } else if snap.connected { AMBER } else { RED };
            ui.horizontal(|ui| {
                status_dot(ui, color);
                ui.label(RichText::new(if room.name.is_empty() { "Untitled session" } else { room.name.as_str() }).size(18.0).strong());
                ui.label(RichText::new(format!("#{}", room.short_id)).weak().monospace());
            });
            egui::Grid::new("meeting").num_columns(2).spacing([10.0, 5.0]).show(ui, |ui| {
                ui.label(RichText::new("Status").weak());
                ui.label(&room.status);
                ui.end_row();
                ui.label(RichText::new("Relay").weak());
                let relay = st.params.config.read().relay.clone();
                ui.label(RichText::new(format!("{relay}{}", match reach(&relay) {
                    Reach::ThisComputer => " (this computer only)",
                    Reach::Network => " (your network)",
                    Reach::Anywhere => "",
                })).monospace());
                ui.end_row();
                if let Some(link) = &room.invite_link {
                    ui.label(RichText::new("Invite link").weak());
                    ui.horizontal(|ui| {
                        if ui.small_button("Copy").on_hover_text("Anyone with this link joins without asking").clicked() {
                            ui.ctx().copy_text(link.clone());
                        }
                        ui.add(egui::Label::new(RichText::new(link).monospace().size(11.0)).truncate()).on_hover_text(link);
                    });
                    ui.end_row();
                }
                if let Some(code) = &room.code {
                    ui.label(RichText::new("Code").weak());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(code).monospace().strong().size(15.0));
                        if room.is_host && ui.small_button("Copy").on_hover_text("Copies a short link with the code; people joining with it wait for you to let them in").clicked() {
                            ui.ctx().copy_text(farwire::room::code_link(st.params.config.read().relay.trim(), code));
                        }
                    });
                    ui.end_row();
                }
                ui.label(RichText::new(format!("People ({})", room.members.len())).weak());
                ui.vertical(|ui| {
                    for m in &room.members {
                        ui.horizontal(|ui| {
                            status_dot(ui, if m.is_me { GREEN } else { Color32::from_rgb(120, 160, 230) });
                            ui.label(RichText::new(&m.name).strong());
                            ui.label(RichText::new(farwire::crdt::short_id(&m.actor)).monospace().weak())
                                .on_hover_text("This producer's ID; the virtual mixer shows the same one");
                            ui.label(RichText::new(if m.is_me { format!("you · {}", m.via) } else { m.via.to_string() }).weak());
                            if room.is_host && !m.is_me && ui.small_button("Remove").clicked() {
                                st.shared.send(Cmd::RemoveMember(m.actor));
                            }
                        });
                    }
                });
                ui.end_row();
                ui.label(RichText::new("Channels").weak());
                ui.vertical(|ui| {
                    if snap.channels.is_empty() {
                        ui.label(RichText::new("none yet").weak());
                    }
                    for c in &snap.channels {
                        ui.horizontal(|ui| {
                            status_dot(ui, if c.live { RED } else { Color32::GRAY });
                            ui.label(channel_label(c));
                        });
                    }
                });
                ui.end_row();
            });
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
            if !room.removed.is_empty() {
                ui.label(RichText::new(format!("Removed: {}", room.removed.join(", "))).weak());
            }
            draw_public(ui, st, &room);
            let relay = st.params.config.read().relay.clone();
            let dev_session = crate::devenv::running().map_or(false, |d| d.is_local(&relay));
            match reach(&relay) {
                _ if room.viewing => {}
                Reach::ThisComputer => {
                    ui.label(RichText::new(if dev_session {
                        "Only DAWs on this computer can join. To play with someone on another computer, choose who can join under Development environment."
                    } else {
                        "Only DAWs on this computer can join: the relay is on this computer."
                    }).color(AMBER));
                }
                Reach::Network => {
                    ui.label(RichText::new("Computers on your network can join. Someone elsewhere needs a public relay (Development environment, \u{201c}Anyone\u{201d}).").weak());
                }
                Reach::Anywhere => {}
            }
            ui.horizontal(|ui| {
                if ui.button(if snap.connected { "Reconnect" } else { "Retry now" }).clicked() {
                    save_identity(st);
                    st.shared.send(Cmd::Reconnect);
                }
                if ui.button(if room.viewing { "Stop listening" } else { "Leave session" }).clicked() {
                    st.shared.send(Cmd::Leave);
                }
            });
        }
    });

    draw_browse(ui, st, &snap);
    draw_profile(ui, st);

    // ---- the development environment: local relay and the virtual mixer ----
    draw_dev_env(ui, st, &snap);

    egui::CollapsingHeader::new("Connection settings").default_open(false).show(ui, |ui| {
        egui::Grid::new("you").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
            ui.label("Your name");
            if ui.add(egui::TextEdit::singleline(&mut st.name).hint_text("shown on your takes").desired_width(200.0)).changed() {
                st.seen_name = st.name.trim().to_string();
                params.config.write().display_name = st.seen_name.clone();
            }
            ui.end_row();
            ui.label("Relay");
            ui.horizontal(|ui| {
                if ui.add(egui::TextEdit::singleline(&mut st.relay).hint_text("host:7447, tls://host or wss://host").desired_width(200.0)).changed() {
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
            ui.label("Public relay");
            public_relay_box(ui, st);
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
        let status = st.shared.feature_status.lock().clone();
        if !status.is_empty() {
            let kind = st.shared.feature.kind();
            let color = if kind == farwire::feature::FeatureKind::None { Color32::GRAY } else { GREEN };
            ui.horizontal(|ui| {
                status_dot(ui, color);
                ui.label(RichText::new(format!("Feature: {status}")).weak());
            });
        }
    });

    match &snap.room {
        Some(room) if room.is_member || room.viewing => {}
        _ => return,
    }
    ui.separator();
    if snap.room.as_ref().map_or(false, |r| r.viewing) && params.mode.value().is_send() {
        ui.label(
            RichText::new("You're listening to a public session, so there's nothing to send. Choose Receive or Receive MIDI to play its channels.")
                .color(AMBER),
        );
    }

    // ---- mode ----
    let mode = params.mode.value();
    let rows: [(&str, [(Mode, &str); 2]); 2] = [
        ("Audio", [(Mode::Send, "Send: record into my channel"), (Mode::Receive, "Receive: play a shared channel")]),
        ("MIDI", [(Mode::SendMidi, "Send: play into my MIDI channel"), (Mode::ReceiveMidi, "Receive: play a shared MIDI channel")]),
    ];
    for (kind, modes) in rows {
        ui.horizontal(|ui| {
            ui.add_sized([40.0, 18.0], egui::Label::new(kind));
            for (m, label) in modes {
                if ui.selectable_label(mode == m, label).clicked() && mode != m {
                    setter.begin_set_parameter(&params.mode);
                    setter.set_parameter(&params.mode, m);
                    setter.end_set_parameter(&params.mode);
                }
            }
        });
    }
    ui.add_space(4.0);

    if mode.is_send() {
        draw_send(ui, setter, st, &snap, mode);
    } else {
        draw_receive(ui, setter, st, &snap, mode);
    }

    if !mode.is_midi() {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Monitor level");
            ui.add(widgets::ParamSlider::for_param(&params.monitor_gain, setter));
        });
    }
    ui.separator();

    // ---- focus channel: takes, waveform, shared effects ----
    let Some(focus) = snap.focus.clone() else {
        ui.label(RichText::new(match mode {
            Mode::Send => "Your channel appears here once you record or connect.",
            Mode::SendMidi => "Your MIDI channel appears here once you arm Record.",
            Mode::Receive => "Pick a channel to play.",
            Mode::ReceiveMidi => "Pick a MIDI channel to play.",
        })
        .weak());
        return;
    };
    ui.label(RichText::new(format!("{} — owned by {}", focus.name, focus.owner)).strong());
    if focus.midi {
        piano_roll(ui, &snap.notes, focus.live);
    } else {
        waveform(ui, &snap.peaks, focus.live);
    }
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
    if focus.midi {
        // The shared effects are audio effects; a MIDI channel has none.
        return;
    }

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

fn draw_send(ui: &mut egui::Ui, setter: &ParamSetter, st: &mut Ui, snap: &crate::shared::Snapshot, mode: Mode) {
    let midi = mode == Mode::SendMidi;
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
        if recording && midi {
            ui.label(RichText::new("playing live to the session, and recording").color(RED));
        } else if recording {
            ui.label(RichText::new("recording, others hear it live").color(RED));
        } else if armed && !midi {
            ui.label("starts when the DAW plays");
        } else if midi {
            ui.label(RichText::new("arm to play live; the DAW doesn't need to be playing").weak());
        }
    });
    if midi {
        midi_from_daw(ui, st, armed);
    }
    if !snap.record_status.is_empty() {
        ui.label(RichText::new(&snap.record_status).weak());
    }
    let dropped = st.shared.dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        ui.label(RichText::new(format!("{dropped} audio blocks dropped (network thread fell behind)")).color(AMBER));
    }
    midi_dropped(ui, st);
}

/// Send MIDI: whether the DAW passes any notes to farwire at all. Many DAWs give
/// no MIDI to an audio effect, which is the commonest reason nothing reaches the
/// other computer.
fn midi_from_daw(ui: &mut egui::Ui, st: &Ui, armed: bool) {
    let notes = st.shared.midi_from_daw.load(Ordering::Relaxed);
    let last = st.shared.last_note_from_daw.load(Ordering::Relaxed);
    if notes > 0 && last > 0 {
        ui.label(
            RichText::new(format!("MIDI from your DAW: {notes} notes (last {})", note_name((last - 1) as u8))).color(GREEN),
        );
    } else if armed {
        ui.label(
            RichText::new(
                "No MIDI from your DAW yet. Put \"farwire MIDI\" on a MIDI or instrument track, \
                 arm that track and play.",
            )
            .color(AMBER),
        )
        .on_hover_text(
            "Many DAWs give no MIDI to an audio effect. \"farwire MIDI\" is an instrument, \
             so the DAW sends it your keyboard.",
        );
    } else {
        ui.label(RichText::new("No MIDI from your DAW yet").weak());
    }
}

fn midi_dropped(ui: &mut egui::Ui, st: &Ui) {
    let dropped = st.shared.midi_dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        ui.label(RichText::new(format!("{dropped} MIDI messages dropped (too many at once)")).color(AMBER));
    }
}

fn draw_receive(ui: &mut egui::Ui, setter: &ParamSetter, st: &mut Ui, snap: &crate::shared::Snapshot, mode: Mode) {
    let params = st.params.clone();
    let midi = mode == Mode::ReceiveMidi;
    let selected = params.config.read().channel_for(mode);
    let choices: Vec<&crate::shared::ChannelView> = snap.channels.iter().filter(|c| c.midi == midi).collect();
    let current = choices
        .iter()
        .find(|c| Some(c.id) == selected)
        .map(|c| channel_label(c))
        .unwrap_or_else(|| "choose a channel".into());
    ui.horizontal(|ui| {
        ui.label("Channel");
        egui::ComboBox::from_id_salt("receive-channel").width(260.0).selected_text(current).show_ui(ui, |ui| {
            if choices.is_empty() {
                ui.label(if midi { "No MIDI channels in this room yet" } else { "No channels in this room yet" });
            }
            for c in &choices {
                if ui.selectable_label(Some(c.id) == selected, channel_label(c)).clicked() {
                    params.config.write().set_channel_for(mode, Some(c.id));
                }
            }
        });
    });
    ui.horizontal(|ui| {
        ui.label("Jitter buffer");
        ui.add(widgets::ParamSlider::for_param(&params.jitter_ms, setter));
    });
    let thru = params.input_thru.value();
    let thru_label = if midi { "Pass this track's own MIDI through too" } else { "Keep this track's own input too" };
    if ui.checkbox(&mut thru.clone(), thru_label).clicked() {
        setter.begin_set_parameter(&params.input_thru);
        setter.set_parameter(&params.input_thru, !thru);
        setter.end_set_parameter(&params.input_thru);
    }
    let live = if midi { &st.shared.live_midi_active } else { &st.shared.live_active }.load(Ordering::Relaxed);
    if live {
        ui.horizontal(|ui| {
            status_dot(ui, RED);
            ui.label(RichText::new(if midi { "Playing their notes live" } else { "Hearing the take live" }).color(RED));
        });
    } else {
        ui.label(RichText::new("Finished takes play in time with the DAW transport").weak());
    }
    if midi {
        let notes = [st.shared.midi_notes[0].load(Ordering::Relaxed), st.shared.midi_notes[1].load(Ordering::Relaxed)];
        let down: Vec<u8> = (0u8..128).filter(|n| notes[(n / 64) as usize] & (1 << (n % 64)) != 0).collect();
        ui.horizontal(|ui| {
            status_dot(ui, if down.is_empty() { Color32::GRAY } else { GREEN });
            ui.label(if down.is_empty() {
                RichText::new("No keys down").weak()
            } else {
                RichText::new(format!("Playing {}", down.iter().map(|n| note_name(*n)).collect::<Vec<_>>().join(" "))).color(GREEN).strong()
            });
        });
        keyboard(ui, notes);
        let synth = params.preview_synth.value();
        if ui
            .checkbox(&mut synth.clone(), "Hear it on farwire's built-in synth")
            .on_hover_text("Plays the notes into this track's audio. Turn it off once this plugin's MIDI output drives an instrument in your DAW.")
            .clicked()
        {
            setter.begin_set_parameter(&params.preview_synth);
            setter.set_parameter(&params.preview_synth, !synth);
            setter.end_set_parameter(&params.preview_synth);
        }
        ui.label(
            RichText::new(if synth {
                "Or route this plugin's MIDI output to an instrument track (not every DAW can)"
            } else {
                "Route this plugin's MIDI output to an instrument track"
            })
            .weak(),
        );
        midi_dropped(ui, st);
    }
    let underruns = st.shared.underruns.load(Ordering::Relaxed);
    if underruns > 0 {
        ui.label(RichText::new(format!("{underruns} live dropouts; raise the jitter buffer if this keeps climbing")).color(AMBER));
    }
}

fn note_name(n: u8) -> String {
    const NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    format!("{}{}", NAMES[(n % 12) as usize], n as i32 / 12 - 1)
}

/// A piano keyboard, C1 to C7, with the keys in `down` (bits, as `Shared::midi_notes`) lit.
fn keyboard(ui: &mut egui::Ui, down: [u64; 2]) {
    let is_down = |n: u8| down[(n / 64) as usize] & (1 << (n % 64)) != 0;
    let (lo, hi) = (24u8, 96u8);
    let black = |n: u8| matches!(n % 12, 1 | 3 | 6 | 8 | 10);
    let whites = (lo..=hi).filter(|n| !black(*n)).count() as f32;
    let width = ui.available_width().min(500.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 46.0), egui::Sense::hover());
    let p = ui.painter_at(rect);
    let w = rect.width() / whites;
    let lit = Color32::from_rgb(90, 200, 120);
    let mut x = rect.left();
    let mut white_x = Vec::new();
    for n in lo..=hi {
        if black(n) {
            continue;
        }
        let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w - 1.0, rect.height()));
        p.rect_filled(r, 1.0, if is_down(n) { lit } else { Color32::from_gray(225) });
        white_x.push((n, x));
        x += w;
    }
    for &(n, x) in &white_x {
        let b = n + 1;
        if b <= hi && black(b) {
            let r = egui::Rect::from_min_size(egui::pos2(x + w * 0.65, rect.top()), egui::vec2(w * 0.7, rect.height() * 0.6));
            p.rect_filled(r, 1.0, if is_down(b) { Color32::from_rgb(60, 150, 90) } else { Color32::from_gray(30) });
        }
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
/// A titled box, full width.
/// The session's public state: the host's switch, a badge for everyone else, and what
/// listening means for someone who opened it from Browse.
fn draw_public(ui: &mut egui::Ui, st: &mut Ui, room: &crate::shared::RoomView) {
    if room.viewing {
        ui.label(RichText::new("You're listening to a public session. You can play its channels and takes, but you can't join it or change anything.").color(BLUE));
        return;
    }
    if room.is_host && room.is_member {
        ui.horizontal(|ui| {
            let mut public = room.is_public;
            let r = ui.checkbox(&mut public, "Public").on_hover_text(
                "Anyone can find this session in the browser and listen to it. They can't join it or change anything.",
            );
            if r.changed() {
                st.shared.send(Cmd::SetPublic(public));
            }
            if room.is_public {
                ui.label(RichText::new("listed for anyone to browse and listen").color(BLUE));
            } else {
                ui.label(RichText::new("only people you invite").weak());
            }
        });
        if room.is_public {
            ui.label(
                RichText::new(
                    "People browsing see its name, who's in it, and its channels, and can listen to every take. \
                     Making it private again takes it off the list, but anyone who already opened it can still play what was in it.",
                )
                .weak(),
            );
            let relay = st.params.config.read().relay.clone();
            if !matches!(reach(&relay), Reach::Anywhere) {
                ui.label(RichText::new("Only computers that can reach this relay can browse it. Move the session to a public relay (Development environment, \u{201c}Anyone\u{201d}) to list it for everyone.").color(AMBER));
            }
            if !room.publish_status.is_empty() {
                ui.label(RichText::new(&room.publish_status).weak());
            }
        }
    } else if room.is_public {
        ui.label(RichText::new("This session is public: anyone can browse it and listen to its takes.").color(BLUE));
    }
}

/// Public sessions and people on the public relay.
fn draw_browse(ui: &mut egui::Ui, st: &mut Ui, snap: &crate::shared::Snapshot) {
    let open = egui::CollapsingHeader::new("Browse public sessions").default_open(false).show(ui, |ui| {
        if !st.browsed {
            st.browsed = true;
            crate::public::browse("");
        }
        let view = crate::public::browse_view();
        ui.horizontal(|ui| {
            let search = ui.add(egui::TextEdit::singleline(&mut st.browse_query).hint_text("search sessions, channels, people").desired_width(220.0));
            let enter = search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Search").clicked() || enter {
                crate::public::browse(&st.browse_query);
            }
            if view.loading {
                ui.spinner();
            }
            if let Some(url) = view.relay.as_deref().and_then(|r| crate::public::web_url(r, "/browse")) {
                ui.hyperlink_to("Open in your web browser", url);
            }
        });
        if !view.error.is_empty() {
            ui.label(RichText::new(&view.error).color(AMBER));
        }
        if let Some((link, name)) = st.pending_listen.clone() {
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Leave \u{201c}{name}\u{201d} to listen? Copy its invite link first if you want to come back.")).color(AMBER));
                if ui.button("Leave and listen").clicked() {
                    st.shared.send(Cmd::Join(link.clone()));
                    st.pending_listen = None;
                }
                if ui.small_button("Cancel").clicked() {
                    st.pending_listen = None;
                }
            });
        }
        let Some(result) = &view.result else { return };
        let relay = view.relay.clone().unwrap_or_default();
        ui.label(RichText::new("People").strong());
        if result.people.is_empty() {
            ui.label(RichText::new("Nobody has a public profile here yet. Turn on Show me in the browser under Your public profile.").weak());
        }
        for p in result.people.iter().take(12) {
            ui.horizontal(|ui| {
                let name = RichText::new(&p.profile.name).strong();
                match crate::public::web_url(&relay, &format!("/people/{}", farwire::room::room_hex(&p.profile.actor))) {
                    Some(url) => {
                        ui.hyperlink_to(name, url);
                    }
                    None => {
                        ui.label(name);
                    }
                }
                ui.label(RichText::new(format!("{} public session{} · {} collaborator{}", p.sessions, s_if(p.sessions), p.collaborators, s_if(p.collaborators))).weak());
            });
            if !p.profile.bio.is_empty() {
                let bio: String = p.profile.bio.chars().take(140).collect();
                ui.label(RichText::new(bio).weak().size(12.0));
            }
        }
        ui.add_space(6.0);
        ui.label(RichText::new("Public sessions").strong());
        if result.sessions.is_empty() {
            ui.label(RichText::new("None yet. A host lists one with the Public switch in the Meeting card.").weak());
        }
        let now = farwire::public::now_ms() / 1000;
        let current = st.params.config.read().room.clone();
        for e in &result.sessions {
            let l = &e.listing;
            ui.horizontal(|ui| {
                ui.label(RichText::new(&l.name).strong());
                let takes: u32 = l.channels.iter().map(|c| c.takes).sum();
                ui.label(
                    RichText::new(format!(
                        "{} · {} channel{} · {} take{} · {}",
                        l.members.first().map(|(_, n)| n.as_str()).unwrap_or(""),
                        l.channels.len(),
                        s_if(l.channels.len() as u32),
                        takes,
                        s_if(takes),
                        ago(now, e.last_update)
                    ))
                    .weak(),
                );
            });
            ui.horizontal(|ui| {
                let here = farwire::room::room_hex(&l.room) == current;
                if here {
                    ui.label(RichText::new("you're in this one").weak());
                } else if ui.button("Listen").on_hover_text("Open it in this farwire to play its channels; you can't change anything").clicked() {
                    let link = l.view_link(&relay);
                    match &snap.room {
                        Some(r) if !r.viewing => st.pending_listen = Some((link, r.name.clone())),
                        _ => st.shared.send(Cmd::Join(link)),
                    }
                }
                if ui.small_button("Copy listen link").clicked() {
                    ui.ctx().copy_text(l.view_link(&relay));
                }
                if let Some(url) = crate::public::web_url(&relay, &format!("/sessions/{}", farwire::room::room_hex(&l.room))) {
                    ui.hyperlink_to("page", url);
                }
            });
        }
    });
    if open.body_returned.is_none() {
        st.browsed = false; // search again the next time it's opened
    }
}

/// This computer's public profile.
fn draw_profile(ui: &mut egui::Ui, st: &mut Ui) {
    egui::CollapsingHeader::new("Your public profile").default_open(false).show(ui, |ui| {
        ui.label(RichText::new("Let people who browse know who you are. It's the same on every project on this computer.").weak());
        egui::Grid::new("profile").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut st.profile_name).hint_text("how people know you").desired_width(260.0).char_limit(farwire::public::MAX_NAME));
            ui.end_row();
            ui.label("About you");
            ui.add(
                egui::TextEdit::multiline(&mut st.profile_bio)
                    .hint_text("what you play, what you're looking for")
                    .desired_rows(3)
                    .desired_width(260.0)
                    .char_limit(farwire::public::MAX_BIO),
            );
            ui.end_row();
        });
        ui.checkbox(&mut st.profile_show, "Show me in the browser")
            .on_hover_text("People browsing the public relay see your name, this text, and the public sessions you're in");
        ui.horizontal(|ui| {
            if ui.button("Save").clicked() {
                if st.profile_show && st.profile_name.trim().is_empty() {
                    st.profile_note = "Add a name first.".into();
                } else {
                    let saved = crate::public::save_profile(&st.profile_name, &st.profile_bio, st.profile_show);
                    st.profile_note = if saved { String::new() } else { "Couldn't save the settings file.".into() };
                }
            }
            if st.profile_show {
                let id = crate::identity::load_or_create().actor();
                if let Some(url) = crate::settings::public_relay().and_then(|r| crate::public::web_url(&r, &format!("/people/{}", farwire::room::room_hex(&id)))) {
                    ui.hyperlink_to("Your page", url);
                }
            }
        });
        let status = crate::public::profile_status();
        for note in [&st.profile_note, &status] {
            if !note.is_empty() {
                ui.label(RichText::new(note.as_str()).weak());
            }
        }
    });
}

fn s_if(n: u32) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn ago(now: u64, then: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", d / 60),
        3600..=86_399 => format!("{} h ago", d / 3600),
        _ => format!("{} d ago", d / 86_400),
    }
}

fn card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title.to_uppercase()).small().strong().color(Color32::from_rgb(150, 160, 180)));
        ui.add_space(2.0);
        body(ui);
    });
    ui.add_space(6.0);
}

fn draw_dev_env(ui: &mut egui::Ui, st: &mut Ui, snap: &crate::shared::Snapshot) {
    card(ui, "Development environment", |ui| {
        let Some(dev) = crate::devenv::running() else {
            ui.horizontal(|ui| {
                status_dot(ui, Color32::GRAY);
                ui.label(if crate::devenv::enabled() { "Starting…" } else { "Off (FARWIRE_DEV=0)" });
            });
            return;
        };
        ui.horizontal(|ui| {
            status_dot(ui, GREEN);
            ui.label("Running on this computer");
            ui.label(RichText::new(format!("relay {}", dev.session_relay())).weak().monospace());
        });
        ui.horizontal(|ui| {
            ui.label("Who can join:");
            let now = dev.share();
            let busy = dev.share_busy();
            for share in crate::devenv::Share::ALL {
                let hint = match share {
                    crate::devenv::Share::ThisComputer => "Only DAWs on this computer",
                    crate::devenv::Share::Network => "Computers on the same network (home, studio) join this computer directly; no server needed",
                    crate::devenv::Share::Internet => "Anyone with the invite, anywhere: the session moves to the public relay",
                };
                let clicked = ui.add_enabled_ui(!busy, |ui| ui.selectable_label(now == share, share.label()).on_hover_text(hint).clicked()).inner;
                if clicked && now != share {
                    dev.set_share(share);
                }
            }
        });
        let status = dev.share_status();
        if !status.is_empty() {
            ui.label(RichText::new(status).weak());
        }
        if dev.share() == crate::devenv::Share::Internet || crate::settings::public_relay().is_none() {
            ui.horizontal(|ui| {
                ui.label("Public relay:");
                public_relay_box(ui, st);
            });
        }
        ui.horizontal(|ui| {
            ui.label("Virtual mixer:");
            let link = ui
                .add(egui::Label::new(RichText::new(&dev.url).monospace().size(14.0).underline().color(Color32::from_rgb(110, 170, 255))).sense(egui::Sense::click()))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("Open the virtual mixer in your browser");
            if link.clicked() {
                let url = dev.url.clone();
                std::thread::spawn(move || crate::devserver::open_window(&url));
            }
            if ui.small_button("Copy").clicked() {
                ui.ctx().copy_text(dev.url.clone());
            }
        });
        let room = snap.room.as_ref().filter(|r| r.is_member);
        let relay = st.params.config.read().relay.clone();
        let local = dev.is_local(&relay);
        match (dev.virtual_daw(), room) {
            (Some(daw), Some(room)) if dev.virtual_daw_link().is_some() && room.invite_link.as_deref() == dev.virtual_daw_link().as_deref() => {
                let tracks: Vec<String> = daw.mixer.lock().tracks.iter().map(|t| t.name.clone()).collect();
                let joined = room.members.iter().any(|m| m.name == daw.person);
                ui.horizontal(|ui| {
                    status_dot(ui, if joined { GREEN } else { AMBER });
                    ui.label(if joined {
                        format!("{} is in this session with {}", daw.name.lock(), daw.person)
                    } else {
                        format!("{} is joining this session…", daw.name.lock())
                    });
                });
                ui.label(RichText::new(format!("Its tracks: {}", tracks.join(" · "))).weak());
                ui.label(RichText::new("Send from here and its mixer plays you; send from its mixer and you hear it here.").weak());
            }
            (_, Some(room)) if !local => {
                ui.label(RichText::new("This session is on another relay, so the virtual DAW stays out of it.").weak());
                if let Some(link) = room.invite_link.clone() {
                    if ui.button("Add the virtual DAW to this session").clicked() {
                        dev.invite_virtual_daw(&link);
                    }
                }
            }
            (_, Some(room)) if room.invite_link.is_none() => {
                ui.label(RichText::new("The virtual DAW needs the invite link to join; you joined with a code.").weak());
            }
            _ => {
                ui.label(RichText::new("The virtual DAW joins as soon as you're in a session.").weak());
            }
        }
    });
}

/// Who can reach a relay at this address.
enum Reach {
    ThisComputer,
    Network,
    Anywhere,
}

fn reach(relay: &str) -> Reach {
    match farwire::net::RelayAddr::parse(relay) {
        Ok(a) if a.is_loopback() => Reach::ThisComputer,
        Ok(a) if a.is_private() => Reach::Network,
        _ => Reach::Anywhere,
    }
}

/// The public relay for this computer: a relay every DAW can reach (`tls://relay.example.com`).
fn public_relay_box(ui: &mut egui::Ui, st: &mut Ui) {
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut st.public_relay).hint_text("wss://relay.onrender.com").desired_width(200.0))
                .on_hover_text("A relay every DAW can reach, for sessions with people on other computers. Saved for every farwire on this computer.");
            if ui.small_button("Paste").clicked() {
                if let Some(text) = read_clipboard() {
                    st.public_relay = text.trim().to_string();
                }
            }
            if ui.small_button("Save").clicked() {
                let text = st.public_relay.trim().to_string();
                st.public_note = if text.is_empty() {
                    crate::settings::update(|s| s.public_relay.clear());
                    "Cleared.".into()
                } else {
                    match farwire::net::RelayAddr::parse(&text) {
                        Ok(addr) => {
                            let addr = addr.to_string();
                            st.public_relay = addr.clone();
                            if crate::settings::update(|s| s.public_relay = addr.clone()) {
                                // Check it answers without holding up the window.
                                let note = Arc::new(parking_lot::Mutex::new(String::new()));
                                let (n, a) = (note.clone(), addr.clone());
                                std::thread::spawn(move || {
                                    *n.lock() = match farwire::net::Client::ping(&a) {
                                        Ok(t) => format!("Saved. {a} answers ({} ms).", t.as_millis()),
                                        Err(e) => format!("Saved, but {a} doesn't answer yet: {e}"),
                                    };
                                });
                                PENDING_NOTE.lock().replace(note);
                                format!("Saved. Checking {addr}…")
                            } else {
                                "Couldn't save the setting.".into()
                            }
                        }
                        Err(e) => e,
                    }
                };
            }
        });
        if let Some(n) = PENDING_NOTE.lock().as_ref() {
            let text = n.lock().clone();
            if !text.is_empty() {
                st.public_note = text;
            }
        }
        if !st.public_note.is_empty() {
            ui.label(RichText::new(&st.public_note).weak());
        }
    });
}

/// The answer to the last public relay check, when it comes.
static PENDING_NOTE: parking_lot::Mutex<Option<Arc<parking_lot::Mutex<String>>>> = parking_lot::Mutex::new(None);

fn read_clipboard() -> Option<String> {
    use copypasta::ClipboardProvider;
    copypasta::ClipboardContext::new().ok()?.get_contents().ok()
}

/// A filled status circle. Drawn rather than typed: the window's font has no "●".
/// Banner scroll speed, in points per second.
const TICKER_SPEED: f32 = 60.0;
const TICKER_SEPARATOR: &str = "     •     ";

/// The feature server's messages, scrolling right to left like a news ticker.
/// A newer release, or how installing it went.
fn draw_update(ui: &mut egui::Ui, state: &crate::update::State) {
    use crate::update::State;
    match state {
        State::Available(r) => {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("farwire v{} is out.", r.version)).color(AMBER));
                if !r.notes.is_empty() {
                    ui.label(RichText::new(&r.notes).weak());
                }
                if ui.button(format!("Update to v{}", r.version)).on_hover_text("Downloads it and replaces the installed plug-in. Your DAW runs it the next time it loads farwire.").clicked() {
                    crate::update::install();
                }
            });
        }
        State::Installing(r) => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Updating to v{}…", r.version));
            });
        }
        State::Installed { version } => {
            ui.label(RichText::new(format!("v{version} is installed. Restart your DAW (or remove farwire and add it again) to use it.")).color(GREEN));
        }
        State::Failed { why, release } => {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(why).color(if release.is_some() { RED } else { Color32::GRAY }));
                if release.is_some() {
                    if ui.button("Try again").clicked() {
                        crate::update::install();
                    }
                    if let Some(page) = crate::update::releases_page() {
                        ui.hyperlink_to("Download it yourself", page);
                    }
                } else if ui.small_button("Check again").clicked() {
                    crate::update::check_now();
                }
            });
        }
        State::Unknown | State::Checking | State::UpToDate { .. } => {}
    }
}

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

/// The newest MIDI take's notes, low to high.
fn piano_roll(ui: &mut egui::Ui, notes: &[(f32, f32, u8)], live: bool) {
    let size = egui::vec2(ui.available_width().max(100.0), 56.0);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::from_gray(28));
    if notes.is_empty() {
        return;
    }
    let lo = notes.iter().map(|n| n.2).min().unwrap_or(60).saturating_sub(2);
    let hi = notes.iter().map(|n| n.2).max().unwrap_or(72).saturating_add(2).max(lo + 12);
    let row = rect.height() / (hi - lo + 1) as f32;
    let color = if live { RED } else { Color32::from_rgb(110, 170, 255) };
    for (start, end, note) in notes {
        let x0 = rect.left() + start.clamp(0.0, 1.0) * rect.width();
        let x1 = (rect.left() + end.clamp(0.0, 1.0) * rect.width()).max(x0 + 2.0);
        let y = rect.bottom() - (note - lo + 1) as f32 * row;
        painter.rect_filled(egui::Rect::from_min_max(egui::pos2(x0, y), egui::pos2(x1, y + row.max(2.0))), 1.0, color);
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
