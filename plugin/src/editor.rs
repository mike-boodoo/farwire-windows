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
    /// When the input lights last saw audio in, audio out and MIDI in.
    io_seen: [Option<Instant>; 3],
    /// The release whose update prompt was put off with Later; a newer one asks again.
    update_later: Option<String>,
    midi_in_count: u64,
    feature_server: String,
    feature_token: String,
    /// The public relay box, and what saving it said.
    public_relay: String,
    public_note: String,
    /// The public listing's title and tags as typed, and the public-session search box.
    public_title: String,
    public_tags: String,
    browse_query: String,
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
    crate::update::start();
    let state = Ui {
        params: params.clone(),
        shared,
        relay: String::new(),
        new_room: String::new(),
        io_seen: [None; 3],
        update_later: None,
        midi_in_count: 0,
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
        public_title: String::new(),
        public_tags: String::new(),
        browse_query: String::new(),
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
            ui.public_title = c.public_title.clone();
            ui.public_tags = c.public_tags.clone();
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
            ui.add_space(8.0);
            draw_io_lights(ui, st);
        });
    });
    draw_update(ui, &update, &mut st.update_later);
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
            ui.label(RichText::new("A link lets you straight in. A code asks the host first.").weak());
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
                if room.is_host {
                    ui.label(RichText::new("Visibility").weak());
                    draw_visibility(ui, st, &room);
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
            let relay = st.params.config.read().relay.clone();
            let dev_session = crate::devenv::running().map_or(false, |d| d.is_local(&relay));
            match reach(&relay) {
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
                if ui.button("Leave session").clicked() {
                    st.shared.send(Cmd::Leave);
                }
            });
        }
    });

    // ---- public sessions anyone can ask to join ----
    draw_browse(ui, st, snap.room.as_ref());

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
        Some(room) if room.is_member => {}
        _ => return,
    }
    ui.separator();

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
    if !snap.record_status.is_empty() {
        ui.label(RichText::new(&snap.record_status).weak());
    }
    let dropped = st.shared.dropped.load(Ordering::Relaxed);
    if dropped > 0 {
        ui.label(RichText::new(format!("{dropped} audio blocks dropped (network thread fell behind)")).color(AMBER));
    }
    midi_dropped(ui, st);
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
    let catchups = st.shared.live_catchups.load(Ordering::Relaxed);
    if catchups > 0 {
        ui.label(RichText::new(format!("Skipped late audio {catchups} times to stay live")).weak())
            .on_hover_text("The connection fell behind, so farwire dropped the late audio and jumped to what's playing now, rather than playing it late into your recording.");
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

/// Host: private (only people given the link or code) or public (listed on the relay,
/// so anyone can find it and ask to join), with the listing's title and tags.
fn draw_visibility(ui: &mut egui::Ui, st: &mut Ui, room: &crate::shared::RoomView) {
    ui.vertical(|ui| {
        let mut public = room.public;
        ui.horizontal(|ui| {
            let private = ui.radio_value(&mut public, false, "Private").on_hover_text("Only people you give the invite link or code to can join");
            let listed = ui.radio_value(&mut public, true, "Public").on_hover_text(
                "Listed on the relay: anyone can find it in the plugin or on the website and ask to join. You still let each person in.",
            );
            if private.changed() || listed.changed() {
                let mut c = st.params.config.write();
                c.public = public;
                // Sync the boxes with what is saved (another instance may have changed it).
                if public && st.public_title.trim().is_empty() {
                    st.public_title = c.public_title.clone();
                    st.public_tags = c.public_tags.clone();
                }
            }
        });
        if !public {
            return;
        }
        let title = ui.add(egui::TextEdit::singleline(&mut st.public_title).hint_text(room.name.as_str()).desired_width(260.0)).on_hover_text("The title people see when they search");
        let tags = ui
            .add(egui::TextEdit::singleline(&mut st.public_tags).hint_text("tags: lo-fi, 85 BPM, looking for vocals, Ableton").desired_width(260.0))
            .on_hover_text("Comma-separated, up to 8: genre, tempo, who you're looking for, your DAW…");
        if title.changed() || tags.changed() {
            let mut c = st.params.config.write();
            c.public_title = st.public_title.trim().chars().take(farwire::room::MAX_TITLE).collect();
            c.public_tags = st.public_tags.clone();
        }
        if !room.listing.is_empty() {
            ui.label(RichText::new(&room.listing).weak());
        }
        let relay = st.params.config.read().relay.clone();
        if !matches!(reach(&relay), Reach::Anywhere) {
            ui.label(RichText::new("The session is on a relay only nearby computers can reach, so people elsewhere won't see it. Open it to anyone under Development environment.").color(AMBER));
        }
        ui.label(RichText::new("Anyone who finds it can ask to join; you still say yes or no.").weak());
    });
}

/// Searches the public relay's list of public sessions, and asks to join one.
fn draw_browse(ui: &mut egui::Ui, st: &mut Ui, room: Option<&crate::shared::RoomView>) {
    let in_session = room.is_some();
    let my_code = room.and_then(|r| r.code.clone());
    egui::CollapsingHeader::new("Find a public session").default_open(!in_session).show(ui, |ui| {
        let view = st.shared.browse.lock().clone();
        let mut go = false;
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut st.browse_query).hint_text("genre, tempo, DAW, name… (empty: everything)").desired_width(260.0));
            go = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            go |= ui.add_enabled(!view.busy, egui::Button::new(if view.searched { "Search again" } else { "Search" })).clicked();
        });
        if go {
            search_public(st);
        }
        if view.busy {
            ui.label(RichText::new(format!("Searching {}… (a sleeping relay can take up to a minute to wake)", view.relay)).weak());
        } else if !view.error.is_empty() {
            ui.label(RichText::new(&view.error).color(RED));
        } else if view.searched && view.results.is_empty() {
            ui.label(RichText::new("No public sessions match. Hosts can make a session public under Visibility in their Meeting.").weak());
        }
        for s in &view.results {
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(RichText::new(&s.title).strong());
                ui.label(RichText::new(format!("hosted by {} · {} {}", s.host_name, s.people, if s.people == 1 { "person" } else { "people" })).weak())
                    .on_hover_text(format!("Host ID {} · code {}", s.host, s.code));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if my_code.as_deref() == Some(s.code.as_str()) {
                        ui.label(RichText::new("your session").weak());
                        return;
                    }
                    let ask = ui.button("Ask to join").on_hover_text(if in_session {
                        "Leaves your current session and asks this host to let you in"
                    } else {
                        "Asks the host to let you in; you join once they say yes"
                    });
                    if ask.clicked() {
                        {
                            let mut c = st.params.config.write();
                            c.relay = view.relay.clone();
                            if !st.name.trim().is_empty() {
                                c.display_name = st.name.trim().to_string();
                            }
                        }
                        st.shared.send(Cmd::Join(farwire::room::code_link(&view.relay, &s.code)));
                    }
                });
            });
            if !s.tags.is_empty() {
                ui.label(RichText::new(s.tags.join(" · ")).small());
            }
        }
    });
}

