//! The development environment the plugin starts inside the DAW.
//!
//! One per DAW process, shared by every farwire instance in it:
//!
//! * a relay on this machine (127.0.0.1:7447, or a free port), so a session works
//!   with nothing else running;
//! * the virtual mixer from `cargo dev`, served on http://127.0.0.1:7460/ (or the
//!   next free port), with one virtual DAW: a second producer whose DAW has farwire
//!   on four tracks (send a tone, send a keyboard, receive audio, play an instrument);
//! * the glue: an instance with no session of its own joins the dev session (the
//!   first one starts it), and the virtual DAW joins whatever session your instances
//!   are in on this relay, so what you send it hears and what it sends you hear.
//!
//! A session on another relay (a real meeting) is left alone: the virtual DAW joins
//! it only when you click "Add the virtual DAW" in the plugin window.
//!
//! `FARWIRE_DEV=0` turns all of this off.

use crate::devserver::{self, api::App, daw::{Daw, Source}};
use crate::shared::{Cmd, Config, Mode, Shared};
use parking_lot::{Mutex, RwLock};
use std::net::TcpListener;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

pub const RELAY_PORT: u16 = 7447;
pub const MIXER_PORT: u16 = 7460;
pub const SESSION_NAME: &str = "Dev session";

pub struct DevEnv {
    /// Where the local relay listens, as instances dial it.
    pub relay: String,
    /// The virtual mixer in a browser.
    pub url: String,
    pub app: Arc<App>,
    instances: Mutex<Vec<Instance>>,
    /// The dev session's invite link, once an instance has started it.
    dev_link: Mutex<Option<String>>,
    /// The virtual DAW and the room it was last sent to.
    mirror: Mutex<Option<(Arc<Daw>, String)>>,
    /// A session on another relay that someone asked the virtual DAW to join.
    invited: Mutex<Option<String>>,
    /// Virtual DAW senders already asked to make their channel in a session.
    asked_channel: Mutex<std::collections::HashSet<(u32, u32, String)>>,
}

struct Instance {
    shared: Weak<Shared>,
    config: Weak<RwLock<Config>>,
    /// Had no session of its own when it started, so it goes in the dev session.
    auto: bool,
    /// Already sent to the dev session (or asked to start it); not again, so
    /// leaving it sticks.
    placed: bool,
    /// When this instance was asked to start the dev session.
    started_session: Option<Instant>,
    /// The instance's mode, as the DAW has it now.
    mode: ModeFn,
    /// The session (room id) and mode it was last given a channel to play in, so a
    /// channel picked by hand, or none, is left alone after that.
    picked: Option<(String, Mode)>,
}

pub type ModeFn = Box<dyn Fn() -> Mode + Send + Sync>;

static ENV: OnceLock<Option<Arc<DevEnv>>> = OnceLock::new();

/// On unless `FARWIRE_DEV` is `0`, `off` or `false`.
pub fn enabled() -> bool {
    !matches!(std::env::var("FARWIRE_DEV").map(|v| v.trim().to_ascii_lowercase()).as_deref(), Ok("0" | "off" | "false" | "no"))
}

/// The dev environment, started on first use. None when it's turned off or couldn't start.
pub fn get() -> Option<Arc<DevEnv>> {
    ENV.get_or_init(|| if enabled() { start().map_err(|e| eprintln!("farwire: dev environment: {e}")).ok() } else { None }).clone()
}

/// The dev environment if it's running, without starting it.
pub fn running() -> Option<Arc<DevEnv>> {
    ENV.get().cloned().flatten()
}

