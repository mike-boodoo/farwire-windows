//! Playing with other computers: the dev session opened to the network, moved to a
//! public relay (over TLS), and brought back, with everyone following it.

use farwire::crdt::Identity;
use farwire::net::{Client, Relay};
use farwire::peer::{Peer, RoomStatus};
use farwire::room::{self, JoinTarget};
use farwire_plugin::devenv::{self, Share};
use farwire_plugin::host::Running;
use farwire_plugin::shared::{Cmd, Config, Mode, Shared};
use parking_lot::RwLock;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A public relay on this machine with TLS, as `tls://localhost:port`.
fn public_relay() -> String {
    let (config, pem) = farwire::feature::tls_self_signed(&["localhost".into()]).unwrap();
    farwire::tls::trust_relay_certificate(&pem).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let relay = Relay::new(None);
    std::thread::spawn(move || relay.serve(listener, Some(farwire::tls::ServerTls::from_config(config))));
    format!("tls://localhost:{port}")
}

/// Someone on another computer joins with the invite link and waits until they see the
/// channels named.
fn someone_else_joins(link: &str, name: &str, channels: &[&str]) -> (Peer, Client) {
    let Ok(JoinTarget::Invite(invite)) = room::parse_join(link) else { panic!("not an invite link: {link}") };
    let mut peer = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    let mut net = Client::connect(&invite.relay, &room::room_hex(&invite.room)).expect("reach the relay in the link");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        net.sync(&mut peer).unwrap();
        peer.ensure_membership(name);
        net.sync(&mut peer).unwrap();
        let seen: Vec<String> = peer.session.channels.values().map(|ch| ch.name.value.clone()).collect();
        if peer.room_status() == RoomStatus::Member && channels.iter().all(|c| seen.iter().any(|s| s == c)) {
            break;
        }
        assert!(Instant::now() < deadline, "{name} joining at {}: {:?}, channels {seen:?}, wanted {channels:?}", invite.relay, peer.room_status());
        std::thread::sleep(Duration::from_millis(50));
    }
    (peer, net)
}

fn link_of(shared: &Shared) -> String {
    shared.snapshot.lock().room.as_ref().and_then(|r| r.invite_link.clone()).unwrap_or_default()
}

fn virtual_daw_relays(dev: &devenv::DevEnv) -> Vec<String> {
    let daw = dev.virtual_daw().expect("a virtual DAW");
    let mixer = daw.mixer.lock();
    mixer.tracks.iter().flat_map(|t| t.plugins.iter()).map(|p| p.config.read().relay.clone()).collect()
}

fn set_share(dev: &Arc<devenv::DevEnv>, to: Share) {
    dev.set_share(to);
    wait(&format!("sharing to change to {to:?}"), 60, || !dev.share_busy());
}