/// Runs one search on its own thread: a sleeping relay can take a minute to answer,
/// and neither the window nor the network thread may wait for it.
fn search_public(st: &Ui) {
    let relay = crate::settings::public_relay().unwrap_or_else(|| st.params.config.read().relay.trim().to_string());
    let shared = st.shared.clone();
    {
        let mut b = shared.browse.lock();
        if b.busy {
            return;
        }
        if relay.is_empty() {
            b.error = "No public relay is set (Development environment).".into();
            return;
        }
        *b = crate::shared::BrowseView { relay: relay.clone(), busy: true, searched: true, ..Default::default() };
    }
    let query = st.browse_query.trim().to_string();
    let _ = std::thread::Builder::new().name("farwire-browse".into()).spawn(move || {
        let result = farwire::net::Client::browse(&relay, &query);
        let mut b = shared.browse.lock();
        b.busy = false;
        match result {
            Ok(list) => b.results = list,
            Err(e) => b.error = format!("Couldn't search {relay}: {e}"),
        }
    });
}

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
fn draw_update(ui: &mut egui::Ui, state: &crate::update::State, later: &mut Option<String>) {
    use crate::update::State;
    match state {
        State::Available(r) if later.as_deref() == Some(r.version.as_str()) => {
            // Put off: a small reminder instead of the prompt.
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("v{} is available.", r.version)).color(AMBER));
                if ui.small_button("Update").clicked() {
                    crate::update::install();
                }
            });
        }
        State::Available(r) => {
            // The update prompt: hard to miss, one click to update.
            egui::Frame::new()
                .fill(Color32::from_rgb(70, 52, 20))
                .stroke(egui::Stroke::new(1.0_f32, AMBER))
                .corner_radius(4.0)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("A new version of farwire is available").strong().color(AMBER));
                    ui.label(format!("v{} is out. You have v{}.", r.version, crate::update::VERSION));
                    if !r.notes.is_empty() {
                        ui.label(RichText::new(&r.notes).weak());
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let update = egui::Button::new(RichText::new(format!("Update now to v{}", r.version)).strong().color(Color32::BLACK)).fill(AMBER);
                        if ui.add(update).on_hover_text("Downloads it and replaces the installed plug-in. Your DAW runs it the next time it loads farwire.").clicked() {
                            crate::update::install();
                        }
                        if ui.button("Later").on_hover_text("Hide this until the next version comes out.").clicked() {
                            *later = Some(r.version.clone());
                        }
                    });
                });
            ui.add_space(4.0);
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
        // A check that couldn't reach the releases (no network, or a 404 from a private
        // repository) shows this build's version, with the reason on hover.
        State::Failed { why, release: None } => {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("farwire v{}", crate::update::VERSION)).color(Color32::GRAY)).on_hover_text(why);
                if ui.small_button("Check again").clicked() {
                    crate::update::check_now();
                }
            });
        }
        State::Failed { why, release } => {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(why).color(RED));
                if release.is_some() {
                    if ui.button("Try again").clicked() {
                        crate::update::install();
                    }
                    if let Some(page) = crate::update::releases_page() {
                        ui.hyperlink_to("Download it yourself", page);
                    }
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

/// Lights for what the DAW gives this instance: audio in, audio out, MIDI in. Each
/// stays lit for a moment after the last signal, so short notes still show.
fn draw_io_lights(ui: &mut egui::Ui, st: &mut Ui) {
    use std::sync::atomic::Ordering;
    const AUDIBLE: f32 = 1e-4; // -80 dBFS
    const HOLD: std::time::Duration = std::time::Duration::from_millis(400);
    let now = Instant::now();
    let audio_in = f32::from_bits(st.shared.audio_in_peak.swap(0, Ordering::Relaxed));
    let audio_out = f32::from_bits(st.shared.audio_out_peak.swap(0, Ordering::Relaxed));
    let midi = st.shared.midi_in_count.load(Ordering::Relaxed);
    let heard = [audio_in > AUDIBLE, audio_out > AUDIBLE, midi != st.midi_in_count];
    st.midi_in_count = midi;
    for (seen, now_heard) in st.io_seen.iter_mut().zip(heard) {
        if now_heard {
            *seen = Some(now);
        }
    }
    let lit = |i: usize| st.io_seen[i].is_some_and(|t| now.duration_since(t) < HOLD);
    // Laid out right to left: MIDI in, then audio out, then audio in.
    let lights = [
        (2, "MIDI in", "MIDI is coming in from the DAW.", "No MIDI from the DAW. In Ableton Live, an effect on an audio track gets none: send it from a MIDI track's \"MIDI To\" menu."),
        (1, "out", "Audio is going out to the DAW.", "Nothing going out to the DAW. In Receive mode this track plays the shared channel instead of its own sound, unless \"Keep this track's own input too\" is on."),
        (0, "in", "Audio is coming in from the DAW.", "No audio from the DAW. Is something playing on this track? In Ableton Live, a track plays its input only while armed or with Monitor set to In."),
    ];
    for (i, label, on, off) in lights {
        let response = ui.label(RichText::new(label).small().weak());
        status_dot(ui, if lit(i) { GREEN } else { Color32::DARK_GRAY });
        response.on_hover_text(if lit(i) { on } else { off });
    }
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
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
