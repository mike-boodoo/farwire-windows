//! Relays other computers can reach: addresses, TLS, and moving a session between relays.

use farwire::crdt::Identity;
use farwire::net::{copy_room, encode, same_relay, Client, Relay, RelayAddr};
use farwire::peer::{Frame, Peer, RoomStatus};
use farwire::room::{self, parse_join, Invite, JoinTarget};
use farwire::tls::ServerTls;
use std::net::TcpListener;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn plain_relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let relay = Relay::new(None);
    thread::spawn(move || relay.serve(listener, None));
    addr
}

/// A TLS relay with a self-signed certificate for `localhost`, which the tests trust.
fn tls_relay() -> String {
    static CERT: OnceLock<std::sync::Arc<ServerTls>> = OnceLock::new();
    let tls = CERT
        .get_or_init(|| {
            let (config, pem) = farwire::feature::tls_self_signed(&["localhost".into()]).unwrap();
            farwire::tls::trust_relay_certificate(&pem).unwrap();
            ServerTls::from_config(config)
        })
        .clone();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let relay = Relay::new(None);
    thread::spawn(move || relay.serve(listener, Some(tls)));
    format!("tls://localhost:{port}")
}

#[test]
fn relay_addresses_read_and_write_back() {
    let a = RelayAddr::parse("relay.example.net").unwrap();
    assert_eq!((a.tls, a.port), (false, 7447));
    assert_eq!(a.to_string(), "relay.example.net:7447");
    let t = RelayAddr::parse("tls://relay.example.net").unwrap();
    assert_eq!((t.tls, t.port, t.host.as_str()), (true, 443, "relay.example.net"));
    assert_eq!(t.to_string(), "tls://relay.example.net");
    assert_eq!(RelayAddr::parse("TLS://relay.example.net:8443").unwrap().to_string(), "tls://relay.example.net:8443");
    assert_eq!(RelayAddr::parse("farwires://r.example/abc").unwrap().to_string(), "tls://r.example");
    let v6 = RelayAddr::parse("[::1]:7447").unwrap();
    assert_eq!((v6.host.as_str(), v6.port), ("::1", 7447));
    assert_eq!(v6.to_string(), "[::1]:7447");
    assert!(v6.is_loopback());
    assert!(RelayAddr::parse("127.0.0.1:7447").unwrap().is_loopback());
    assert!(RelayAddr::parse("localhost:7447").unwrap().is_loopback());
    assert!(RelayAddr::parse("192.168.1.20:7448").unwrap().is_private());
    assert!(!RelayAddr::parse("192.168.1.20:7448").unwrap().is_loopback());
    assert!(!RelayAddr::parse("tls://relay.example.net").unwrap().is_private());
    assert!(RelayAddr::parse("host:port").is_err());
    assert!(RelayAddr::parse(":7447").is_err());
    assert!(same_relay("tls://r.example", "TLS://R.example:443"));
    assert!(!same_relay("r.example:443", "tls://r.example"));
}

#[test]
fn links_to_a_tls_relay_say_so() {
    let invite = Invite { relay: "tls://relay.example.net".into(), room: [7u8; 32], secret: [9u8; 32] };
    let link = invite.to_link();
    assert!(link.starts_with("farwires://relay.example.net/"), "{link}");
    assert_eq!(parse_join(&link), Ok(JoinTarget::Invite(invite.clone())));
    assert_eq!(parse_join(&format!("come play: {link}")), Ok(JoinTarget::Invite(invite)));
    let code = room::code_link("tls://relay.example.net:8443", "482-913-0571");
    assert_eq!(code, "farwires://relay.example.net:8443/c/482-913-0571");
    assert_eq!(parse_join(&code), Ok(JoinTarget::Code { relay: Some("tls://relay.example.net:8443".into()), code: "482-913-0571".into() }));
    // Plain relays keep the links they always had.
    assert_eq!(room::code_link("r.example:7447", "482-913-0571"), "farwire://r.example:7447/c/482-913-0571");
}

#[test]
fn a_session_runs_over_tls() {
    let relay = tls_relay();
    Client::ping(&relay).expect("the TLS relay answers");

    let (mut host, invite) = Peer::create_room(Identity::generate(), "over the internet");
    host.set_profile("Mike").unwrap();
    let ch = host.create_channel("Mike: vocals");
    let code = room::new_code();
    assert!(Client::register(&relay, &code, invite.room).unwrap());
    assert_eq!(Client::lookup(&relay, &code).unwrap(), Some(invite.room));
    let room_hex = room::room_hex(&invite.room);
    let mut host_net = Client::connect(&relay, &room_hex).unwrap();
    host_net.sync(&mut host).unwrap();

    let mut guest = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    let mut guest_net = Client::connect(&relay, &room_hex).unwrap();
    wait_until("the guest to load the session", || {
        guest_net.sync(&mut guest).unwrap();
        guest.ensure_membership("Ana");
        guest_net.sync(&mut guest).unwrap();
        guest.room_status() == RoomStatus::Member && guest.session.channels.contains_key(&ch)
    });
    let theirs = guest.create_channel("Ana: guitar");
    guest_net.sync(&mut guest).unwrap();
    wait_until("the host to see the guest's channel", || {
        host_net.sync(&mut host).unwrap();
        host.session.channels.contains_key(&theirs)
    });
}

