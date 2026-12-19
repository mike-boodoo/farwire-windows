//! The dev server's JSON API: the state of every virtual DAW, and what the browser
//! window can do to them.
//!
//! GET  /api/state                          everything, for the window to draw
//! POST /api/daws                           {name?, person?, rate?, block?}: a new DAW
//! POST /api/daws/:d                        {name?, master_db?, bpm?, transport?: play|stop|rewind, locate?: seconds}
//! DELETE /api/daws/:d
//! GET  /api/daws/:d/listen?from=N          master-bus audio (16-bit stereo), header x-next
//! POST /api/daws/:d/tracks                 {name?, source?, plugin?: MODE, instrument?: bool}
//! POST /api/daws/:d/tracks/:t              {name?, gain_db?, pan?, mute?, solo?, source?, add_plugin?: MODE,
//!                                           instrument?: bool, keys?: [[status, data1, data2], ...]}
//! DELETE /api/daws/:d/tracks/:t
//! POST /api/daws/:d/plugins/:p             parameters, settings and session commands; see `plugin_post`
//! DELETE /api/daws/:d/plugins/:p
//! POST /api/session                        {host?: daw id, name?}: one session with every DAW in it
//!
//! MODE is send, receive, send-midi or receive-midi. `keys` is MIDI played on the
//! track's keyboard; it goes through the track's inserts like any MIDI input.

use super::daw::{Daw, Plugin, Source};
use farwire::crdt::{Actor, FxKind, OpId};
use crate::shared::{Cmd, Mode, Snapshot};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct App {
    pub daws: Mutex<Vec<Arc<Daw>>>,
    pub relay: String,
    pub default_rate: u32,
    pub default_block: usize,
    next_daw: Mutex<u32>,
    /// Shown at the top of the page: which real DAW this mixer is linked with, when
    /// the plugin runs it (`devenv.rs`).
    pub linked: Mutex<String>,
    /// DAWs someone pointed at a session by hand, with the link or code they gave.
    /// The dev environment leaves these where they are instead of following your DAW.
    pub pinned: Mutex<std::collections::HashMap<u32, String>>,
}

const PEOPLE: &[&str] = &["Ana", "Ben", "Cleo", "Dev", "Eli", "Fay", "Gus", "Hana", "Ivo", "Jun", "Kai", "Lou"];

pub type Reply = Result<Value, (u16, String)>;

fn bad(msg: impl Into<String>) -> (u16, String) {
    (400, msg.into())
}
fn missing(what: &str) -> (u16, String) {
    (404, format!("no such {what}"))
}

impl App {
    pub fn new(relay: String, default_rate: u32, default_block: usize) -> Arc<App> {
        Arc::new(App { daws: Mutex::new(Vec::new()), relay, default_rate, default_block, next_daw: Mutex::new(1), linked: Mutex::new(String::new()), pinned: Mutex::default() })
    }

    pub fn daw(&self, id: u32) -> Option<Arc<Daw>> {
        self.daws.lock().iter().find(|d| d.id == id).cloned()
    }

    pub fn add_daw(&self, name: Option<&str>, person: Option<&str>, rate: Option<u32>, block: Option<usize>) -> Arc<Daw> {
        let id = {
            let mut n = self.next_daw.lock();
            let id = *n;
            *n += 1;
            id
        };
        let person = person.map(str::trim).filter(|p| !p.is_empty()).map(String::from).unwrap_or_else(|| {
            let p = PEOPLE[(id as usize - 1) % PEOPLE.len()];
            if id as usize > PEOPLE.len() {
                format!("{p} {}", (id as usize - 1) / PEOPLE.len() + 1)
            } else {
                p.to_string()
            }
        });
        let name = name.map(str::trim).filter(|n| !n.is_empty()).map(String::from).unwrap_or_else(|| format!("DAW {id} ({person})"));
        let daw = Daw::start(id, name, person, rate.unwrap_or(self.default_rate), block.unwrap_or(self.default_block), self.relay.clone());
        self.daws.lock().push(daw.clone());
        daw
    }

    pub fn remove_daw(&self, id: u32) -> bool {
        let d = {
            let mut daws = self.daws.lock();
            let Some(i) = daws.iter().position(|d| d.id == id) else { return false };
            daws.remove(i)
        };
        d.shut_down();
        true
    }

    /// A DAW set up the usual way: the first gets a track that sends a tone and a
    /// keyboard track that sends MIDI; the rest a track that receives the audio and an
    /// instrument track that the first DAW's keyboard plays.
    pub fn add_starter_daw(&self) -> Arc<Daw> {
        let first = self.daws.lock().is_empty();
        let daw = self.add_daw(None, None, None, None);
        if first {
            let t = daw.add_track("Guitar", Source::Tone { freq: 220.0, level_db: -12.0 });
            let _ = daw.add_plugin(t, Mode::Send);
            let k = daw.add_track_with("Keys", Source::Silence, true);
            let _ = daw.add_plugin(k, Mode::SendMidi);
        } else {
            let t = daw.add_track("Remote", Source::Silence);
            let _ = daw.add_plugin(t, Mode::Receive);
            let k = daw.add_track_with("Remote keys", Source::Silence, true);
            let _ = daw.add_plugin(k, Mode::ReceiveMidi);
        }
        daw
    }

    pub fn state(&self) -> Value {
        let pinned = self.pinned.lock().clone();
        let daws: Vec<Value> = self
            .daws
            .lock()
            .iter()
            .map(|d| {
                let mut v = daw_json(d);
                v["pinned"] = json!(pinned.get(&d.id));
                v
            })
            .collect();
        json!({ "relay": self.relay, "daws": daws, "linked": *self.linked.lock() })
    }

