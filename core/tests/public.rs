//! Public sessions and profiles: who may list what, what the relay keeps and shows,
//! and listening to a public session without being able to change it.

use farwire::crdt::{Body, Identity, Op, OpId, Outcome};
use farwire::net::{Client, Relay};
use farwire::peer::{Peer, RoomStatus};
use farwire::public::{now_ms, Listing, Profile, PublicDirectory, PublicSession, SignedProfile};
use farwire::room::{self, parse_join, JoinTarget};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

fn deliver(from: &mut Peer, to: &mut Peer) {
    for f in from.outbox.drain(..) {
        to.handle(f);
    }
}

/// A host with a session holding one finished take, and a guest who joined with the link.
fn session(name: &str) -> (Identity, Peer, Peer, OpId) {
    let host_id = Identity::generate();
    let (mut host, invite) = Peer::create_room(Identity::from_secret(&host_id.secret()), name);
    host.set_profile("Mike").unwrap();
    let ch = host.create_channel("Mike: bass");
    host.start_take(ch, 0, 48_000).unwrap();
    host.push_audio(&vec![0.25; 48_000]).unwrap();
    host.end_take().unwrap();
    let mut guest = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    deliver(&mut host, &mut guest);
    guest.ensure_membership("Ana");
    guest.set_profile("Ana").unwrap();
    deliver(&mut guest, &mut host);
    (host_id, host, guest, ch)
}

fn listed(host_id: &Identity, host: &Peer) -> PublicSession {
    let (genesis, listing) = Listing::of(host, true).expect("a listing");
    PublicSession::sign(host_id, genesis, &listing)
}

fn temp_dir() -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("farwire-public-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn only_the_host_can_make_a_session_public() {
    let (_, mut host, mut guest, _) = session("open jam");
    assert!(!host.is_public());
    assert!(guest.set_public(true).is_err(), "a guest can't list the host's session");
    host.set_public(true).unwrap();
    deliver(&mut host, &mut guest);
    assert!(guest.is_public(), "everyone in the session sees that it's public");
    host.set_public(false).unwrap();
    deliver(&mut host, &mut guest);
    assert!(!guest.is_public());
}

#[test]
fn a_listing_must_be_signed_by_the_rooms_host() {
    let (host_id, host, guest, _) = session("open jam");
    let good = listed(&host_id, &host);
    let listing = good.verify().unwrap();
    assert_eq!(listing.name, "open jam");
    assert_eq!(listing.members[0].1, "Mike", "host first");
    assert_eq!(listing.members.len(), 2);
    assert_eq!(listing.channels[0].takes, 1);
    assert!((listing.channels[0].seconds - 1.0).abs() < 1e-3);

    // A guest has the genesis and the key too, but can't sign as the host.
    let mut theirs = listing.clone();
    theirs.members.swap(0, 1);
    let guest_id = Identity::generate();
    assert!(PublicSession::sign(&guest_id, good.genesis.clone(), &theirs).verify().is_err());
    assert!(PublicSession::sign(&guest_id, good.genesis.clone(), &listing).verify().is_err());

    // Changing a signed listing breaks it.
    let mut tampered = good.clone();
    let mut l = listing.clone();
    l.name = "something else".into();
    tampered.listing = bincode::serialize(&l).unwrap();
    assert!(tampered.verify().is_err());

    // Another room's genesis doesn't prove this one.
    let (other_id, other, _, _) = session("another");
    let mut mixed = listed(&other_id, &other);
    mixed.listing = good.listing.clone();
    assert!(mixed.verify().is_err());
    drop(guest);
}

#[test]
fn profiles_are_signed_by_their_owner() {
    let me = Identity::generate();
    let p = Profile { actor: me.actor(), name: "Mike".into(), bio: "bass and keys".into(), listed: true, updated_ms: now_ms() };
    assert_eq!(SignedProfile::sign(&me, &p).verify().unwrap(), p);
    let someone = Identity::generate();
    assert!(SignedProfile::sign(&someone, &p).verify().is_err(), "nobody can publish a profile in my name");
    let long = Profile { bio: "x".repeat(farwire::public::MAX_BIO + 1), ..p.clone() };
    assert!(SignedProfile::sign(&me, &long).verify().is_err());
}