/// Big frames in both directions at once: a reader blocked on the socket must never
/// hold up the writer on the same connection.
#[test]
fn big_frames_cross_a_tls_relay_both_ways_at_once() {
    let relay = tls_relay();
    let mut a = Client::connect(&relay, "busy room").unwrap();
    let mut b = Client::connect(&relay, "busy room").unwrap();
    let blob = |seed: f32| Frame::Blob { hash: [seed as u8; 32], pcm: (0..1_500_000).map(|i| (i as f32 * seed).sin()).collect() };
    let (fa, fb) = (blob(1.0), blob(2.0));
    let (fa2, fb2) = (fa.clone(), fb.clone());
    let sender_a = thread::spawn(move || {
        for _ in 0..3 {
            a.send(&fa2).unwrap();
        }
        a
    });
    let sender_b = thread::spawn(move || {
        for _ in 0..3 {
            b.send(&fb2).unwrap();
        }
        b
    });
    let (a, b) = (sender_a.join().unwrap(), sender_b.join().unwrap());
    // The relay stores a blob once however often it's sent, and passes it on once.
    let got_b = b.incoming.recv_timeout(Duration::from_secs(30)).unwrap();
    let got_a = a.incoming.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(encode(&got_b), encode(&fa));
    assert_eq!(encode(&got_a), encode(&fb));

    // Someone joining later gets both, over TLS too.
    let late = Client::connect(&relay, "busy room").unwrap();
    let mut seen = vec![late.incoming.recv_timeout(Duration::from_secs(30)).unwrap(), late.incoming.recv_timeout(Duration::from_secs(30)).unwrap()];
    seen.sort_by_key(|f| matches!(f, Frame::Blob { hash, .. } if hash[0] == 2));
    assert_eq!(seen.iter().map(encode).collect::<Vec<_>>(), vec![encode(&fa), encode(&fb)]);
}

#[test]
fn a_session_moves_to_another_relay_with_its_history() {
    let here = plain_relay();
    let there = tls_relay();

    // A session with a channel, a member and a finished take, on this computer's relay.
    let (mut host, invite) = Peer::create_room(Identity::generate(), "Dev session");
    host.set_profile("Mike").unwrap();
    let ch = host.create_channel("Mike: vocals");
    let room_hex = room::room_hex(&invite.room);
    let mut host_net = Client::connect(&here, &room_hex).unwrap();
    host_net.sync(&mut host).unwrap();
    host_net.send(&Frame::Blob { hash: [5; 32], pcm: vec![0.25; 48_000] }).unwrap();
    let mut ana = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    let mut ana_net = Client::connect(&here, &room_hex).unwrap();
    wait_until("Ana to join", || {
        ana_net.sync(&mut ana).unwrap();
        ana.ensure_membership("Ana");
        ana_net.sync(&mut ana).unwrap();
        ana.room_status() == RoomStatus::Member
    });
    let theirs = ana.create_channel("Ana: guitar");
    ana_net.sync(&mut ana).unwrap();
    wait_until("the host to see Ana's channel", || {
        host_net.sync(&mut host).unwrap();
        host.session.channels.contains_key(&theirs)
    });

    let copied = copy_room(&here, &there, &room_hex).expect("the session copies");
    assert!(copied >= 5, "copied {copied} frames");
    // Copying again adds nothing and still succeeds.
    copy_room(&here, &there, &room_hex).unwrap();

    // Someone new joins at the new relay, from another computer, and sees everything.
    let mut ben = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    let mut ben_net = Client::connect(&there, &room_hex).unwrap();
    wait_until("Ben to see the whole session", || {
        ben_net.sync(&mut ben).unwrap();
        ben.ensure_membership("Ben");
        ben_net.sync(&mut ben).unwrap();
        ben.room_status() == RoomStatus::Member && ben.session.channels.contains_key(&ch) && ben.session.channels.contains_key(&theirs)
    });
    assert_eq!(ben.session.name_of(&host.actor()), "Mike");
    // The take's audio came along too.
    let late = Client::connect(&there, &room_hex).unwrap();
    let mut found = false;
    while let Ok(f) = late.incoming.recv_timeout(Duration::from_secs(2)) {
        if matches!(f, Frame::Blob { hash: [5, ..], .. }) {
            found = true;
            break;
        }
    }
    assert!(found, "the finished take moved with the session");
}

#[test]
fn ping_tells_a_relay_from_something_else() {
    let relay = plain_relay();
    assert!(Client::ping(&relay).is_ok());
    // A web server is not a relay.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    thread::spawn(move || {
        for s in listener.incoming().flatten() {
            use std::io::Write;
            let mut s = s;
            let _ = s.write_all(b"HTTP/1.0 200 OK\r\n\r\nhello");
        }
    });
    assert!(Client::ping(&addr).is_err());
    // Nobody home.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    assert!(Client::ping(&closed).is_err());
}
