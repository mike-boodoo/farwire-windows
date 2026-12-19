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
    // A relay's web address, as Render shows it, is its WebSocket.
    let web = RelayAddr::parse("https://farwire-relay.onrender.com/").unwrap();
    assert_eq!((web.tls, web.ws, web.port, web.host.as_str()), (true, true, 443, "farwire-relay.onrender.com"));
    assert_eq!(web.to_string(), "wss://farwire-relay.onrender.com");
    assert_eq!(RelayAddr::parse("HTTP://localhost:8080").unwrap().to_string(), "ws://localhost:8080");
    assert!(same_relay("https://farwire-relay.onrender.com", "wss://farwire-relay.onrender.com"));
    assert!(parse_join("https://farwire-relay.onrender.com").unwrap_err().contains("Connection settings"));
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

// ---- relays behind a web host's HTTPS (WebSocket) ----------------------------------

/// A relay taking WebSockets on plain HTTP, as `ws://127.0.0.1:port`.
fn ws_relay() -> (String, u16) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let relay = Relay::new(None);
    thread::spawn(move || relay.serve_ws(listener, true));
    (format!("ws://127.0.0.1:{port}"), port)
}

/// What a web host does in front of it: TLS from the outside, plain HTTP inside.
/// Returns `wss://localhost:port`.
fn behind_https(inner_port: u16) -> String {
    let (config, pem) = farwire::feature::tls_self_signed(&["localhost".into()]).unwrap();
    farwire::tls::trust_relay_certificate(&pem).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for outside in listener.incoming().flatten() {
            let config = config.clone();
            thread::spawn(move || {
                let Ok((mut from_client, mut to_client)) = farwire::tls::accept(outside, config) else { return };
                let inside = std::net::TcpStream::connect(("127.0.0.1", inner_port)).unwrap();
                let (mut up, mut down) = (inside.try_clone().unwrap(), inside);
                thread::spawn(move || {
                    let _ = std::io::copy(&mut from_client, &mut up);
                    let _ = up.shutdown(std::net::Shutdown::Both);
                });
                let _ = std::io::copy(&mut down, &mut to_client);
            });
        }
    });
    format!("wss://localhost:{port}")
}

#[test]
fn websocket_addresses_and_links() {
    let a = RelayAddr::parse("wss://farwire-relay.onrender.com").unwrap();
    assert_eq!((a.tls, a.ws, a.port), (true, true, 443));
    assert_eq!(a.to_string(), "wss://farwire-relay.onrender.com");
    assert_eq!(RelayAddr::parse("ws://127.0.0.1:8080").unwrap().to_string(), "ws://127.0.0.1:8080");
    assert_eq!(RelayAddr::parse("ws://example.net").unwrap().port, 80);
    assert!(!same_relay("wss://r.example", "tls://r.example"));
    let invite = Invite { relay: "wss://farwire-relay.onrender.com".into(), room: [3u8; 32], secret: [4u8; 32] };
    let link = invite.to_link();
    assert!(link.starts_with("farwire+wss://farwire-relay.onrender.com/"), "{link}");
    assert_eq!(parse_join(&format!("join: {link}")), Ok(JoinTarget::Invite(invite)));
    let code = room::code_link("wss://farwire-relay.onrender.com", "482-913-0571");
    assert_eq!(parse_join(&code), Ok(JoinTarget::Code { relay: Some("wss://farwire-relay.onrender.com".into()), code: "482-913-0571".into() }));
}

