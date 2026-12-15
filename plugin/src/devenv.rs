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
//! Who can join the dev session is a switch ([`Share`]):
//!
//! * this computer only (the relay listens on 127.0.0.1);
//! * computers on your network: the relay is also reachable at this computer's network
//!   address (port 7448), and invite links carry that address;
//! * anyone, through the public relay (see [`crate::settings`]): the session's history is
//!   copied there and every instance moves to it.
//!
//! `FARWIRE_DEV=0` turns all of this off.

use crate::devserver::{self, api::App, daw::{Daw, Source}};
use crate::shared::{Cmd, Config, Mode, Shared};
use farwire::net::{same_relay, RelayAddr};
use parking_lot::{Mutex, RwLock};
use std::net::{IpAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

pub const RELAY_PORT: u16 = 7447;
/// Where the dev relay is reachable from other computers on your network.
pub const NETWORK_PORT: u16 = 7448;
pub const MIXER_PORT: u16 = 7460;
pub const SESSION_NAME: &str = "Dev session";

/// Who can join the dev session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Share {
    ThisComputer,
    Network,
    Internet,
}

impl Share {
    pub const ALL: [Share; 3] = [Share::ThisComputer, Share::Network, Share::Internet];

    pub fn key(self) -> &'static str {
        match self {
            Share::ThisComputer => "this-computer",
            Share::Network => "network",
            Share::Internet => "internet",
        }
    }

    pub fn parse(s: &str) -> Share {
        Share::ALL.into_iter().find(|m| m.key() == s.trim()).unwrap_or(Share::ThisComputer)
    }

    pub fn label(self) -> &'static str {
        match self {
            Share::ThisComputer => "This computer",
            Share::Network => "My network",
            Share::Internet => "Anyone (internet)",
        }
    }
}

/// The dev relay, reachable from the network: a port on every interface that passes
/// connections through to the relay on 127.0.0.1.
struct NetworkDoor {
    /// `192.168.1.20:7448`, as other computers dial it.
    addr: String,
    stop: Arc<AtomicBool>,
    port: u16,
    open: Arc<Mutex<Vec<TcpStream>>>,
}