fn start() -> Result<Arc<DevEnv>, String> {
    // The relay keeps sessions on disk, so a saved project finds its session again
    // after the DAW restarts. Another DAW on this machine may already run it.
    let relay = match TcpListener::bind(("127.0.0.1", RELAY_PORT)).or_else(|_| {
        if std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], RELAY_PORT).into(), Duration::from_millis(300)).is_ok() {
            Err(())
        } else {
            TcpListener::bind(("127.0.0.1", 0)).map_err(|_| ())
        }
    }) {
        Ok(listener) => {
            let addr = listener.local_addr().map_err(|e| e.to_string())?;
            let dir = dirs::data_local_dir().map(|d| d.join("farwire").join("dev-relay"));
            std::thread::Builder::new().name("farwire-dev-relay".into()).spawn(move || farwire::net::run_relay(listener, dir)).map_err(|e| e.to_string())?;
            addr.to_string()
        }
        // Something answers on the port: another DAW's dev relay.
        Err(()) => format!("127.0.0.1:{RELAY_PORT}"),
    };
    let app = App::new(relay.clone(), 48_000, 256);
    let port = devserver::serve(app.clone(), MIXER_PORT)?;
    devserver::follow_forever(app.clone());
    let env = Arc::new(DevEnv {
        relay,
        url: format!("http://127.0.0.1:{port}/"),
        app,
        instances: Mutex::new(Vec::new()),
        dev_link: Mutex::new(None),
        mirror: Mutex::new(None),
        invited: Mutex::new(None),
        asked_channel: Mutex::default(),
    });
    let weak = Arc::downgrade(&env);
    std::thread::Builder::new()
        .name("farwire-dev-env".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            match weak.upgrade() {
                Some(env) => env.tick(),
                None => return,
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(env)
}

impl DevEnv {
    /// Called when a farwire instance starts. A fresh one (no relay and no session in
    /// the project, and `joining` false: nothing like `FARWIRE_JOIN` sent it anywhere)
    /// goes in the dev session. Any other keeps the session it was given, even on a
    /// relay at the dev relay's address.
    /// `mode` reads the instance's mode, so a Receive instance in a session on the local
    /// relay can be given the Virtual DAW's channel to play.
    pub fn register(&self, shared: &Arc<Shared>, config: &Arc<RwLock<Config>>, joining: bool, mode: ModeFn) {
        let mut list = self.instances.lock();
        list.retain(|i| i.shared.strong_count() > 0);
        if list.iter().any(|i| i.shared.ptr_eq(&Arc::downgrade(shared))) {
            return; // the DAW activated it again
        }
        let auto = !joining && {
            let c = config.read();
            c.room.trim().is_empty() && c.relay.trim().is_empty()
        };
        list.push(Instance { shared: Arc::downgrade(shared), config: Arc::downgrade(config), auto, placed: false, started_session: None, mode, picked: None });
    }

    /// True when `relay` is this environment's relay.
    pub fn is_local(&self, relay: &str) -> bool {
        let r = relay.trim();
        r == self.relay || (r.starts_with("localhost:") && r.ends_with(&format!(":{}", self.relay.rsplit(':').next().unwrap_or(""))))
    }

    /// The virtual DAW, if there is one.
    pub fn virtual_daw(&self) -> Option<Arc<Daw>> {
        self.mirror.lock().as_ref().map(|(d, _)| d.clone())
    }

    /// The invite link of the session the virtual DAW was last sent to.
    pub fn virtual_daw_link(&self) -> Option<String> {
        self.mirror.lock().as_ref().map(|(_, link)| link.clone()).filter(|l| !l.is_empty())
    }

    /// Has the virtual DAW join the session behind this invite link, even on another relay.
    pub fn invite_virtual_daw(&self, link: &str) {
        *self.invited.lock() = Some(link.to_string());
    }

    fn live(&self) -> Vec<(Arc<Shared>, Arc<RwLock<Config>>)> {
        let mut list = self.instances.lock();
        list.retain(|i| i.shared.strong_count() > 0);
        list.iter().filter_map(|i| Some((i.shared.upgrade()?, i.config.upgrade()?))).collect()
    }

    fn tick(&self) {
        self.place_instances();
        self.follow_with_virtual_daw();
        self.pick_channels();
    }

    /// A Receive or Receive MIDI instance in a session on the local relay with no channel
    /// to play gets one of its kind, the Virtual DAW's if it has one: so keys played in
    /// the virtual mixer reach your DAW without picking anything. Once per session and
    /// mode; after that a choice made in the window stands.
    fn pick_channels(&self) {
        let person = self.virtual_daw().map(|d| d.person.clone());
        let mut list = self.instances.lock();
        for i in list.iter_mut() {
            let (Some(shared), Some(config)) = (i.shared.upgrade(), i.config.upgrade()) else { continue };
            let mode = (i.mode)();
            if mode.is_send() {
                continue;
            }
            let (room, relay, has) = {
                let c = config.read();
                (c.room.clone(), c.relay.clone(), c.channel_for(mode).is_some())
            };
            if has || room.is_empty() || !self.is_local(&relay) || i.picked.as_ref() == Some(&(room.clone(), mode)) {
                continue;
            }
            let pick = {
                let snap = shared.snapshot.lock();
                if !snap.room.as_ref().map_or(false, |r| r.is_member) {
                    continue;
                }
                let theirs: Vec<_> = snap.channels.iter().filter(|c| !c.mine && c.midi == mode.is_midi()).collect();
                theirs.iter().find(|c| Some(&c.owner) == person.as_ref()).or(theirs.first()).map(|c| c.id)
            };
            if let Some(ch) = pick {
                config.write().set_channel_for(mode, Some(ch));
                i.picked = Some((room, mode));
            }
        }
    }

    /// Puts instances that have no session in the dev session; the first starts it.
    fn place_instances(&self) {
        // A dev session this DAW started that's still going.
        let live = self.live();
        let link = live.iter().find_map(|(s, c)| {
            let snap = s.snapshot.lock();
            let room = snap.room.as_ref()?;
            (room.is_member && room.name == SESSION_NAME && self.is_local(&c.read().relay)).then(|| room.invite_link.clone()).flatten()
        });
        if link.is_some() {
            *self.dev_link.lock() = link;
        }
        let link = self.dev_link.lock().clone();
        let mut list = self.instances.lock();
        // Someone is starting it: give them a moment before another instance tries.
        let starting = list.iter().any(|i| {
            i.started_session.map_or(false, |t| t.elapsed() < Duration::from_secs(10))
                && i.config.upgrade().map_or(false, |c| c.read().room.trim().is_empty() || self.is_local(&c.read().relay))
                && i.shared.strong_count() > 0
        });
        let mut start_one = !starting && link.is_none();
        for i in list.iter_mut().filter(|i| i.auto && !i.placed) {
            let (Some(shared), Some(config)) = (i.shared.upgrade(), i.config.upgrade()) else { continue };
            if !config.read().room.trim().is_empty() {
                i.placed = true; // joined something by hand first
                continue;
            }
            match &link {
                Some(l) => {
                    shared.send(Cmd::Join(l.clone()));
                    i.placed = true;
                }
                None if start_one => {
                    config.write().relay = self.relay.clone();
                    shared.send(Cmd::CreateRoom(SESSION_NAME.into()));
                    i.placed = true;
                    i.started_session = Some(Instant::now());
                    start_one = false;
                }
                None => {}
            }
        }
    }

    /// Keeps the virtual DAW in the session this DAW's instances are in: any session
    /// on the local relay, or one someone invited it to.
    fn follow_with_virtual_daw(&self) {
        let target = self.invited.lock().clone().or_else(|| {
            self.live().iter().find_map(|(s, c)| {
                let snap = s.snapshot.lock();
                let room = snap.room.as_ref()?;
                (room.is_member && self.is_local(&c.read().relay)).then(|| room.invite_link.clone()).flatten()
            })
        });
        let Some(link) = target else {
            self.app.linked.lock().clear();
            return;
        };
        let session = self.live().iter().find_map(|(s, _)| s.snapshot.lock().room.as_ref().filter(|r| r.is_member).map(|r| (r.name.clone(), r.members.iter().find(|m| m.is_me).map(|m| m.name.clone()))));
        *self.app.linked.lock() = match session {
            Some((name, Some(me))) => format!("Linked with your DAW: {me} in \u{201c}{name}\u{201d}"),
            Some((name, None)) => format!("Linked with your DAW in \u{201c}{name}\u{201d}"),
            None => "Linked with your DAW".into(),
        };
        let mut mirror = self.mirror.lock();
        if mirror.is_none() {
            *mirror = Some((self.add_virtual_daw(), String::new()));
        }
        let (daw, joined) = mirror.as_mut().expect("just set");
        if let Some(by_hand) = self.app.pinned.lock().get(&daw.id) {
            // Someone connected it to a session by hand in the mixer. Remember that, so
            // it comes back to your DAW's session when they let it follow again.
            *joined = by_hand.clone();
            return;
        }
        if *joined == link {
            // Once in, its senders make their channels, so you can pick them right away.
            for t in daw.mixer.lock().tracks.iter() {
                for p in &t.plugins {
                    let mode = p.params.mode();
                    let member = p.shared.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member);
                    if mode.is_send() && member && p.config.read().channel_for(mode).is_none() && self.asked_channel.lock().insert((daw.id, p.id, link.clone())) {
                        p.shared.send(Cmd::NewOwnChannel);
                    }
                }
            }
            return;
        }
        for t in daw.mixer.lock().tracks.iter() {
            for p in &t.plugins {
                p.config.write().clear_channels();
                p.shared.send(Cmd::Join(link.clone()));
            }
        }
        *joined = link;
    }

    /// A second producer's DAW with farwire on four tracks, so whatever you send it
    /// plays and whatever you listen for it can send.
    fn add_virtual_daw(&self) -> Arc<Daw> {
        let daw = self.app.add_daw(Some("Virtual DAW"), Some("Virtual producer"), None, None);
        let t = daw.add_track("Guitar (tone)", Source::Tone { freq: 220.0, level_db: -12.0 });
        let _ = daw.add_plugin(t, Mode::Send);
        let k = daw.add_track_with("Keys", Source::Silence, true);
        let _ = daw.add_plugin(k, Mode::SendMidi);
        // Armed, so the mixer's keyboard plays live to your DAW straight away.
        if let Some(t) = daw.mixer.lock().tracks.iter().find(|t| t.id == k) {
            for p in &t.plugins {
                p.params.record.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let r = daw.add_track("From your DAW", Source::Silence);
        let _ = daw.add_plugin(r, Mode::Receive);
        let i = daw.add_track_with("Piano (your MIDI)", Source::Silence, true);
        let _ = daw.add_plugin(i, Mode::ReceiveMidi);
        daw
    }
}