    // ---------------------------------------------------------------- routes
    pub fn route(self: &Arc<Self>, method: &str, path: &[&str], body: &Value) -> Reply {
        match (method, path) {
            ("GET", ["state"]) => Ok(self.state()),
            ("POST", ["daws"]) => {
                let d = self.add_daw(
                    body["name"].as_str(),
                    body["person"].as_str(),
                    body["rate"].as_u64().map(|r| r as u32),
                    body["block"].as_u64().map(|b| b as usize),
                );
                Ok(json!({ "id": d.id }))
            }
            ("POST", ["daws", "starter"]) => Ok(json!({ "id": self.add_starter_daw().id })),
            ("POST", ["daws", d, "join"]) => {
                let daw = self.daw_of(d)?;
                let link = body["link"].as_str().map(str::trim).filter(|l| !l.is_empty()).ok_or_else(|| bad("paste the invite link or code your plugin shows"))?;
                farwire::room::parse_join(link).map_err(|e| bad(e.to_string()))?;
                self.pinned.lock().insert(daw.id, link.to_string());
                daw.join_all(link);
                Ok(json!({}))
            }
            ("POST", ["daws", d, "follow"]) => {
                let daw = self.daw_of(d)?;
                self.pinned.lock().remove(&daw.id);
                Ok(json!({}))
            }
            ("POST", ["daws", d]) => self.daw_post(&*self.daw_of(d)?, body),
            ("DELETE", ["daws", d]) => {
                if self.remove_daw(parse_id(d)?) {
                    Ok(json!({}))
                } else {
                    Err(missing("DAW"))
                }
            }
            ("POST", ["daws", d, "tracks"]) => {
                let daw = self.daw_of(d)?;
                let source = match body.get("source") {
                    Some(s) if !s.is_null() => parse_source(s, daw.rate)?,
                    _ => Source::Silence,
                };
                let t = daw.add_track_with(body["name"].as_str().unwrap_or(""), source, body["instrument"].as_bool().unwrap_or(false));
                let plugin = match body["plugin"].as_str() {
                    Some(m) => Some(daw.add_plugin(t, parse_mode(m)?).map_err(bad)?),
                    None => None,
                };
                Ok(json!({ "id": t, "plugin": plugin }))
            }
            ("POST", ["daws", d, "tracks", t]) => track_post(&*self.daw_of(d)?, parse_id(t)?, body),
            ("DELETE", ["daws", d, "tracks", t]) => {
                let daw = self.daw_of(d)?;
                let t = parse_id(t)?;
                let mut m = daw.mixer.lock();
                let before = m.tracks.len();
                m.tracks.retain(|x| x.id != t);
                if m.tracks.len() == before {
                    return Err(missing("track"));
                }
                Ok(json!({}))
            }
            ("POST", ["daws", d, "plugins", p]) => plugin_post(&*self.daw_of(d)?, parse_id(p)?, body),
            ("DELETE", ["daws", d, "plugins", p]) => {
                let daw = self.daw_of(d)?;
                let p = parse_id(p)?;
                let mut m = daw.mixer.lock();
                for t in m.tracks.iter_mut() {
                    if let Some(i) = t.plugins.iter().position(|x| x.id == p) {
                        t.plugins.remove(i);
                        return Ok(json!({}));
                    }
                }
                Err(missing("plugin"))
            }
            ("POST", ["session"]) => {
                let host = body["host"].as_u64().map(|h| h as u32);
                let name = body["name"].as_str().unwrap_or("dev session").to_string();
                let app = self.clone();
                std::thread::spawn(move || {
                    if let Err(e) = app.session_for_all(host, &name) {
                        eprintln!("session: {e}");
                    }
                });
                Ok(json!({}))
            }
            _ => Err(missing("route")),
        }
    }

    fn daw_of(&self, id: &str) -> Result<Arc<Daw>, (u16, String)> {
        self.daw(parse_id(id)?).ok_or_else(|| missing("DAW"))
    }

    fn daw_post(&self, daw: &Daw, body: &Value) -> Reply {
        if let Some(n) = body["name"].as_str() {
            *daw.name.lock() = n.to_string();
        }
        if let Some(db) = body["master_db"].as_f64() {
            daw.mixer.lock().master_db = (db as f32).clamp(-96.0, 12.0);
        }
        if let Some(b) = body["bpm"].as_f64() {
            daw.bpm.set((b as f32).clamp(20.0, 400.0));
        }
        if let Some(s) = body["locate"].as_f64() {
            daw.pos.store((s.max(0.0) * daw.rate as f64) as i64, Ordering::Relaxed);
        }
        match body["transport"].as_str() {
            Some("play") => daw.playing.store(true, Ordering::Relaxed),
            Some("stop") => daw.playing.store(false, Ordering::Relaxed),
            Some("rewind") => daw.pos.store(0, Ordering::Relaxed),
            Some(other) => return Err(bad(format!("transport: {other}?"))),
            None => {}
        }
        Ok(json!({}))
    }