#[test]
fn the_directory_lists_updates_withdraws_and_remembers() {
    let dir = temp_dir();
    let (host_id, mut host, _guest, _) = session("late night bass");
    let mut d = PublicDirectory::open(Some(&dir));
    let first = listed(&host_id, &host);
    d.publish_session(first.clone(), now_ms()).unwrap();
    assert_eq!(d.browse("").sessions.len(), 1);
    assert_eq!(d.browse("BASS night").sessions.len(), 1, "every word matches somewhere, any case");
    assert_eq!(d.browse("guitar").sessions.len(), 0);
    assert!(d.publish_session(first.clone(), now_ms()).is_err(), "an old copy can't replace a newer one");

    // Profiles: the people list is ordered by public sessions.
    let mike = Profile { actor: host_id.actor(), name: "Mike".into(), bio: "bass".into(), listed: true, updated_ms: now_ms() };
    d.publish_profile(SignedProfile::sign(&host_id, &mike), now_ms()).unwrap();
    let lurker = Identity::generate();
    let quiet = Profile { actor: lurker.actor(), name: "Quiet".into(), bio: String::new(), listed: true, updated_ms: now_ms() };
    d.publish_profile(SignedProfile::sign(&lurker, &quiet), now_ms()).unwrap();
    let people = d.browse("").people;
    assert_eq!(people[0].profile.name, "Mike");
    assert_eq!((people[0].sessions, people[0].collaborators), (1, 1));
    assert_eq!(people[1].sessions, 0);

    // It survives a restart.
    drop(d);
    let mut d = PublicDirectory::open(Some(&dir));
    assert_eq!(d.browse("").sessions.len(), 1);
    assert_eq!(d.browse("").people.len(), 2);

    // Withdrawn: gone from the list, and the old listing can't bring it back.
    thread::sleep(Duration::from_millis(2));
    let (genesis, gone) = Listing::of(&host, false).unwrap();
    d.publish_session(PublicSession::sign(&host_id, genesis, &gone), now_ms()).unwrap();
    assert!(d.browse("").sessions.is_empty());
    assert!(d.publish_session(first, now_ms()).is_err());
    assert_eq!(d.browse("").people[0].sessions, 0);

    // Listed again later, then hidden by the relay's operator.
    thread::sleep(Duration::from_millis(2));
    host.set_public(true).unwrap();
    d.publish_session(listed(&host_id, &host), now_ms()).unwrap();
    assert_eq!(d.browse("").sessions.len(), 1);
    std::fs::write(dir.join("blocked.txt"), format!("{}  # spam\n", room::room_hex(&host_id.actor()))).unwrap();
    let mut d = PublicDirectory::open(Some(&dir));
    assert!(d.browse("").sessions.is_empty(), "a blocked host's sessions are hidden");
    assert!(d.browse("").people.iter().all(|p| p.profile.actor != host_id.actor()));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_listing_dated_far_ahead_is_refused() {
    let (host_id, host, _, _) = session("time travel");
    let (genesis, mut l) = Listing::of(&host, true).unwrap();
    l.updated_ms = now_ms() + 3 * 24 * 3600 * 1000;
    let mut d = PublicDirectory::open(None);
    assert!(d.publish_session(PublicSession::sign(&host_id, genesis, &l), now_ms()).is_err());
}

#[test]
fn view_links_parse() {
    let key = [7u8; 32];
    let link = room::view_link("wss://relay.example.com", &[9u8; 32], &key);
    assert!(link.starts_with("farwire+wss://relay.example.com/view/"));
    match parse_join(&format!("listen: {link}.")).unwrap() {
        JoinTarget::View(v) => {
            assert_eq!(v.relay, "wss://relay.example.com");
            assert_eq!(v.room, [9u8; 32]);
            assert_eq!(v.key, key);
        }
        other => panic!("{other:?}"),
    }
    assert!(parse_join("farwire://h:7447/view/00").is_err());
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn http_get(addr: &str, path: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: relay.example.com\r\nX-Forwarded-Proto: https\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    let status = out.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = out.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    (status, body)
}

#[test]
fn through_a_relay_anyone_can_find_a_public_session_and_listen_but_not_change_it() {
    let dir = temp_dir();
    let relay = Relay::new(Some(dir.clone()));
    let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
    let web = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = tcp.local_addr().unwrap().to_string();
    let web_addr = web.local_addr().unwrap().to_string();
    let r = Arc::clone(&relay);
    thread::spawn(move || r.serve(tcp, None));
    let r = Arc::clone(&relay);
    thread::spawn(move || r.serve_ws(web, true));

    // The host's session, on the relay, made public.
    let (host_id, mut host, mut guest, ch) = session("Sunday <b>session</b>");
    host.set_public(true).unwrap();
    let room_hex = room::room_hex(&host.session.room.as_ref().unwrap().id);
    let mut host_net = Client::connect(&addr, &room_hex).unwrap();
    for f in host.authored().to_vec() {
        host_net.send(&f).unwrap();
    }
    for f in guest.authored().to_vec() {
        host_net.send(&f).unwrap();
    }
    host_net.sync(&mut host).unwrap();
    Client::publish_session(&addr, &listed(&host_id, &host)).unwrap().unwrap();
    let mike = Profile { actor: host_id.actor(), name: "Mike".into(), bio: "<i>bass</i>".into(), listed: true, updated_ms: now_ms() };
    Client::publish_profile(&addr, &SignedProfile::sign(&host_id, &mike)).unwrap().unwrap();
    let guest_id = Identity::generate();
    let wrong = Profile { actor: host_id.actor(), name: "Not Mike".into(), bio: String::new(), listed: true, updated_ms: now_ms() };
    let refused = Client::publish_profile(&addr, &SignedProfile::sign(&guest_id, &wrong)).unwrap();
    assert!(refused.is_err(), "the relay refuses a profile signed by someone else");

    // Someone browsing finds it and opens it with the key from the listing.
    let found = Client::browse(&addr, "sunday").unwrap();
    assert_eq!(found.sessions.len(), 1);
    assert!(found.people.is_empty(), "the search looks for people by name and bio too");
    assert_eq!(Client::browse(&addr, "mike").unwrap().people[0].profile.name, "Mike");
    let listing = found.sessions[0].listing.clone();
    let mut viewer = Peer::view_room(Identity::generate(), listing.room, listing.key);
    let mut viewer_net = Client::connect(&addr, &room_hex).unwrap();
    wait_until(|| {
        viewer_net.sync(&mut viewer).unwrap();
        viewer.takes.values().any(|t| t.lossless) && viewer.session.channels.contains_key(&ch)
    });
    assert_eq!(viewer.room_status(), RoomStatus::Viewing);
    assert_eq!(viewer.session.channels[&ch].name.value, "Mike: bass");
    let take = viewer.takes.values().find(|t| t.lossless).unwrap();
    assert_eq!(take.samples.len(), 48_000, "the finished take plays in full");

    // A viewer can't change anything: the peer refuses, and the room ignores forged ops.
    viewer.ensure_membership("Lurker");
    assert!(viewer.authored().is_empty(), "a viewer never joins or knocks");
    assert!(viewer.set_profile("Lurker").is_err());
    assert!(viewer.try_create_channel("mine now", false).is_err());
    let lurker = Identity::generate();
    let forged = lurker.sign(&Op {
        id: OpId { lamport: 999, actor: lurker.actor(), replica: 1 },
        body: Body::RenameChannel { channel: ch, name: "hacked".into() },
    });
    assert_eq!(host.session.apply(&forged), Outcome::Pending, "a non-member's change never counts");
    assert_eq!(guest.session.apply(&forged), Outcome::Pending);
    assert_eq!(host.session.channels[&ch].name.value, "Mike: bass");

    // The same, as web pages: escaped, with a link that opens it in farwire.
    let (status, page) = http_get(&web_addr, "/browse?q=sunday");
    assert_eq!(status, 200);
    assert!(page.contains("Sunday &lt;b&gt;session&lt;/b&gt;"), "names are escaped");
    assert!(!page.contains("<b>session</b>"));
    assert!(page.contains("Mike"));
    let (status, page) = http_get(&web_addr, &format!("/sessions/{room_hex}"));
    assert_eq!(status, 200);
    let link = listing.view_link("wss://relay.example.com");
    assert!(page.contains(&link), "the session page carries the listen link");
    assert!(matches!(parse_join(&link), Ok(JoinTarget::View(_))));
    let (status, page) = http_get(&web_addr, &format!("/people/{}", room::room_hex(&host_id.actor())));
    assert_eq!(status, 200);
    assert!(page.contains("&lt;i&gt;bass&lt;/i&gt;"));
    assert!(page.contains("Ana"), "who they made sessions with");
    let (status, json) = http_get(&web_addr, "/api/browse");
    assert_eq!(status, 200);
    assert!(json.contains("\"name\":\"Sunday \\u003cb\\u003esession\\u003c/b\\u003e\""), "{json}");
    assert_eq!(http_get(&web_addr, "/healthz"), (200, "ok\n".into()));
    assert_eq!(http_get(&web_addr, "/sessions/zz").0, 404);

    // Made private again: off the list and off the web.
    thread::sleep(Duration::from_millis(2));
    host.set_public(false).unwrap();
    let (genesis, gone) = Listing::of(&host, false).unwrap();
    Client::publish_session(&addr, &PublicSession::sign(&host_id, genesis, &gone)).unwrap().unwrap();
    assert!(Client::browse(&addr, "").unwrap().sessions.is_empty());
    assert_eq!(http_get(&web_addr, &format!("/sessions/{room_hex}")).0, 404);
    let _ = std::fs::remove_dir_all(dir);
}
