//! Public sessions: a host lists a session on the relay, anyone can find it by searching,
//! and it leaves the list when the host goes.

use farwire::crdt::Identity;
use farwire::net::{Client, Relay};
use farwire::peer::{Frame, Peer};
use farwire::room::{self, parse_tags, sign_listing};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

/// One relay listening as plain TCP and as WebSocket, like the public one.
fn relay() -> (String, u16) {
    let relay = Relay::new(None);
    let plain = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = plain.local_addr().unwrap().to_string();
    let web = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = web.local_addr().unwrap().port();
    let r = relay.clone();
    thread::spawn(move || r.serve(plain, None));
    thread::spawn(move || relay.serve_ws(web, false));
    (addr, port)
}

/// A host with a session and a claimed code, connected to its room.
fn hosted(relay: &str, name: &str) -> (Identity, Peer, String, Client) {
    let secret = Identity::generate().secret();
    let (mut peer, invite) = Peer::create_room(Identity::from_secret(&secret), name);
    let code = room::new_code();
    assert!(Client::register(relay, &code, invite.room).unwrap());
    let mut client = Client::connect(relay, &room::room_hex(&invite.room)).unwrap();
    client.sync(&mut peer).unwrap();
    (Identity::from_secret(&secret), peer, code, client)
}

fn http_get(port: u16, target: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET {target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn a_listed_session_can_be_found_and_leaves_with_its_host() {
    let (relay, web_port) = relay();
    let (id, peer, code, mut client) = hosted(&relay, "late night");
    assert!(Client::browse(&relay, "").unwrap().is_empty(), "private until the host lists it");

    let genesis = peer.session.genesis.clone().unwrap();
    let listing = sign_listing(&id, &genesis, &code, "Late night <jam>", &parse_tags("Lo-fi, 85 BPM, looking for vocals"), "Ana", 1);
    client.send(&Frame::Listing(listing)).unwrap();
    wait_until("the listing", || Client::browse(&relay, "").unwrap().len() == 1);

    let found = Client::browse(&relay, "LOFI vocals").unwrap();
    assert!(found.is_empty(), "every word must match: 'lofi' isn't 'lo-fi'");
    let found = Client::browse(&relay, "lo-fi VOCALS ana").unwrap();
    assert_eq!(found.len(), 1);
    let s = &found[0];
    assert_eq!((s.code.as_str(), s.title.as_str(), s.host_name.as_str(), s.people), (code.as_str(), "Late night <jam>", "Ana", 1));
    assert_eq!(s.tags, vec!["Lo-fi", "85 BPM", "looking for vocals"]);
    assert!(Client::browse(&relay, "techno").unwrap().is_empty());

    // The web page's view of the same list, readable from any site.
    let page = http_get(web_port, "/sessions?q=late%20night");
    assert!(page.contains("Access-Control-Allow-Origin: *"), "{page}");
    assert!(page.contains(&format!("\"code\":\"{code}\"")), "{page}");
    assert!(page.contains("Late night \\u003cjam>"), "escaped for HTML: {page}");
    assert!(http_get(web_port, "/sessions?q=techno").ends_with("{\"sessions\":[]}"));
    assert!(http_get(web_port, "/").contains("farwire relay"));

    // An update replaces it; the host unlisting takes it down.
    let listing = sign_listing(&id, &genesis, &code, "Late night jam", &[], "Ana", 3);
    client.send(&Frame::Listing(listing.clone())).unwrap();
    wait_until("the update", || Client::browse(&relay, "").unwrap().first().map_or(false, |s| s.people == 3));
    client.send(&Frame::Unlist).unwrap();
    wait_until("unlisting", || Client::browse(&relay, "").unwrap().is_empty());

    // Listed again, then the host's connection drops: gone with it.
    client.send(&Frame::Listing(listing)).unwrap();
    wait_until("relisting", || Client::browse(&relay, "").unwrap().len() == 1);
    drop(client);
    wait_until("the host leaving", || Client::browse(&relay, "").unwrap().is_empty());
}

#[test]
fn only_the_host_can_list_and_only_its_own_code() {
    let (relay, _) = relay();
    let (host_id, peer, code, _host_client) = hosted(&relay, "room");
    let genesis = peer.session.genesis.clone().unwrap();
    let room_hex = room::room_hex(&room::room_id_of(&genesis));

    // Someone else in the room (they have the genesis) signs a listing: refused.
    let mut other = Client::connect(&relay, &room_hex).unwrap();
    let stranger = Identity::generate();
    other.send(&Frame::Listing(sign_listing(&stranger, &genesis, &code, "not mine", &[], "Mallory", 1))).unwrap();

    // The host's listing for a code that belongs to another room: refused.
    let (_, other_peer, other_code, _c) = hosted(&relay, "elsewhere");
    let _ = other_peer;
    let mut host2 = Client::connect(&relay, &room_hex).unwrap();
    host2.send(&Frame::Listing(sign_listing(&host_id, &genesis, &other_code, "wrong code", &[], "Ana", 1))).unwrap();

    // A tampered title: refused.
    let mut tampered = sign_listing(&host_id, &genesis, &code, "real", &[], "Ana", 1);
    tampered.title = "forged".into();
    host2.send(&Frame::Listing(tampered)).unwrap();

    // The real thing goes through, and is the only one.
    host2.send(&Frame::Listing(sign_listing(&host_id, &genesis, &code, "real", &[], "Ana", 1))).unwrap();
    wait_until("the host's listing", || !Client::browse(&relay, "").unwrap().is_empty());
    let all = Client::browse(&relay, "").unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!((all[0].title.as_str(), all[0].code.as_str()), ("real", code.as_str()));
}

#[test]
fn one_listing_per_host_and_limits() {
    let (relay, _) = relay();
    let secret = Identity::generate().secret();
    let mut rooms = Vec::new();
    for name in ["first", "second"] {
        let (mut peer, invite) = Peer::create_room(Identity::from_secret(&secret), name);
        let code = room::new_code();
        assert!(Client::register(&relay, &code, invite.room).unwrap());
        let mut client = Client::connect(&relay, &room::room_hex(&invite.room)).unwrap();
        client.sync(&mut peer).unwrap();
        let genesis = peer.session.genesis.clone().unwrap();
        client.send(&Frame::Listing(sign_listing(&Identity::from_secret(&secret), &genesis, &code, name, &[], "Ana", 1))).unwrap();
        wait_until("listing", || Client::browse(&relay, name).unwrap().len() == 1);
        rooms.push(client);
    }
    let all = Client::browse(&relay, "").unwrap();
    assert_eq!(all.len(), 1, "listing a second session takes the host's first one down");
    assert_eq!(all[0].title, "second");

    // Titles, names and tags are trimmed to the limits when signing.
    let tags = parse_tags(&(0..20).map(|i| format!("tag{i} {}", "x".repeat(40))).collect::<Vec<_>>().join(","));
    assert_eq!(tags.len(), room::MAX_TAGS);
    assert!(tags.iter().all(|t| t.chars().count() <= room::MAX_TAG));
    assert_eq!(parse_tags(" Rock , rock,  , Indie  pop"), vec!["Rock", "Indie pop"]);
}
