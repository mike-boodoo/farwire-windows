use farwire::crdt::{Body, Identity, Op, OpId, Outcome, Session, Via};
use farwire::net::{run_relay, Client};
use farwire::peer::{Frame, Peer, RoomStatus};
use farwire::room::{self, parse_join, Invite, JoinTarget};
use rand::seq::SliceRandom;
use rand::SeedableRng;
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

fn deliver(from: &mut Peer, to: &mut Peer) {
    for f in from.outbox.drain(..) {
        to.handle(f);
    }
}

fn copy_to(from: &Peer, to: &mut Peer) {
    for f in from.authored() {
        to.handle(f.clone());
    }
}

/// Host creates a room; guest joins with the link.
fn host_and_guest() -> (Peer, Peer, Invite) {
    let (mut host, invite) = Peer::create_room(Identity::generate(), "late-night-session");
    let mut guest = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    deliver(&mut host, &mut guest);
    assert_eq!(guest.room_status(), RoomStatus::NotJoined);
    guest.ensure_membership("Ana");
    deliver(&mut guest, &mut host);
    assert_eq!(guest.room_status(), RoomStatus::Member);
    (host, guest, invite)
}

#[test]
fn links_and_codes_parse() {
    let invite = Invite { relay: "relay.example.net:7447".into(), room: [7u8; 32], secret: [9u8; 32] };
    let link = invite.to_link();
    assert!(link.starts_with("farwire://relay.example.net:7447/0707"));
    assert_eq!(parse_join(&link), Ok(JoinTarget::Invite(invite)));
    assert_eq!(parse_join(" 482 913 0571 "), Ok(JoinTarget::Code { relay: None, code: "482-913-0571".into() }));
    assert_eq!(
        parse_join("farwire://r.example:7447/c/4829130571"),
        Ok(JoinTarget::Code { relay: Some("r.example:7447".into()), code: "482-913-0571".into() })
    );
    assert!(parse_join("farwire://r.example:7447/0707").is_err(), "a link without its secret is refused");
    assert!(parse_join("hello").is_err());
    // A link inside a pasted message, and the code link the host's Copy button makes.
    assert_eq!(parse_join(&format!("join me here: {link}.")), Ok(JoinTarget::Invite(Invite { relay: "relay.example.net:7447".into(), room: [7u8; 32], secret: [9u8; 32] })));
    assert_eq!(
        parse_join("farwire://r.example:7447/c/482-913-0571"),
        Ok(JoinTarget::Code { relay: Some("r.example:7447".into()), code: "482-913-0571".into() })
    );
    let code = room::new_code();
    assert_eq!(room::normalize_code(&code), Some(code.clone()));
}

#[test]
fn joining_with_the_link_makes_you_a_member() {
    let (mut host, mut guest, invite) = host_and_guest();
    let room = host.session.room.clone().unwrap();
    assert_eq!(room.id, invite.room);
    assert_eq!(room.name, "late-night-session");
    assert_eq!(room.members.get(&guest.actor()), Some(&Via::Invite));
    assert_eq!(room.members.get(&host.actor()), Some(&Via::Host));

    let ch = guest.create_channel("Ana: guitar");
    deliver(&mut guest, &mut host);
    assert_eq!(host.session.channels[&ch].owner, guest.actor());
}

#[test]
fn outsiders_changes_wait_until_the_host_admits_them() {
    let (mut host, _invite) = Peer::create_room(Identity::generate(), "room");
    let stranger = Identity::generate();
    let op = stranger.sign(&Op {
        id: OpId { lamport: 5, actor: stranger.actor(), replica: 1 },
        body: Body::CreateChannel { name: "sneaky".into() },
    });
    assert_eq!(host.session.apply(&op), Outcome::Pending);
    assert!(host.session.channels.is_empty());

    // The host admits them (as if they had knocked): their waiting change now counts.
    host.admit(stranger.actor()).unwrap();
    assert_eq!(host.session.channels.len(), 1);
}