impl NetworkDoor {
    fn open(relay: &str) -> Result<Self, String> {
        let ip = network_ip().ok_or("this computer doesn't seem to be on a network")?;
        let listener = TcpListener::bind(("0.0.0.0", NETWORK_PORT))
            .or_else(|_| TcpListener::bind(("0.0.0.0", 0)))
            .map_err(|e| format!("can't open a port for the network: {e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let open: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
        let (stop2, open2, relay) = (stop.clone(), open.clone(), relay.to_string());
        std::thread::Builder::new()
            .name("farwire-dev-network".into())
            .spawn(move || {
                for conn in listener.incoming() {
                    if stop2.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(outside) = conn else { continue };
                    let Ok(inside) = TcpStream::connect(&relay) else { continue };
                    let _ = (outside.set_nodelay(true), inside.set_nodelay(true));
                    {
                        let mut list = open2.lock();
                        list.retain(|s| s.peer_addr().is_ok());
                        list.extend([outside.try_clone(), inside.try_clone()].into_iter().flatten());
                    }
                    pipe(&outside, &inside);
                    pipe(&inside, &outside);
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { addr: RelayAddr { tls: false, ws: false, host: ip.to_string(), port }.to_string(), stop, port, open })
    }

    fn close(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&([127, 0, 0, 1], self.port).into(), Duration::from_millis(300));
        for s in self.open.lock().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// Copies bytes one way until either side closes, then closes both.
fn pipe(from: &TcpStream, to: &TcpStream) {
    let (Ok(mut from), Ok(mut to)) = (from.try_clone(), to.try_clone()) else { return };
    let _ = std::thread::Builder::new().name("farwire-dev-pipe".into()).spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = from.shutdown(std::net::Shutdown::Both);
        let _ = to.shutdown(std::net::Shutdown::Both);
    });
}

/// This computer's address on its network (`FARWIRE_LAN_IP` overrides it). Asking the
/// system which address it would send from sends nothing.
pub fn network_ip() -> Option<IpAddr> {
    if let Some(ip) = std::env::var("FARWIRE_LAN_IP").ok().and_then(|v| v.trim().parse().ok()) {
        return Some(ip);
    }
    ["8.8.8.8:80", "192.168.0.1:80", "10.0.0.1:80"].iter().find_map(|probe| {
        let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
        sock.connect(probe).ok()?;
        let ip = sock.local_addr().ok()?.ip();
        (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
    })
}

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
    /// Who can join the dev session.
    share: Mutex<Share>,
    network: Mutex<Option<NetworkDoor>>,
    /// What the last change of `share` did, for the plugin window.
    share_status: Mutex<String>,
    /// A change of `share` is under way.
    moving: AtomicBool,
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
        share: Mutex::new(Share::ThisComputer),
        network: Mutex::new(None),
        share_status: Mutex::new(String::new()),
        moving: AtomicBool::new(false),
    });
    // Who could join last time: open the network door again. (Sessions already moved to
    // the public relay are saved in their projects with its address.)
    match Share::parse(&crate::settings::load().share) {
        Share::ThisComputer => {}
        Share::Network => match NetworkDoor::open(&env.relay) {
            Ok(door) => {
                *env.share_status.lock() = network_status(&door.addr);
                *env.network.lock() = Some(door);
                *env.share.lock() = Share::Network;
            }
            Err(e) => *env.share_status.lock() = format!("Couldn't share on your network: {e}"),
        },
        Share::Internet => {
            *env.share.lock() = Share::Internet;
            *env.share_status.lock() = internet_status();
        }
    }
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

    /// True when `relay` is this environment's relay, as this computer or the network reaches it.
    pub fn is_local(&self, relay: &str) -> bool {
        let r = relay.trim();
        if r.is_empty() {
            return false;
        }
        if same_relay(r, &self.relay) || self.network.lock().as_ref().map_or(false, |d| same_relay(r, &d.addr)) {
            return true;
        }
        match (RelayAddr::parse(r), RelayAddr::parse(&self.relay)) {
            (Ok(a), Ok(mine)) => a.is_loopback() && !a.tls && a.port == mine.port,
            _ => false,
        }
    }

    /// True for the dev session's relay: this environment's, or the public relay for the
    /// session named "Dev session" once it's shared with anyone.
    fn is_dev(&self, relay: &str, session_name: &str) -> bool {
        self.is_local(relay)
            || (session_name == SESSION_NAME && crate::settings::public_relay().map_or(false, |p| same_relay(relay, &p)))
    }

    /// Who can join the dev session now.
    pub fn share(&self) -> Share {
        *self.share.lock()
    }

    /// What sharing the dev session last did, or is doing.
    pub fn share_status(&self) -> String {
        self.share_status.lock().clone()
    }

    /// True while the dev session is moving.
    pub fn share_busy(&self) -> bool {
        self.moving.load(Ordering::Relaxed)
    }

    /// Where the network reaches the dev relay, while it's shared on the network.
    pub fn network_address(&self) -> Option<String> {
        self.network.lock().as_ref().map(|d| d.addr.clone())
    }

    /// The relay a new dev session starts on, given who can join.
    pub fn session_relay(&self) -> String {
        match self.share() {
            Share::ThisComputer => self.relay.clone(),
            Share::Network => self.network_address().unwrap_or_else(|| self.relay.clone()),
            Share::Internet => crate::settings::public_relay().unwrap_or_else(|| self.relay.clone()),
        }
    }

    /// Changes who can join the dev session (and every session on this computer's relay),
    /// in the background: opening a port, or copying the session to the public relay, takes
    /// a moment. `share_status` says how it went.
    pub fn set_share(self: &Arc<Self>, to: Share) {
        if self.moving.swap(true, Ordering::AcqRel) {
            return;
        }
        *self.share_status.lock() = match to {
            Share::ThisComputer => "Moving the session back to this computer…".into(),
            Share::Network => "Opening the session to your network…".into(),
            Share::Internet => "Moving the session to the public relay…".into(),
        };
        let env = self.clone();
        let _ = std::thread::Builder::new().name("farwire-dev-share".into()).spawn(move || {
            let status = match env.move_sessions(to) {
                Ok(s) => {
                    *env.share.lock() = to;
                    crate::settings::update(|s| s.share = to.key().into());
                    s
                }
                Err(e) => e,
            };
            *env.share_status.lock() = status;
            env.moving.store(false, Ordering::Release);
        });
    }

    fn move_sessions(&self, to: Share) -> Result<String, String> {
        let target = match to {
            Share::ThisComputer => self.relay.clone(),
            Share::Network => {
                let mut door = self.network.lock();
                if door.is_none() {
                    *door = Some(NetworkDoor::open(&self.relay).map_err(|e| format!("Couldn't share on your network: {e}"))?);
                }
                door.as_ref().map(|d| d.addr.clone()).expect("just opened")
            }
            Share::Internet => {
                let relay = crate::settings::public_relay().ok_or("Set the public relay's address first.")?;
                // A relay on a free web host sleeps when nobody uses it, and takes up to a
                // minute to wake.
                let started = Instant::now();
                loop {
                    match farwire::net::Client::ping(&relay) {
                        Ok(_) => break,
                        Err(e) if started.elapsed() > Duration::from_secs(90) => return Err(format!("Can't reach the public relay {relay}: {e}")),
                        Err(_) => {
                            *self.share_status.lock() = format!("Waking the public relay {relay}…");
                            std::thread::sleep(Duration::from_secs(3));
                        }
                    }
                }
                relay
            }
        };
        // Every dev session this DAW is in, and where it is now.
        let mut moving: Vec<(Arc<RwLock<Config>>, String, String)> = Vec::new();
        for (shared, config) in self.live() {
            let name = shared.snapshot.lock().room.as_ref().map(|r| r.name.clone()).unwrap_or_default();
            let (relay, room) = {
                let c = config.read();
                (c.relay.trim().to_string(), c.room.trim().to_string())
            };
            if !room.is_empty() && self.is_dev(&relay, &name) {
                moving.push((config, relay, room));
            }
        }
        // The virtual DAW's plugins go along with the session they're in.
        if let Some(daw) = self.virtual_daw() {
            if !self.app.pinned.lock().contains_key(&daw.id) {
                for t in daw.mixer.lock().tracks.iter() {
                    for p in &t.plugins {
                        let (relay, room) = {
                            let c = p.config.read();
                            (c.relay.trim().to_string(), c.room.trim().to_string())
                        };
                        if moving.iter().any(|(_, r, rm)| same_relay(r, &relay) && *rm == room) {
                            moving.push((p.config.clone(), relay, room));
                        }
                    }
                }
            }
        }
        // Copy each session's history to where it's going, unless it's the same relay
        // seen another way (this computer and the network reach the same one).
        let mut copied = std::collections::HashSet::new();
        for (_, from, room) in &moving {
            let same_store = self.is_local(from) == self.is_local(&target) && (self.is_local(from) || same_relay(from, &target));
            if !same_store && copied.insert((from.clone(), room.clone())) {
                farwire::net::copy_room(from, &target, room).map_err(|e| format!("Couldn't move the session to {target}: {e}"))?;
            }
        }
        for (config, _, _) in &moving {
            config.write().relay = target.clone();
        }
        if let Some((_, joined)) = self.mirror.lock().as_mut() {
            if let Ok(farwire::room::JoinTarget::Invite(mut invite)) = farwire::room::parse_join(joined) {
                if moving.iter().any(|(_, _, room)| *room == farwire::room::room_hex(&invite.room)) {
                    invite.relay = target.clone();
                    *joined = invite.to_link();
                }
            }
        }
        *self.dev_link.lock() = None;
        if to != Share::Network {
            if let Some(door) = self.network.lock().take() {
                door.close();
            }
        }
        Ok(match to {
            Share::ThisComputer => "Only this computer can join.".into(),
            Share::Network => network_status(&target),
            Share::Internet => internet_status(),
        })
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
            if has || room.is_empty() || i.picked.as_ref() == Some(&(room.clone(), mode)) {
                continue;
            }
            let pick = {
                let snap = shared.snapshot.lock();
                if !snap.room.as_ref().map_or(false, |r| r.is_member && self.is_dev(&relay, &r.name)) {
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
            (room.is_member && room.name == SESSION_NAME && self.is_dev(&c.read().relay, &room.name)).then(|| room.invite_link.clone()).flatten()
        });
        if link.is_some() {
            *self.dev_link.lock() = link;
        }
        let link = self.dev_link.lock().clone();
        let mut list = self.instances.lock();
        // Someone is starting it: give them a moment before another instance tries.
        let starting = list.iter().any(|i| {
            i.started_session.map_or(false, |t| t.elapsed() < Duration::from_secs(10))
                && i.config.upgrade().map_or(false, |c| c.read().room.trim().is_empty() || self.is_dev(&c.read().relay, SESSION_NAME))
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
                    config.write().relay = self.session_relay();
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
                (room.is_member && self.is_dev(&c.read().relay, &room.name)).then(|| room.invite_link.clone()).flatten()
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
        // The same session somewhere else (it moved): follow it there, keeping channels.
        let room_of = |l: &str| match farwire::room::parse_join(l) {
            Ok(farwire::room::JoinTarget::Invite(i)) => Some((i.room, i.relay)),
            _ => None,
        };
        if let (Some((now, _)), Some((next, relay))) = (room_of(joined), room_of(&link)) {
            if now == next {
                for t in daw.mixer.lock().tracks.iter() {
                    for p in &t.plugins {
                        p.config.write().relay = relay.clone();
                    }
                }
                *joined = link;
                return;
            }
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

fn network_status(addr: &str) -> String {
    format!("Computers on your network can join: invite links point at {addr}. If your computer asks, allow your DAW on private networks.")
}

fn internet_status() -> String {
    match crate::settings::public_relay() {
        Some(r) => format!("Anyone with the invite link or code can join, from anywhere, through {r}."),
        None => "Set the public relay's address to share with anyone.".into(),
    }
}