    /// Has every farwire instance, in every DAW, join one session: the one the host
    /// DAW's first instance (a Send one if it has one) is in and can invite to, or else
    /// a new one it starts. Receive instances then pick up the first channel someone
    /// else owns.
    pub fn session_for_all(&self, host: Option<u32>, name: &str) -> Result<(), String> {
        let daws = self.daws.lock().clone();
        let host_daw = match host {
            Some(h) => daws.iter().find(|d| d.id == h).cloned().ok_or("no such DAW")?,
            None => daws.iter().find(|d| !d.mixer.lock().tracks.iter().all(|t| t.plugins.is_empty())).cloned().ok_or("no DAW has a farwire instance")?,
        };
        let (host_shared, host_config) = {
            let m = host_daw.mixer.lock();
            let all: Vec<&Plugin> = m.tracks.iter().flat_map(|t| t.plugins.iter()).collect();
            let p = all.iter().find(|p| p.params.mode().is_send()).or(all.first()).ok_or("the host DAW has no farwire instance")?;
            (p.shared.clone(), p.config.clone())
        };
        let in_session = host_shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.invite_link.is_some());
        if !in_session {
            host_shared.send(Cmd::CreateRoom(name.to_string()));
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let link = loop {
            let link = host_shared.snapshot.lock().room.as_ref().filter(|r| r.is_member).and_then(|r| r.invite_link.clone());
            if let Some(l) = link {
                break l;
            }
            if Instant::now() > deadline {
                return Err(format!("the session didn't start: {}", host_shared.snapshot.lock().status));
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let room = host_config.read().room.clone();
        for d in &daws {
            let m = d.mixer.lock();
            for p in m.tracks.iter().flat_map(|t| t.plugins.iter()) {
                if !Arc::ptr_eq(&p.shared, &host_shared) && p.config.read().room != room {
                    p.shared.send(Cmd::Join(link.clone()));
                }
            }
        }
        Ok(())
    }

    /// Runs a few times a second: a Receive (or Receive MIDI) instance that nobody
    /// pointed at a channel plays the first one of its kind in its session that someone
    /// else owns, as a producer would pick it by hand.
    pub fn follow_channels(&self) {
        let daws = self.daws.lock().clone();
        for d in daws {
            let m = d.mixer.lock();
            for p in m.tracks.iter().flat_map(|t| t.plugins.iter()) {
                let mode = p.params.mode();
                if mode.is_send() || !p.params.auto_receive.load(Ordering::Relaxed) {
                    continue;
                }
                if p.config.read().channel_for(mode).is_some() {
                    continue;
                }
                let pick = p.shared.snapshot.lock().channels.iter().find(|c| !c.mine && c.midi == mode.is_midi()).map(|c| c.id);
                if let Some(ch) = pick {
                    p.config.write().set_channel_for(mode, Some(ch));
                }
            }
        }
    }
}

fn track_post(daw: &Daw, t: u32, body: &Value) -> Reply {
    // A WAV file loads before the mixer is locked, so the audio never waits for the disk.
    let source = match body.get("source") {
        Some(s) if !s.is_null() => Some(parse_source(s, daw.rate)?),
        _ => None,
    };
    {
        let mut m = daw.mixer.lock();
        let tr = m.tracks.iter_mut().find(|x| x.id == t).ok_or_else(|| missing("track"))?;
        if let Some(s) = source {
            tr.source = s;
        }
        if let Some(n) = body["name"].as_str() {
            tr.name = n.to_string();
        }
        if let Some(g) = body["gain_db"].as_f64() {
            tr.gain_db = (g as f32).clamp(-96.0, 12.0);
        }
        if let Some(p) = body["pan"].as_f64() {
            tr.pan = (p as f32).clamp(-1.0, 1.0);
        }
        if let Some(v) = body["mute"].as_bool() {
            tr.mute = v;
        }
        if let Some(v) = body["solo"].as_bool() {
            tr.solo = v;
        }
        if let Some(v) = body["instrument"].as_bool() {
            tr.instrument = v;
        }
        if let Some(keys) = body["keys"].as_array() {
            for k in keys.iter().take(256) {
                let b = |i: usize| k[i].as_u64().unwrap_or(0).min(255) as u8;
                let data = farwire::midi::normalized([b(0), b(1), b(2)]);
                if !farwire::midi::is_voice(&data) {
                    return Err(bad("keys: only note, controller, program, pressure and pitch bend messages"));
                }
                if tr.keys.len() < 1024 {
                    tr.keys.push(data);
                }
            }
        }
    }
    if let Some(mode) = body["add_plugin"].as_str() {
        let id = daw.add_plugin(t, parse_mode(mode)?).map_err(bad)?;
        return Ok(json!({ "plugin": id }));
    }
    Ok(json!({}))
}

/// A farwire instance's parameters, its settings (as typed into its window) and
/// session commands (as its buttons send them).
fn plugin_post(daw: &Daw, p: u32, body: &Value) -> Reply {
    let m = daw.mixer.lock();
    let pl = m.tracks.iter().flat_map(|t| t.plugins.iter()).find(|x| x.id == p).ok_or_else(|| missing("plugin"))?;
    let params = &pl.params;
    if let Some(v) = body["mode"].as_str() {
        params.set_mode(parse_mode(v)?);
    }
    if let Some(v) = body["record"].as_bool() {
        params.record.store(v, Ordering::Relaxed);
    }
    if let Some(v) = body["monitor_db"].as_f64() {
        params.monitor_db.set((v as f32).clamp(-60.0, 12.0));
    }
    if let Some(v) = body["jitter_ms"].as_u64() {
        params.jitter_ms.store((v as u32).clamp(10, 1000), Ordering::Relaxed);
    }
    if let Some(v) = body["input_thru"].as_bool() {
        params.input_thru.store(v, Ordering::Relaxed);
    }
    if let Some(v) = body["bypass"].as_bool() {
        params.bypass.store(v, Ordering::Relaxed);
    }
    {
        let mut c = pl.config.write();
        if let Some(v) = body["relay"].as_str() {
            c.relay = v.trim().to_string();
        }
        if let Some(v) = body["display_name"].as_str() {
            c.display_name = v.trim().to_string();
        }
        if let Some(v) = body["feature_server"].as_str() {
            c.feature_server = v.trim().to_string();
        }
        if let Some(v) = body["feature_token"].as_str() {
            c.feature_token = v.trim().to_string();
        }
        // The channel the current mode plays: an audio one, or a MIDI one in Receive MIDI.
        if let Some(v) = body.get("receive_channel") {
            let mode = if params.mode() == Mode::ReceiveMidi { Mode::ReceiveMidi } else { Mode::Receive };
            if v.is_null() {
                c.set_channel_for(mode, None);
                params.auto_receive.store(true, Ordering::Relaxed);
            } else {
                let id = parse_op(v.as_str().unwrap_or(""))?;
                c.set_channel_for(mode, Some(id));
                params.auto_receive.store(false, Ordering::Relaxed);
            }
        }
    }
    if let Some(cmd) = body.get("cmd") {
        pl.shared.send(parse_cmd(cmd)?);
    }
    Ok(json!({}))
}

fn parse_cmd(v: &Value) -> Result<Cmd, (u16, String)> {
    let s = |k: &str| v[k].as_str().map(String::from).ok_or_else(|| bad(format!("{k}?")));
    Ok(match v["do"].as_str().unwrap_or("") {
        "reconnect" => Cmd::Reconnect,
        "create_room" => Cmd::CreateRoom(s("name")?),
        "join" => Cmd::Join(s("link")?),
        "leave" => Cmd::Leave,
        "admit" => Cmd::Admit(parse_actor(&s("actor")?)?),
        "deny" => Cmd::Deny(parse_actor(&s("actor")?)?),
        "remove_member" => Cmd::RemoveMember(parse_actor(&s("actor")?)?),
        "rename_own" => Cmd::RenameOwn(s("name")?),
        "new_own_channel" => Cmd::NewOwnChannel,
        "add_fx" => Cmd::AddFx(match s("kind")?.as_str() {
            "gain" => FxKind::Gain,
            "lowpass" => FxKind::LowPass,
            "highpass" => FxKind::HighPass,
            k => return Err(bad(format!("effect {k}?"))),
        }),
        "set_fx_param" => Cmd::SetFxParam { fx: parse_op(&s("fx")?)?, param: s("param")?, value: v["value"].as_f64().ok_or_else(|| bad("value?"))? as f32 },
        "remove_fx" => Cmd::RemoveFx(parse_op(&s("fx")?)?),
        "set_print_gain" => Cmd::SetPrintGain(v["db"].as_f64().ok_or_else(|| bad("db?"))? as f32),
        other => return Err(bad(format!("command {other}?"))),
    })
}

fn parse_source(v: &Value, rate: u32) -> Result<Source, (u16, String)> {
    let level = v["level_db"].as_f64().unwrap_or(-12.0) as f32;
    Ok(match v["kind"].as_str().unwrap_or("") {
        "silence" => Source::Silence,
        "tone" => Source::Tone { freq: (v["freq"].as_f64().unwrap_or(220.0) as f32).clamp(10.0, 20_000.0), level_db: level },
        "noise" => Source::Noise { level_db: level },
        "click" => Source::Click { level_db: level },
        "wav" => Source::load_wav(v["path"].as_str().unwrap_or(""), rate).map_err(bad)?,
        k => return Err(bad(format!("source {k}?"))),
    })
}

fn parse_mode(s: &str) -> Result<Mode, (u16, String)> {
    match s {
        "send" => Ok(Mode::Send),
        "receive" => Ok(Mode::Receive),
        "send-midi" => Ok(Mode::SendMidi),
        "receive-midi" => Ok(Mode::ReceiveMidi),
        _ => Err(bad(format!("mode {s}?"))),
    }
}

fn mode_str(m: Mode) -> &'static str {
    match m {
        Mode::Send => "send",
        Mode::Receive => "receive",
        Mode::SendMidi => "send-midi",
        Mode::ReceiveMidi => "receive-midi",
    }
}

fn parse_id(s: &str) -> Result<u32, (u16, String)> {
    s.parse().map_err(|_| bad(format!("{s} isn't an id")))
}

// ---------------------------------------------------------------- ids as text
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn parse_actor(s: &str) -> Result<Actor, (u16, String)> {
    if s.len() != 64 {
        return Err(bad("actor?"));
    }
    let mut a = [0u8; 32];
    for (i, byte) in a.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| bad("actor?"))?;
    }
    Ok(a)
}