#[test]
fn a_forged_invite_proof_is_refused() {
    let (host, invite) = Peer::create_room(Identity::generate(), "room");
    let mallory = Identity::generate();
    let mut s = Session::for_room(invite.room);
    s.apply(host.session.genesis.as_ref().unwrap());
    // Proof made with the wrong secret.
    let bad = room::sign_join(&[1u8; 32], &invite.room, &mallory.actor());
    let join = mallory.sign(&Op { id: OpId { lamport: 2, actor: mallory.actor(), replica: 0 }, body: Body::Join { invite_sig: bad } });
    assert!(matches!(s.apply(&join), Outcome::Rejected(_)));
    // A real proof made for someone else can't be reused.
    let someone = Identity::generate();
    let stolen = room::sign_join(&invite.secret, &invite.room, &someone.actor());
    let join = mallory.sign(&Op { id: OpId { lamport: 3, actor: mallory.actor(), replica: 0 }, body: Body::Join { invite_sig: stolen } });
    assert!(matches!(s.apply(&join), Outcome::Rejected(_)));
    assert!(!s.is_member(&mallory.actor()));
}

#[test]
fn a_different_rooms_genesis_is_refused() {
    let (a, invite_a) = Peer::create_room(Identity::generate(), "A");
    let (b, _) = Peer::create_room(Identity::generate(), "B");
    let mut s = Session::for_room(invite_a.room);
    assert!(matches!(s.apply(b.session.genesis.as_ref().unwrap()), Outcome::Rejected(_)));
    assert_eq!(s.apply(a.session.genesis.as_ref().unwrap()), Outcome::Applied);
}

#[test]
fn everything_in_a_room_is_encrypted_on_the_wire() {
    let (mut host, mut guest, _) = host_and_guest();
    let ch = guest.create_channel("SECRET-CHANNEL-NAME");
    guest.start_take(ch, 0, 48_000).unwrap();
    guest.push_audio(&[0.25; 480]).unwrap();
    guest.end_take().unwrap();
    for f in guest.outbox.drain(..) {
        assert!(matches!(f, Frame::Sealed { .. }), "only sealed frames leave a room member");
        let bytes = bincode::serialize(&f).unwrap();
        assert!(!bytes.windows(19).any(|w| w == b"SECRET-CHANNEL-NAME"));
        host.handle(f);
    }
    assert_eq!(host.session.channels[&ch].name.value, "SECRET-CHANNEL-NAME");

    // Someone with the room id but no key can't read any of it.
    let mut eavesdropper = Peer::open_room(Identity::generate(), guest.room.as_ref().unwrap().id, None);
    copy_to(&guest, &mut eavesdropper);
    assert!(eavesdropper.session.channels.is_empty());
}

#[test]
fn removal_is_the_same_on_every_replica_whatever_the_order() {
    let (mut host, mut ana, invite) = host_and_guest();
    let mut ben = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    copy_to(&host, &mut ben);
    copy_to(&ana, &mut ben);
    ben.ensure_membership("Ben");
    copy_to(&ben, &mut host);
    copy_to(&ben, &mut ana);
    host.outbox.clear();
    ana.outbox.clear();

    // Ana makes a channel, then (without having seen the removal) keeps going.
    let before = ana.create_channel("before");
    copy_to(&ana, &mut host);
    host.remove_member(ana.actor()).unwrap();
    // Concurrent with the removal: same clock value, so a fixed tie-break decides its side.
    ana.set_profile("still here").unwrap();
    // Clearly later than the removal in the shared order: must not count.
    let after = ana.create_channel("after");

    let mut frames: Vec<Frame> = Vec::new();
    for p in [&host, &ana, &ben] {
        frames.extend(p.authored().iter().cloned());
    }
    let mut rng = rand::rngs::StdRng::seed_from_u64(11);
    let mut first: Option<Vec<String>> = None;
    for _ in 0..60 {
        frames.shuffle(&mut rng);
        let mut fresh = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
        for f in &frames {
            fresh.handle(f.clone());
        }
        let r = fresh.session.room.as_ref().unwrap();
        assert!(r.removed.contains_key(&ana.actor()));
        assert!(!fresh.session.is_member(&ana.actor()));
        let names: Vec<String> = fresh.session.channels.values().map(|c| c.name.value.clone()).collect();
        assert!(fresh.session.channels.contains_key(&before), "Ana's work from before her removal stays");
        assert!(!fresh.session.channels.contains_key(&after), "Ana's work after her removal doesn't count");
        match &first {
            None => first = Some(names),
            Some(f) => assert_eq!(f, &names),
        }
    }

    // Ana can't come back with the link, and her later changes are refused.
    let mut fresh = Peer::open_room(Identity::generate(), invite.room, Some(invite.secret));
    for f in &frames {
        fresh.handle(f.clone());
    }
    let late = ana.create_channel("after rejoin attempt");
    for f in ana.outbox.drain(..) {
        fresh.handle(f);
    }
    assert!(!fresh.session.channels.contains_key(&late));
    assert!(!fresh.session.is_member(&ana.actor()));
}