#[test]
fn the_dev_session_opens_to_the_network_then_the_internet_and_comes_back() {
    let dir = std::env::temp_dir().join(format!("farwire-sharing-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("FARWIRE_SETTINGS", dir.join("settings.txt"));
    std::env::set_var("FARWIRE_LAN_IP", "127.0.0.1");
    // No public relay at first, not even the built-in one.
    std::env::set_var("FARWIRE_PUBLIC_RELAY", "");

    let dev = devenv::get().expect("the dev environment starts");
    assert_eq!(dev.share(), Share::ThisComputer);

    // Ana's DAW, from a fresh project: she lands in the dev session with the virtual DAW.
    let ana = Shared::new();
    let ana_cfg = Arc::new(RwLock::new(Config { display_name: "Ana".into(), channel_name: "Ana: vocals".into(), ..Config::default() }));
    let _run = Running::start(ana.clone(), ana_cfg.clone(), Box::new(|| Mode::Send), Identity::generate(), 48_000, 256).unwrap();
    dev.register(&ana, &ana_cfg, false, Box::new(|| Mode::Send));
    wait("Ana in the dev session with the virtual producer", 30, || {
        ana.snapshot.lock().room.as_ref().map_or(false, |r| r.is_member && r.members.iter().any(|m| m.name == "Virtual producer"))
    });
    ana.send(Cmd::NewOwnChannel);
    wait("Ana's channel", 20, || ana.snapshot.lock().channels.iter().any(|c| c.mine));
    let ana_channel = ana.snapshot.lock().channels.iter().find(|c| c.mine).map(|c| c.name.clone()).unwrap();
    assert!(link_of(&ana).starts_with("farwire://127.0.0.1:"), "{}", link_of(&ana));

    // Anyone, without a public relay set: nothing moves, and the window says why.
    set_share(&dev, Share::Internet);
    assert_eq!(dev.share(), Share::ThisComputer);
    assert!(dev.share_status().contains("public relay"), "{}", dev.share_status());

    // My network: the same relay, reachable at this computer's network address.
    set_share(&dev, Share::Network);
    assert_eq!(dev.share(), Share::Network, "{}", dev.share_status());
    let door = dev.network_address().expect("open to the network");
    assert!(door.starts_with("127.0.0.1:") && !dev.is_local("127.0.0.1:1"), "{door}");
    wait("Ana's session to carry the network address", 20, || ana_cfg.read().relay == door && link_of(&ana).contains(&door));
    assert!(std::fs::read_to_string(dir.join("settings.txt")).unwrap().contains("share = network"));
    let (_ben, _ben_net) = someone_else_joins(&link_of(&ana), "Ben", &[&ana_channel, "Virtual producer: Guitar (tone)"]);
    wait("the virtual DAW to follow to the network address", 20, || virtual_daw_relays(&dev).iter().all(|r| *r == door));

    // Anyone: the session and its history move to the public relay, over TLS.
    let public = public_relay();
    assert!(farwire_plugin::settings::update(|s| s.public_relay = public.clone()));
    set_share(&dev, Share::Internet);
    assert_eq!(dev.share(), Share::Internet, "{}", dev.share_status());
    wait("Ana's session to move to the public relay", 20, || ana_cfg.read().relay == public && link_of(&ana).starts_with("farwires://localhost:"));
    wait("Ana to be connected there", 20, || {
        let s = ana.snapshot.lock();
        s.connected && s.room.as_ref().map_or(false, |r| r.is_member)
    });
    assert_eq!(dev.session_relay(), public);
    assert!(dev.network_address().is_none(), "the network door closes when it isn't needed");
    // Someone far away joins at the public relay and finds everything that happened before.
    let (cleo, _cleo_net) = someone_else_joins(&link_of(&ana), "Cleo", &[&ana_channel, "Virtual producer: Guitar (tone)", "Virtual producer: Keys"]);
    assert!(cleo.session.room.as_ref().unwrap().members.len() >= 4, "Ana, the virtual producer, Ben and Cleo");
    wait("the virtual DAW to follow to the public relay", 20, || virtual_daw_relays(&dev).iter().all(|r| *r == public));
    // The short code works there too: Ana's instance claims it again on the new relay.
    let code = ana.snapshot.lock().room.as_ref().and_then(|r| r.code.clone()).expect("a code");
    let room_id = room::parse_room_hex(ana_cfg.read().room.trim()).unwrap();
    wait("the code to work on the public relay", 20, || Client::lookup(&public, &code).ok().flatten() == Some(room_id));

    // This computer: back to the local relay, with what happened meanwhile.
    set_share(&dev, Share::ThisComputer);
    assert_eq!(dev.share(), Share::ThisComputer, "{}", dev.share_status());
    wait("Ana back on this computer's relay", 20, || dev.is_local(&ana_cfg.read().relay) && link_of(&ana).starts_with("farwire://127.0.0.1:"));
    let (_dana, _dana_net) = someone_else_joins(&link_of(&ana), "Dana", &[&ana_channel]);
    assert!(_dana.session.room.as_ref().unwrap().members.len() >= 5, "Cleo joined at the public relay, and that came back too");
    assert!(std::net::TcpStream::connect_timeout(&door.parse().unwrap(), Duration::from_millis(500)).is_err(), "nobody on the network can reach the relay now");

    let _ = std::fs::remove_dir_all(dir);
}