fn op_str(id: &OpId) -> String {
    format!("{}.{}.{}", id.lamport, hex(&id.actor), id.replica)
}

fn parse_op(s: &str) -> Result<OpId, (u16, String)> {
    let mut it = s.split('.');
    let (Some(l), Some(a), Some(r), None) = (it.next(), it.next(), it.next(), it.next()) else { return Err(bad("id?")) };
    Ok(OpId { lamport: l.parse().map_err(|_| bad("id?"))?, actor: parse_actor(a)?, replica: r.parse().map_err(|_| bad("id?"))? })
}

// ---------------------------------------------------------------- state as JSON
fn daw_json(d: &Daw) -> Value {
    let m = d.mixer.lock();
    let tracks: Vec<Value> = m
        .tracks
        .iter()
        .map(|t| {
            let source = match &t.source {
                Source::Tone { freq, level_db } => json!({"kind": "tone", "freq": freq, "level_db": level_db}),
                Source::Noise { level_db } | Source::Click { level_db } => json!({"kind": t.source.kind(), "level_db": level_db}),
                Source::Wav { path, frames } => json!({"kind": "wav", "path": path, "secs": frames.len() as f64 / d.rate as f64}),
                Source::Silence => json!({"kind": "silence"}),
            };
            json!({
                "id": t.id, "name": t.name, "source": source, "gain_db": t.gain_db, "pan": t.pan,
                "mute": t.mute, "solo": t.solo, "peak": t.peak,
                "instrument": t.instrument, "sounding": t.sounding(),
                "plugins": t.plugins.iter().map(plugin_json).collect::<Vec<_>>(),
            })
        })
        .collect();
    // The session this DAW is in, as its instances see it: the first one that's a
    // member, else the first that's joining one.
    let session = {
        let rooms: Vec<(crate::shared::RoomView, String)> = m
            .tracks
            .iter()
            .flat_map(|t| t.plugins.iter())
            .filter_map(|p| p.shared.snapshot.lock().room.clone().map(|r| (r, p.config.read().relay.clone())))
            .collect();
        rooms.iter().find(|(r, _)| r.is_member).or(rooms.first()).map(|(r, relay)| {
            json!({
                "name": r.name, "short_id": r.short_id, "status": r.status, "is_member": r.is_member, "is_host": r.is_host,
                "invite_link": r.invite_link, "code": r.code, "relay": relay,
                "members": r.members.iter().map(|x| json!({"name": x.name, "id": farwire::crdt::short_id(&x.actor), "is_me": x.is_me, "via": x.via})).collect::<Vec<_>>(),
            })
        })
    };
    json!({
        "id": d.id, "name": *d.name.lock(), "person": d.person, "rate": d.rate, "block": d.block,
        "identity": d.identity_short(), "session": session,
        "relay": d.relay(),
        "playing": d.playing.load(Ordering::Relaxed),
        "pos_secs": d.pos.load(Ordering::Relaxed) as f64 / d.rate as f64,
        "bpm": d.bpm.get(), "load": d.load.get(), "xruns": d.xruns.load(Ordering::Relaxed),
        "master_db": m.master_db, "master_peak": m.master_peak,
        "tracks": tracks,
    })
}

fn plugin_json(p: &Plugin) -> Value {
    let c = p.config.read().clone();
    let snap = p.shared.snapshot.lock().clone();
    let pr = &p.params;
    json!({
        "id": p.id,
        "mode": mode_str(pr.mode()),
        "record": pr.record.load(Ordering::Relaxed),
        "monitor_db": pr.monitor_db.get(),
        "jitter_ms": pr.jitter_ms.load(Ordering::Relaxed),
        "input_thru": pr.input_thru.load(Ordering::Relaxed),
        "bypass": pr.bypass.load(Ordering::Relaxed),
        "auto_receive": pr.auto_receive.load(Ordering::Relaxed),
        "config": {
            "relay": c.relay, "display_name": c.display_name, "channel_name": c.channel_name,
            "room": c.room, "room_name": c.room_name, "feature_server": c.feature_server,
            "has_feature_token": !c.feature_token.is_empty(),
            // What the current mode plays (Receive or Receive MIDI); null in the send modes.
            "receive_channel": (!pr.mode().is_send()).then(|| c.channel_for(pr.mode())).flatten().map(|id| op_str(&id)),
        },
        "live_active": p.shared.live_active.load(Ordering::Relaxed) || p.shared.live_midi_active.load(Ordering::Relaxed),
        "midi_dropped": p.shared.midi_dropped.load(Ordering::Relaxed),
        "recording": p.shared.recording.load(Ordering::Relaxed),
        "dropped": p.shared.dropped.load(Ordering::Relaxed),
        "underruns": p.shared.underruns.load(Ordering::Relaxed),
        "feature_status": *p.shared.feature_status.lock(),
        "messages": *p.shared.messages.lock(),
        "snapshot": snapshot_json(&snap),
    })
}