fn wait_until(mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn join_by_code_knocks_and_the_host_lets_you_in() {
    let dir = std::env::temp_dir().join(format!("farwire-rooms-{}", rand::random::<u64>()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let relay = listener.local_addr().unwrap().to_string();
    let d = dir.clone();
    thread::spawn(move || run_relay(listener, Some(d)));

    // Host starts a room, claims a short code, and makes a channel before anyone arrives.
    let (mut host, invite) = Peer::create_room(Identity::generate(), "late-night-session");
    host.set_profile("Mike").unwrap();
    let ch = host.create_channel("Mike: vocals");
    let code = room::new_code();
    assert!(Client::register(&relay, &code, invite.room).unwrap());
    assert!(!Client::register(&relay, &code, [0u8; 32]).unwrap(), "a live code can't be taken by another room");
    let mut host_net = Client::connect(&relay, &room::room_hex(&invite.room)).unwrap();
    host_net.sync(&mut host).unwrap();

    // Guest types only the code.
    let room_id = Client::lookup(&relay, &code).unwrap().expect("code resolves");
    assert_eq!(room_id, invite.room);
    assert_eq!(Client::lookup(&relay, "000-000-0000").unwrap(), None);
    let mut guest = Peer::open_room(Identity::generate(), room_id, None);
    let mut guest_net = Client::connect(&relay, &room::room_hex(&room_id)).unwrap();
    guest.ensure_membership("Ana");
    guest_net.sync(&mut guest).unwrap();
    assert_eq!(guest.room_status(), RoomStatus::WaitingForHost);
    assert!(guest.create_channel_checked("too early").is_err());

    // Host sees the knock and admits.
    wait_until(|| {
        host_net.sync(&mut host).unwrap();
        host.knocks.contains_key(&guest.actor())
    });
    assert_eq!(host.knocks[&guest.actor()], "Ana");
    host.admit(guest.actor()).unwrap();
    host_net.sync(&mut host).unwrap();

    // Guest gets the key, reads everything from before, and can now take part.
    wait_until(|| {
        guest_net.sync(&mut guest).unwrap();
        guest.room_status() == RoomStatus::Member
    });
    assert_eq!(guest.session.channels[&ch].name.value, "Mike: vocals");
    assert_eq!(guest.session.name_of(&host.actor()), "Mike");
    assert_eq!(guest.session.room.as_ref().unwrap().members.get(&guest.actor()), Some(&Via::Admitted));
    let theirs = guest.create_channel("Ana: guitar");
    guest_net.sync(&mut guest).unwrap();
    wait_until(|| {
        host_net.sync(&mut host).unwrap();
        host.session.channels.contains_key(&theirs)
    });

    // The relay stored nothing readable.
    let log = std::fs::read(dir.join(format!("{}.log", hex_of("".as_bytes(), &room::room_hex(&invite.room))))).unwrap();
    assert!(!log.windows(12).any(|w| w == b"Mike: vocals"));
    assert!(!log.windows(11).any(|w| w == b"Ana: guitar"));
    let _ = std::fs::remove_dir_all(dir);
}

/// Mirrors how the relay names room log files (hex of the room string).
fn hex_of(_: &[u8], room: &str) -> String {
    room.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

trait CheckedCreate {
    fn create_channel_checked(&mut self, name: &str) -> Result<OpId, &'static str>;
}
impl CheckedCreate for Peer {
    fn create_channel_checked(&mut self, name: &str) -> Result<OpId, &'static str> {
        if self.room_status() != RoomStatus::Member {
            return Err("not a member");
        }
        Ok(self.create_channel(name))
    }
}
