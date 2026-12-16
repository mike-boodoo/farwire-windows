//! Public sessions through real plugin instances: the host lists a session, someone
//! else finds it and listens without being able to change it, the host takes it down;
//! and this computer's profile shows up for people browsing, and comes down again.

use farwire::crdt::Identity;
use farwire::net::{Client, Relay};
use farwire::peer::{Peer, RoomStatus};
use farwire::room::{self, JoinTarget};
use farwire_plugin::engine::timeline_of;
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

fn instance(name: &str, relay: &str, mode: Mode) -> (Arc<Shared>, Arc<RwLock<Config>>, Running) {
    let shared = Shared::new();
    let config = Arc::new(RwLock::new(Config { display_name: name.into(), relay: relay.into(), ..Config::default() }));
    let run = Running::start(shared.clone(), config.clone(), Box::new(move || mode), Identity::generate(), 48_000, 256).unwrap();
    (shared, config, run)
}

#[test]
fn a_public_session_can_be_found_and_listened_to_and_a_profile_shown() {
    let dir = std::env::temp_dir().join(format!("farwire-public-plugin-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var("FARWIRE_SETTINGS", dir.join("settings.txt"));
    // Keep this test's identity key out of the real settings folder (Linux).
    std::env::set_var("XDG_CONFIG_HOME", dir.join("config"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    std::env::set_var("FARWIRE_PUBLIC_RELAY", &relay);
    let r = Relay::new(Some(dir.join("relay")));
    std::thread::spawn(move || r.serve(listener, None));

    // Mike starts a session; Ana, on another computer, records a take into it.
    let (mike, _mike_cfg, _mike_run) = instance("Mike", &relay, Mode::Send);
    mike.send(Cmd::CreateRoom("Open jam".into()));
    wait("Mike's session", 20, || mike.snapshot.lock().room.as_ref().map_or(false, |r| r.is_host && r.is_member && r.invite_link.is_some()));
    let link = mike.snapshot.lock().room.as_ref().unwrap().invite_link.clone().unwrap();
    let Ok(JoinTarget::Invite(invite)) = room::parse_join(&link) else { panic!("{link}") };
    let mut ana = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    let mut ana_net = Client::connect(&relay, &room::room_hex(&invite.room)).unwrap();
    wait("Ana joins", 20, || {
        ana_net.sync(&mut ana).unwrap();
        ana.ensure_membership("Ana");
        ana_net.sync(&mut ana).unwrap();
        ana.room_status() == RoomStatus::Member
    });
    ana.set_profile("Ana").unwrap();
    let ch = ana.create_channel("Ana: guitar");
    ana.start_take(ch, 0, 48_000).unwrap();
    ana.push_audio(&vec![0.3; 24_000]).unwrap();
    ana.end_take().unwrap();
    ana_net.sync(&mut ana).unwrap();
    wait("Mike sees Ana's channel", 20, || mike.snapshot.lock().channels.iter().any(|c| c.name == "Ana: guitar"));
    assert!(Client::browse(&relay, "").unwrap().sessions.is_empty(), "nothing is listed until the host says so");

    // Ana can't list Mike's session; Mike can.
    assert!(ana.set_public(true).is_err());
    mike.send(Cmd::SetPublic(true));
    wait("the listing on the relay", 20, || Client::browse(&relay, "jam").map_or(false, |r| r.sessions.len() == 1));
    wait("Mike's window says it's listed", 10, || {
        mike.snapshot.lock().room.as_ref().map_or(false, |r| r.is_public && r.publish_status.starts_with("Listed on"))
    });
    wait("Ana sees it's public", 10, || {
        ana_net.sync(&mut ana).unwrap();
        ana.is_public()
    });
    let listing = Client::browse(&relay, "jam").unwrap().sessions[0].listing.clone();
    assert_eq!(listing.channels[0].name, "Ana: guitar");
    assert_eq!(listing.members.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>(), ["Mike", "Ana"]);

    // Ben finds it and listens in Receive mode.
    let (ben, ben_cfg, _ben_run) = instance("Ben", "", Mode::Receive);
    ben.send(Cmd::Join(listing.view_link(&relay)));
    wait("Ben listening", 20, || {
        let s = ben.snapshot.lock();
        s.room.as_ref().map_or(false, |r| r.viewing && r.status == "listening to a public session") && s.channels.iter().any(|c| c.name == "Ana: guitar")
    });
    assert_eq!(ben_cfg.read().secret, "", "a listen link carries no invite");
    ben_cfg.write().set_channel_for(Mode::Receive, Some(ch));
    wait("Ana's take on Ben's timeline", 20, || timeline_of(&ben).clips.iter().any(|c| c.samples.len() >= 24_000));

    // Ben can't change anything, and nobody sees him in the session.
    ben.send(Cmd::NewOwnChannel);
    ben.send(Cmd::RenameOwn("Ben was here".into()));
    std::thread::sleep(Duration::from_millis(500));
    wait("Mike's session unchanged", 5, || {
        let s = mike.snapshot.lock();
        s.channels.len() == 1 && s.room.as_ref().map_or(false, |r| r.members.len() == 2)
    });
    assert!(ben.snapshot.lock().channels.iter().all(|c| !c.mine));

    // Mike makes it private again: off the list.
    mike.send(Cmd::SetPublic(false));
    wait("the listing withdrawn", 20, || Client::browse(&relay, "").map_or(false, |r| r.sessions.is_empty()));

    // This computer's profile: shown, then taken down.
    assert!(farwire_plugin::public::save_profile("Mike", "Bass and keys, looking for a drummer", true));
    wait("the profile on the relay", 20, || Client::browse(&relay, "drummer").map_or(false, |r| r.people.iter().any(|p| p.profile.name == "Mike")));
    wait("the window says so", 5, || farwire_plugin::public::profile_status().starts_with("Shown in the browser"));
    assert!(farwire_plugin::public::save_profile("Mike", "Bass and keys", false));
    wait("the profile taken down", 20, || Client::browse(&relay, "").map_or(false, |r| r.people.is_empty()));
    wait("and remembered as down", 5, || !farwire_plugin::settings::load().profile_shown);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn web_addresses_for_relays_reached_over_the_web() {
    use farwire_plugin::public::web_url;
    assert_eq!(web_url("wss://farwire-relay.onrender.com", "/browse").as_deref(), Some("https://farwire-relay.onrender.com/browse"));
    assert_eq!(web_url("ws://127.0.0.1:8080", "/people/ab").as_deref(), Some("http://127.0.0.1:8080/people/ab"));
    assert_eq!(web_url("tls://relay.example.com", "/browse"), None, "TLS relays only speak to DAWs");
    assert_eq!(web_url("127.0.0.1:7447", "/browse"), None);
}