#[test]
fn a_session_runs_over_websockets_plain_and_behind_https() {
    let (ws, port) = ws_relay();
    let wss = behind_https(port);
    for relay in [ws, wss] {
        Client::ping(&relay).unwrap_or_else(|e| panic!("{relay} answers: {e}"));
        let (mut host, invite) = Peer::create_room(Identity::generate(), "on the web");
        let ch = host.create_channel("Mike: vocals");
        let code = room::new_code();
        assert!(Client::register(&relay, &code, invite.room).unwrap());
        assert_eq!(Client::lookup(&relay, &code).unwrap(), Some(invite.room));
        let room_hex = room::room_hex(&invite.room);
        let mut host_net = Client::connect(&relay, &room_hex).unwrap();
        host_net.sync(&mut host).unwrap();
        let mut guest = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
        let mut guest_net = Client::connect(&relay, &room_hex).unwrap();
        wait_until(&format!("the guest to join over {relay}"), || {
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
}

#[test]
fn big_frames_cross_a_websocket_relay_behind_https_both_ways() {
    let (_, port) = ws_relay();
    let relay = behind_https(port);
    let mut a = Client::connect(&relay, "busy").unwrap();
    let mut b = Client::connect(&relay, "busy").unwrap();
    let blob = |seed: f32| Frame::Blob { hash: [seed as u8; 32], pcm: (0..1_000_000).map(|i| (i as f32 * seed).cos()).collect() };
    let (fa, fb) = (blob(1.0), blob(2.0));
    let (fa2, fb2) = (fa.clone(), fb.clone());
    let ta = thread::spawn(move || {
        a.send(&fa2).unwrap();
        a
    });
    let tb = thread::spawn(move || {
        b.send(&fb2).unwrap();
        b
    });
    let (a, b) = (ta.join().unwrap(), tb.join().unwrap());
    assert_eq!(encode(&b.incoming.recv_timeout(Duration::from_secs(30)).unwrap()), encode(&fa));
    assert_eq!(encode(&a.incoming.recv_timeout(Duration::from_secs(30)).unwrap()), encode(&fb));
}

#[test]
fn a_session_moves_onto_a_websocket_relay() {
    let here = plain_relay();
    let (_, port) = ws_relay();
    let there = behind_https(port);
    let (mut host, invite) = Peer::create_room(Identity::generate(), "Dev session");
    let ch = host.create_channel("Mike: vocals");
    let room_hex = room::room_hex(&invite.room);
    let mut host_net = Client::connect(&here, &room_hex).unwrap();
    host_net.sync(&mut host).unwrap();
    // The session's two changes (its start and the channel), once this relay has them.
    wait_until("the session to copy", || copy_room(&here, &there, &room_hex).map_or(false, |n| n >= 2));
    let mut ben = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    let mut ben_net = Client::connect(&there, &room_hex).unwrap();
    wait_until("Ben to see the session at the WebSocket relay", || {
        ben_net.sync(&mut ben).unwrap();
        ben.ensure_membership("Ben");
        ben_net.sync(&mut ben).unwrap();
        ben.room_status() == RoomStatus::Member && ben.session.channels.contains_key(&ch)
    });
}

#[test]
fn a_websocket_relay_answers_web_requests_with_a_page() {
    use std::io::{Read, Write};
    let (_, port) = ws_relay();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut page = String::new();
    s.read_to_string(&mut page).unwrap();
    assert!(page.starts_with("HTTP/1.1 200") && page.contains("farwire</span> open sessions"), "{page}");
    // And a plain TCP client (no WebSocket) is turned away rather than left hanging.
    assert!(Client::ping(&format!("127.0.0.1:{port}")).is_err());
}

/// One plain HTTP request to the relay's web port: (status line, body).
fn http(port: u16, method: &str, target: &str, form: &str) -> (String, String) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}", form.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    (head.lines().next().unwrap().to_string(), body.to_string())
}

#[test]
fn the_relay_site_lists_open_sessions() {
    let (ws, port) = ws_relay();
    let (status, page) = http(port, "GET", "/", "");
    assert!(status.contains("200") && page.contains("open sessions"), "{status}");
    assert_eq!(http(port, "GET", "/healthz", "").1, "ok\n");

    let room_id = [7u8; 32];
    assert!(Client::register(&ws, "555-123-4567", room_id).unwrap());
    // Nobody is in the session yet: it can't be listed.
    let (status, body) = http(port, "POST", "/sessions", "code=5551234567&title=Night+session&tags=lofi,keys");
    assert!(status.contains("409"), "{status} {body}");

    let member = Client::connect(&ws, &room::room_hex(&room_id)).unwrap();
    let (status, body) = http(port, "POST", "/sessions", "code=5551234567&title=Night+session&tags=lofi,keys");
    assert!(status.contains("200"), "{status} {body}");
    let (_, found) = http(port, "GET", "/sessions?q=lofi", "");
    assert!(found.contains("\"code\":\"555-123-4567\"") && found.contains("\"connected\":1"), "{found}");
    assert_eq!(http(port, "GET", "/sessions?q=drums", "").1, "[]");

    // Once everyone has left, it no longer shows.
    drop(member);
    wait_until("the listing hides", || http(port, "GET", "/sessions", "").1 == "[]");
}

#[test]
fn a_head_request_gets_headers_only() {
    use std::io::{Read, Write};
    let (_, port) = ws_relay();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(b"HEAD /healthz HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200") && out.contains("Content-Length: 3\r\n") && out.ends_with("\r\n\r\n"), "{out}");
}