fn snapshot_json(s: &Snapshot) -> Value {
    let channel = |c: &crate::shared::ChannelView| json!({"id": op_str(&c.id), "name": c.name, "owner": c.owner, "mine": c.mine, "takes": c.takes, "live": c.live, "midi": c.midi});
    let fx_kind = |k: FxKind| match k {
        FxKind::Gain => "gain",
        FxKind::LowPass => "lowpass",
        FxKind::HighPass => "highpass",
    };
    // At most 160 points of waveform; plenty for a strip in the window.
    let step = (s.peaks.len() / 160).max(1);
    let peaks: Vec<f32> = s.peaks.chunks(step).map(|c| c.iter().fold(0.0f32, |a, b| a.max(b.abs()))).collect();
    json!({
        "connected": s.connected, "status": s.status, "me": s.me,
        "room": s.room.as_ref().map(|r| json!({
            "name": r.name, "short_id": r.short_id, "status": r.status, "is_member": r.is_member, "is_host": r.is_host,
            "invite_link": r.invite_link, "code": r.code,
            "members": r.members.iter().map(|m| json!({"actor": hex(&m.actor), "name": m.name, "via": m.via, "is_me": m.is_me})).collect::<Vec<_>>(),
            "removed": r.removed,
            "knocks": r.knocks.iter().map(|(a, n)| json!({"actor": hex(a), "name": n})).collect::<Vec<_>>(),
        })),
        "channels": s.channels.iter().map(channel).collect::<Vec<_>>(),
        "focus": s.focus.as_ref().map(channel),
        "fx": s.fx.iter().map(|f| json!({"id": op_str(&f.id), "kind": fx_kind(f.kind), "author": f.author, "can_remove": f.can_remove, "params": f.params})).collect::<Vec<_>>(),
        "print_gain_db": s.print_gain_db,
        "takes": s.takes.iter().map(|t| json!({"author": t.author, "start_secs": t.start_secs, "len_secs": t.len_secs, "lossless": t.lossless, "live": t.live})).collect::<Vec<_>>(),
        "peaks": peaks,
        "notes": s.notes,
        "record_status": s.record_status,
    })
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// Each of these tests runs virtual DAWs in real time. Run side by side on a CI
    /// machine with a few cores, their audio threads miss deadlines (the virtual driver
    /// then skips ahead, and the stream really does drop out), so they take turns.
    fn one_at_a_time() -> parking_lot::MutexGuard<'static, ()> {
        static REALTIME: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        REALTIME.lock()
    }

    fn wait(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn first_plugin<T>(d: &Daw, f: impl FnOnce(&Plugin) -> T) -> T {
        let m = d.mixer.lock();
        f(&m.tracks[0].plugins[0])
    }

    fn peak(d: &Daw) -> f32 {
        d.mixer.lock().tracks[0].peak[0]
    }

    /// Two virtual DAWs, at different sample rates, in one session: what Ana records,
    /// Ben hears live, then plays from his own timeline once the take is done.
    #[test]
    fn two_virtual_daws_share_a_take() {
        let _turn = one_at_a_time();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || farwire::net::run_relay(listener, None));

        let app = App::new(relay, 48_000, 256);
        let ana = app.add_starter_daw();
        let ben = app.add_daw(None, None, Some(44_100), Some(128));
        let t = ben.add_track("Remote", Source::Silence);
        ben.add_plugin(t, Mode::Receive).unwrap();
        app.session_for_all(None, "test").unwrap();
        wait("Ben is in Ana's session with her channel picked", 15, || {
            app.follow_channels();
            first_plugin(&ben, |p| p.shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.members.len() == 2) && p.config.read().receive_in_room().is_some())
                || {
                    // Ana's channel appears once she has one; arm her now so it does.
                    first_plugin(&ana, |p| p.params.record.store(true, Ordering::Relaxed));
                    ana.playing.store(true, Ordering::Relaxed);
                    false
                }
        });
        first_plugin(&ana, |p| p.params.record.store(true, Ordering::Relaxed));
        ana.playing.store(true, Ordering::Relaxed);
        wait("Ben hears Ana live", 10, || peak(&ben) > 0.1);
        std::thread::sleep(Duration::from_millis(1500));

        first_plugin(&ana, |p| p.params.record.store(false, Ordering::Relaxed));
        ana.playing.store(false, Ordering::Relaxed);
        wait("Ben has Ana's finished take, lossless", 15, || {
            first_plugin(&ben, |p| {
                let s = p.shared.snapshot.lock();
                !p.shared.live_active.load(Ordering::Relaxed) && !s.takes.is_empty() && s.takes.iter().all(|t| t.lossless && !t.live)
            })
        });
        let start = first_plugin(&ben, |p| p.shared.snapshot.lock().takes[0].start_secs);
        wait("Ben's track is quiet with the take over", 5, || peak(&ben) < 0.01);

        // Ben plays his transport across the take, as a producer would.
        ben.pos.store(((start + 0.5) * 44_100.0) as i64, Ordering::Relaxed);
        ben.playing.store(true, Ordering::Relaxed);
        wait("Ben plays the take from his timeline", 5, || peak(&ben) > 0.1);
        first_plugin(&ben, |p| {
            // No dropouts while the virtual drivers keep time. A driver that misses a
            // deadline (the machine stalled) skips ahead, as a real one glitches, and the
            // stream it feeds drops out once; farwire mustn't add any of its own.
            let (a, b) = (ana.xruns.load(Ordering::Relaxed), ben.xruns.load(Ordering::Relaxed));
            let dropouts = p.shared.underruns.load(Ordering::Relaxed);
            assert!(dropouts <= a + b, "{dropouts} live dropouts at Ben, more than the virtual drivers' missed deadlines (Ana {a}, Ben {b})");
            if a + b > 0 {
                eprintln!("the virtual drivers missed deadlines (Ana {a}, Ben {b}); {dropouts} live dropouts at Ben");
            }
            assert_eq!(p.shared.snapshot.lock().takes[0].author, "Ana");
        });
        app.remove_daw(ana.id);
        app.remove_daw(ben.id);
    }

    fn keys_track<T>(d: &Daw, f: impl FnOnce(&super::super::daw::Track) -> T) -> T {
        let m = d.mixer.lock();
        f(m.tracks.iter().find(|t| t.instrument).expect("starter DAWs have a keys track"))
    }

    /// Ana's keyboard plays the instrument in Ben's DAW: live while she plays, then from
    /// the finished take when Ben runs his transport.
    #[test]
    fn a_keyboard_in_one_daw_plays_the_instrument_in_another() {
        let _turn = one_at_a_time();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || farwire::net::run_relay(listener, None));

        let app = App::new(relay, 48_000, 256);
        let ana = app.add_starter_daw();
        let ben = app.add_starter_daw();
        let (ana_d, ana_keys) = (ana.id.to_string(), keys_track(&ana, |t| t.id).to_string());
        let ben_keys_plugin = keys_track(&ben, |t| t.plugins[0].id);
        app.session_for_all(None, "test").unwrap();

        // Arming Ana's Send MIDI makes her MIDI channel; Ben's Receive MIDI picks it up.
        let ana_plugin = keys_track(&ana, |t| t.plugins[0].id).to_string();
        wait("Ben's instrument follows Ana's keys", 15, || {
            let _ = app.route("POST", &["daws", &ana_d, "plugins", &ana_plugin], &json!({"record": true}));
            app.follow_channels();
            keys_track(&ben, |t| t.plugins[0].config.read().receive_midi_in_room().is_some())
        });
        wait("Ana's take is live at Ben's", 10, || keys_track(&ben, |t| t.plugins[0].shared.live_midi_active.load(Ordering::Relaxed)));

        // Ana plays A4 on the on-screen keyboard; Ben's instrument sounds it.
        app.route("POST", &["daws", &ana_d, "tracks", &ana_keys], &json!({"keys": [[0x90, 69, 110]]})).unwrap();
        wait("Ben's instrument plays A4", 10, || keys_track(&ben, |t| t.sounding() == vec![69] && t.peak[0] > 0.02));
        keys_track(&ana, |t| assert_eq!(t.sounding(), vec![69], "Ana hears her own instrument too"));
        assert!(app.route("POST", &["daws", &ana_d, "tracks", &ana_keys], &json!({"keys": [[0xF8, 0, 0]]})).is_err(), "clock isn't a key");
        // Hold it a moment, as a player would: a note only a few milliseconds long in the
        // take can start and end between two looks at Ben's instrument on a slow machine.
        std::thread::sleep(Duration::from_millis(500));
        app.route("POST", &["daws", &ana_d, "tracks", &ana_keys], &json!({"keys": [[0x80, 69, 0]]})).unwrap();
        wait("Ben's A4 is let go", 10, || keys_track(&ben, |t| t.sounding().is_empty()));

        // Ana stops; the take is published. Ben's transport plays it back.
        app.route("POST", &["daws", &ana_d, "plugins", &ana_plugin], &json!({"record": false})).unwrap();
        wait("Ben has the finished take", 15, || {
            keys_track(&ben, |t| {
                let s = t.plugins[0].shared.snapshot.lock();
                !s.takes.is_empty() && s.takes.iter().all(|tk| tk.lossless && !tk.live) && !s.notes.is_empty()
            })
        });
        let start = keys_track(&ben, |t| t.plugins[0].shared.snapshot.lock().takes[0].start_secs);
        ben.pos.store((start * 48_000.0) as i64, Ordering::Relaxed);
        ben.playing.store(true, Ordering::Relaxed);
        wait("Ben's transport plays Ana's A4 from the take", 10, || keys_track(&ben, |t| t.sounding() == vec![69]));
        let state = app.state();
        let ben_json = state["daws"].as_array().unwrap().iter().find(|d| d["id"] == ben.id).unwrap().clone();
        let plugin = ben_json["tracks"].as_array().unwrap().iter().flat_map(|t| t["plugins"].as_array().unwrap().clone()).find(|p| p["id"] == ben_keys_plugin).unwrap();
        assert_eq!(plugin["mode"], "receive-midi");
        assert!(plugin["config"]["receive_channel"].is_string());
        app.remove_daw(ana.id);
        app.remove_daw(ben.id);
    }

    /// A plugin in a real DAW shows its session's invite link; pasting it into a DAW
    /// in the mixer puts that DAW in the same session, and the mixer shows the same
    /// session ID and code the plugin does.
    #[test]
    fn a_daw_joins_the_session_a_plugin_shows() {
        let _turn = one_at_a_time();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let relay = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || farwire::net::run_relay(listener, None));

        let app = App::new(relay, 48_000, 256);
        let ana = app.add_starter_daw();
        let ben = app.add_starter_daw();
        // Ana stands in for the plugin in your DAW: she starts a session.
        first_plugin(&ana, |p| p.shared.send(Cmd::CreateRoom("Mike's session".into())));
        let mut link = None;
        wait("Ana's session is up", 15, || {
            link = first_plugin(&ana, |p| p.shared.snapshot.lock().room.as_ref().filter(|r| r.is_member).and_then(|r| r.invite_link.clone()));
            link.is_some()
        });
        let link = link.unwrap();

        let ben_id = ben.id.to_string();
        assert!(app.route("POST", &["daws", &ben_id, "join"], &json!({"link": "not a link"})).is_err(), "nonsense is refused");
        app.route("POST", &["daws", &ben_id, "join"], &json!({ "link": link })).unwrap();

        let daw_state = |id: u32| app.state()["daws"].as_array().unwrap().iter().find(|d| d["id"] == id).unwrap().clone();
        wait("every instance in Ben's DAW is in Ana's session", 20, || {
            let m = ben.mixer.lock();
            m.tracks.iter().flat_map(|t| t.plugins.iter()).all(|p| p.shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.name == "Mike's session"))
        });
        let (a, b) = (daw_state(ana.id), daw_state(ben.id));
        assert_eq!(a["session"]["short_id"], b["session"]["short_id"], "both show the same session ID");
        assert!(b["session"]["short_id"].as_str().unwrap().len() >= 8);
        assert_eq!(b["identity"].as_str().unwrap().len(), 8, "Ben's DAW shows its ID");
        assert_ne!(a["identity"], b["identity"]);
        assert_eq!(b["pinned"], json!(link), "Ben's DAW remembers it was connected by hand");
        wait("the mixer lists Ana by her ID in Ben's session", 10, || {
            let b = daw_state(ben.id);
            b["session"]["members"].as_array().unwrap().iter().any(|m| m["id"] == a["identity"])
        });

        app.route("POST", &["daws", &ben_id, "follow"], &json!({})).unwrap();
        assert!(daw_state(ben.id)["pinned"].is_null());
    }

    // ------------------------------------------------ two computers, one public relay

    fn log(what: &str) {
        eprintln!("[e2e {:>8.1}s] {what}", e2e_clock().elapsed().as_secs_f32());
    }

    fn e2e_clock() -> Instant {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    fn track_of<T>(d: &Daw, track: u32, f: impl FnOnce(&super::super::daw::Track) -> T) -> T {
        let m = d.mixer.lock();
        f(m.tracks.iter().find(|t| t.id == track).expect("track"))
    }

    fn plugin_of<T>(d: &Daw, plugin: u32, f: impl FnOnce(&Plugin) -> T) -> T {
        let m = d.mixer.lock();
        f(m.tracks.iter().flat_map(|t| t.plugins.iter()).find(|p| p.id == plugin).expect("plugin"))
    }

    fn arm(app: &Arc<App>, d: &Daw, plugin: u32, on: bool) {
        app.route("POST", &["daws", &d.id.to_string(), "plugins", &plugin.to_string()], &json!({ "record": on })).unwrap();
    }

    /// How long the host keeps both streams going once each side hears the other, so
    /// both measure the same stretch of live audio.
    const STATS_SECS: u64 = 20;

    /// How cleanly one computer receives a live stream through the relay, measured
    /// over a stretch of the test: the receiving plugin's gaps and skips, the virtual
    /// audio driver's missed deadlines (a stalled machine, not the network), and how
    /// long the relay takes to answer, asked every 2 seconds meanwhile.
    struct LiveStats {
        started: Instant,
        base: [u64; 3],
        pings: Arc<parking_lot::Mutex<Vec<f64>>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }

    impl LiveStats {
        fn counters(d: &Daw, plugin: u32) -> [u64; 3] {
            let (gaps, skips) = plugin_of(d, plugin, |p| (p.shared.underruns.load(Ordering::Relaxed), p.shared.live_catchups.load(Ordering::Relaxed)));
            [gaps, skips, d.xruns.load(Ordering::Relaxed)]
        }

        fn start(relay: &str, d: &Daw, plugin: u32) -> Self {
            let pings = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (relay, out, done) = (relay.to_string(), pings.clone(), stop.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    if let Ok(t) = farwire::net::Client::ping(&relay) {
                        out.lock().push(t.as_secs_f64() * 1000.0);
                    }
                    std::thread::sleep(Duration::from_secs(2));
                }
            });
            Self { started: Instant::now(), base: Self::counters(d, plugin), pings, stop }
        }

        /// Logs what was measured, and adds it to the CI run's summary page.
        fn report(self, who: &str, d: &Daw, plugin: u32) {
            self.stop.store(true, Ordering::Relaxed);
            let secs = self.started.elapsed().as_secs_f64();
            let now = Self::counters(d, plugin);
            let [gaps, skips, xruns] = [0, 1, 2].map(|i| now[i] - self.base[i]);
            let jitter_ms = plugin_of(d, plugin, |p| p.params.jitter_ms.load(Ordering::Relaxed));
            let mut pings = self.pings.lock().clone();
            pings.sort_by(|a, b| a.total_cmp(b));
            let relay_ms = match (pings.first(), pings.get(pings.len() / 2), pings.last()) {
                (Some(lo), Some(mid), Some(hi)) => format!("{lo:.0} / {mid:.0} / {hi:.0} ms ({} asks)", pings.len()),
                _ => "no answer".to_string(),
            };
            let per_min = |n: u64| n as f64 * 60.0 / secs.max(1.0);
            log(&format!(
                "live stats ({who}): {secs:.0} s received, {gaps} gaps ({:.1}/min), {skips} skips ({:.1}/min), {xruns} missed driver deadlines, jitter buffer {jitter_ms} ms, relay answers {relay_ms}",
                per_min(gaps),
                per_min(skips)
            ));
            if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(path) {
                    let _ = writeln!(
                        f,
                        "### Live audio through the relay: {who}\n\n\
                         | Received | Gaps (ran dry) | Skips (caught up) | Missed driver deadlines | Jitter buffer | Relay answers (min / median / max) |\n\
                         |---|---|---|---|---|---|\n\
                         | {secs:.0} s | {gaps} ({:.1}/min) | {skips} ({:.1}/min) | {xruns} | {jitter_ms} ms | {relay_ms} |\n\n\
                         Gaps and skips come from the network (or the relay); missed driver deadlines are this machine stalling.\n",
                        per_min(gaps),
                        per_min(skips)
                    );
                }
            }
        }
    }

    /// The relay on a free web host sleeps when nobody uses it; the first request wakes it.
    fn wake(relay: &str) {
        log(&format!("waking {relay}"));
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            match farwire::net::Client::ping(relay) {
                Ok(t) => return log(&format!("the relay answers ({} ms)", t.as_millis())),
                Err(e) => assert!(Instant::now() < deadline, "the relay at {relay} doesn't answer: {e}"),
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    /// Two computers in one session through a relay on the internet, the way two
    /// producers would use it. CI runs this on two machines at once (Linux hosts,
    /// Windows or macOS joins) against farwire's public relay, with the same
    /// `FARWIRE_E2E_RELAY` and `FARWIRE_E2E_CODE` (10 digits) on both and
    /// `FARWIRE_E2E_ROLE` set to `host` on one and `guest` on the other. Without
    /// those, there's nothing to do.
    ///
    /// The host starts a session and claims the code; the guest joins with the code
    /// and the host lets it in. Then each sends the other audio, the host plays a
    /// keyboard, and the guest hears both live, then from the finished takes on its
    /// own timeline. The guest reports how far it got by renaming its channel, which
    /// the host sees through the session.
    #[test]
    fn two_computers_through_a_public_relay() {
        let (Ok(relay), Ok(role), Ok(code)) =
            (std::env::var("FARWIRE_E2E_RELAY"), std::env::var("FARWIRE_E2E_ROLE"), std::env::var("FARWIRE_E2E_CODE"))
        else {
            return;
        };
        let code = farwire::room::normalize_code(&code).expect("FARWIRE_E2E_CODE should be 10 digits");
        // How long to wait for the other computer, which may still be building.
        let minutes: u64 = std::env::var("FARWIRE_E2E_MINUTES").ok().and_then(|m| m.parse().ok()).unwrap_or(40);
        e2e_clock();
        wake(&relay);
        match role.as_str() {
            "host" => e2e_host(&relay, &code, minutes),
            "guest" => e2e_guest(&relay, &code, minutes),
            other => panic!("FARWIRE_E2E_ROLE should be host or guest, not {other}"),
        }
    }

    fn e2e_host(relay: &str, code: &str, minutes: u64) {
        let app = App::new(relay.to_string(), 48_000, 256);
        let ana = app.add_daw(None, Some("Ana (host)"), None, None);
        let guitar = ana.add_track("Guitar", Source::Tone { freq: 220.0, level_db: -12.0 });
        let guitar_p = ana.add_plugin(guitar, Mode::Send).unwrap();
        let keys = ana.add_track_with("Keys", Source::Silence, true);
        let keys_p = ana.add_plugin(keys, Mode::SendMidi).unwrap();
        let back = ana.add_track("From the guest", Source::Silence);
        ana.add_plugin(back, Mode::Receive).unwrap();
        app.session_for_all(Some(ana.id), "Two computers (CI)").unwrap();
        let room_hex = plugin_of(&ana, guitar_p, |p| p.config.read().room.clone());
        let room_id = farwire::room::parse_room_hex(&room_hex).expect("the session has a room");
        log(&format!("session {} started", &room_hex[..8]));

        // The code the guest knows, pointing at this session.
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match farwire::net::Client::register(relay, code, room_id) {
                Ok(true) => break,
                Ok(false) => panic!("code {code} is already taken on the relay"),
                Err(e) => assert!(Instant::now() < deadline, "couldn't claim the code: {e}"),
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        log(&format!("code {code} claimed; waiting for the guest"));

        let host = plugin_of(&ana, guitar_p, |p| p.shared.clone());
        let channel_named = |what: &str| host.snapshot.lock().channels.iter().any(|c| !c.mine && c.name.contains(what));
        let mut admitted = std::collections::HashSet::new();
        let mut admit = || {
            let knocks = host.snapshot.lock().room.as_ref().map(|r| r.knocks.clone()).unwrap_or_default();
            for (actor, name) in knocks {
                if admitted.insert(actor) {
                    log(&format!("letting in {name}"));
                    host.send(Cmd::Admit(actor));
                }
            }
        };
        wait("the guest knocks and is let in", minutes * 60, || {
            admit();
            host.snapshot.lock().room.as_ref().map_or(false, |r| r.members.len() >= 2)
        });
        log("the guest is in; recording guitar and keys");

        // Play: guitar into the session, and A4 on the keyboard, on for 600 ms in every second.
        arm(&app, &ana, guitar_p, true);
        arm(&app, &ana, keys_p, true);
        ana.playing.store(true, Ordering::Relaxed);
        let ana_d = ana.id.to_string();
        let keys_s = keys.to_string();
        let mut down = false;
        let mut next_key = Instant::now();
        let mut play_keys = |stop: bool| {
            if stop || Instant::now() >= next_key {
                let on = !down && !stop;
                if down || on {
                    let msg = if on { [0x90, 69, 110] } else { [0x80, 69, 0] };
                    app.route("POST", &["daws", &ana_d, "tracks", &keys_s], &json!({ "keys": [msg] })).unwrap();
                }
                down = on;
                next_key = Instant::now() + Duration::from_millis(if on { 600 } else { 400 });
            }
        };
        let mut heard_guest = false;
        wait("the guest hears the guitar and keys live", 180, || {
            admit();
            app.follow_channels();
            play_keys(false);
            if !heard_guest && track_of(&ana, back, |t| t.peak[0]) > 0.05 {
                heard_guest = true;
                log("the host hears the guest's audio live");
            }
            channel_named("heard live")
        });
        log("the guest heard it live");
        wait("the host hears the guest's audio", 30, || {
            app.follow_channels();
            play_keys(false);
            heard_guest |= track_of(&ana, back, |t| t.peak[0]) > 0.05;
            heard_guest
        });
        // Keep both streams going a while, measuring how cleanly the guest's arrives;
        // the guest measures the guitar meanwhile. The takes hold many notes too.
        log(&format!("both hear each other; measuring live audio for {STATS_SECS} s"));
        let back_p = track_of(&ana, back, |t| t.plugins[0].id);
        let stats = LiveStats::start(relay, &ana, back_p);
        let more = Instant::now() + Duration::from_secs(STATS_SECS);
        while Instant::now() < more {
            app.follow_channels();
            play_keys(false);
            std::thread::sleep(Duration::from_millis(20));
        }
        stats.report("host (receiving the guest's audio)", &ana, back_p);
        log("finishing the takes");
        play_keys(true);
        arm(&app, &ana, guitar_p, false);
        arm(&app, &ana, keys_p, false);
        ana.playing.store(false, Ordering::Relaxed);
        wait("the guest plays the finished takes", 300, || channel_named("played takes"));
        log("the guest played the takes from its timeline; done");
        app.remove_daw(ana.id);
    }

    fn e2e_guest(relay: &str, code: &str, minutes: u64) {
        // Another computer, another audio setup.
        let app = App::new(relay.to_string(), 44_100, 128);
        let ben = app.add_daw(None, Some("Ben (guest)"), None, None);
        let remote = ben.add_track("Remote", Source::Silence);
        let remote_p = ben.add_plugin(remote, Mode::Receive).unwrap();
        let rkeys = ben.add_track_with("Remote keys", Source::Silence, true);
        let rkeys_p = ben.add_plugin(rkeys, Mode::ReceiveMidi).unwrap();
        let reply = ben.add_track("Reply", Source::Tone { freq: 330.0, level_db: -12.0 });
        let reply_p = ben.add_plugin(reply, Mode::Send).unwrap();
        let plugins = [remote_p, rkeys_p, reply_p];

        log(&format!("looking up code {code}"));
        wait("the host's code is on the relay", minutes * 60, || {
            let found = matches!(farwire::net::Client::lookup(relay, code), Ok(Some(_)));
            if !found {
                std::thread::sleep(Duration::from_secs(2));
            }
            found
        });
        log("found the session; joining with the code");
        for p in plugins {
            plugin_of(&ben, p, |p| p.shared.send(Cmd::Join(code.to_string())));
        }
        wait("the host lets the guest in", 300, || {
            plugins.iter().all(|p| plugin_of(&ben, *p, |p| p.shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member)))
        });
        log("in the session; sending audio back");
        arm(&app, &ben, reply_p, true);
        ben.playing.store(true, Ordering::Relaxed);

        let (mut tone, mut key) = (false, false);
        wait("the guest hears the host's guitar and keys live", 180, || {
            app.follow_channels();
            if !tone && track_of(&ben, remote, |t| t.peak[0]) > 0.05 {
                tone = true;
                log("hearing the host's guitar live");
            }
            if !key && track_of(&ben, rkeys, |t| t.sounding() == vec![69]) {
                key = true;
                log("hearing the host's A4 live");
            }
            tone && key
        });
        plugin_of(&ben, reply_p, |p| p.shared.send(Cmd::RenameOwn("Ben: heard live".into())));
        // Measure the guitar stream until the host ends the take.
        let stats = LiveStats::start(relay, &ben, remote_p);
        wait("the host's guitar take ends", 300, || {
            app.follow_channels();
            !plugin_of(&ben, remote_p, |p| p.shared.live_active.load(Ordering::Relaxed))
        });
        stats.report("guest (receiving the host's guitar)", &ben, remote_p);

        let finished = |p: &Plugin, midi: bool| {
            let s = p.shared.snapshot.lock();
            let live = if midi { &p.shared.live_midi_active } else { &p.shared.live_active };
            !live.load(Ordering::Relaxed) && !s.takes.is_empty() && s.takes.iter().all(|t| t.lossless && !t.live) && (!midi || !s.notes.is_empty())
        };
        wait("the guest has the host's finished takes", 300, || {
            plugin_of(&ben, remote_p, |p| finished(p, false)) && plugin_of(&ben, rkeys_p, |p| finished(p, true))
        });
        log("have both finished takes");
        // Stop, and let what was heard live die away, so only the takes can sound next.
        ben.playing.store(false, Ordering::Relaxed);
        wait("the guest's tracks go quiet", 10, || {
            track_of(&ben, remote, |t| t.peak[0]) < 0.01 && track_of(&ben, rkeys, |t| t.sounding().is_empty())
        });
        log("quiet; playing the takes from the timeline");
        let start = plugin_of(&ben, remote_p, |p| p.shared.snapshot.lock().takes[0].start_secs);
        let midi_start = plugin_of(&ben, rkeys_p, |p| p.shared.snapshot.lock().takes[0].start_secs);
        ben.pos.store((start.min(midi_start) * 44_100.0) as i64, Ordering::Relaxed);
        ben.playing.store(true, Ordering::Relaxed);
        let (mut tone, mut key) = (false, false);
        wait("the guest plays the guitar and keys takes", 20, || {
            tone |= track_of(&ben, remote, |t| t.peak[0]) > 0.05;
            key |= track_of(&ben, rkeys, |t| t.sounding() == vec![69]);
            tone && key
        });
        plugin_of(&ben, rkeys_p, |p| assert_eq!(p.shared.snapshot.lock().takes[0].author, "Ana (host)"));
        plugin_of(&ben, reply_p, |p| p.shared.send(Cmd::RenameOwn("Ben: played takes".into())));
        // Give the rename time to reach the host before leaving.
        std::thread::sleep(Duration::from_secs(5));
        log("done");
        app.remove_daw(ben.id);
    }
}
