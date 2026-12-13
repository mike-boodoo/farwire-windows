//! Length-prefixed frames over TCP, a room relay, and a client.

use crate::peer::{Frame, Peer};
use crate::room::RoomId;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, sync_channel, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_FRAME: usize = 256 * 1024 * 1024;
/// Frames queued per client before live audio starts being dropped for it.
const CLIENT_QUEUE: usize = 4096;
/// Short codes point at their room for this long after they're claimed.
const CODE_LIFETIME_SECS: u64 = 30 * 24 * 3600;
/// Each code lookup waits this long, so guessing codes is slow.
const LOOKUP_DELAY: Duration = Duration::from_millis(250);

pub fn encode(frame: &Frame) -> Vec<u8> {
    let body = bincode::serialize(frame).expect("frame serializes");
    with_len(&body)
}

fn with_len(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 4);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

fn read_raw(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(body)
}

pub fn read_frame(stream: &mut impl Read) -> io::Result<Frame> {
    let body = read_raw(stream)?;
    bincode::deserialize(&body).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad frame"))
}

struct Member {
    id: u64,
    queue: SyncSender<Arc<Vec<u8>>>,
}

#[derive(Default)]
struct Room {
    members: Vec<Member>,
    /// Ops and lossless blobs (with length prefix), replayed to anyone who joins later.
    log: Vec<Arc<Vec<u8>>>,
    seen: HashSet<[u8; 32]>,
    file: Option<File>,
}

impl Room {
    fn open(data_dir: Option<&Path>, name: &str) -> Room {
        let mut room = Room::default();
        let Some(dir) = data_dir else { return room };
        let path = dir.join(format!("{}.log", hex(name.as_bytes())));
        if let Ok(f) = File::open(&path) {
            let mut r = BufReader::new(f);
            while let Ok(raw) = read_raw(&mut r) {
                if room.seen.insert(*blake3::hash(&raw).as_bytes()) {
                    room.log.push(Arc::new(with_len(&raw)));
                }
            }
        }
        room.file = OpenOptions::new().create(true).append(true).open(&path).ok();
        room
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Short code -> room id, with the time each was claimed.
struct Directory {
    codes: HashMap<String, (RoomId, u64)>,
    file: Option<File>,
}

impl Directory {
    fn open(data_dir: Option<&Path>) -> Self {
        let mut codes = HashMap::new();
        let mut file = None;
        if let Some(dir) = data_dir {
            let path = dir.join("codes.log");
            if let Ok(text) = std::fs::read_to_string(&path) {
                for line in text.lines() {
                    let mut parts = line.split_whitespace();
                    if let (Some(code), Some(room), Some(at)) = (parts.next(), parts.next(), parts.next()) {
                        if let (Some(room), Ok(at)) = (crate::room::parse_room_hex(room), at.parse()) {
                            codes.insert(code.to_string(), (room, at));
                        }
                    }
                }
            }
            file = OpenOptions::new().create(true).append(true).open(&path).ok();
        }
        Self { codes, file }
    }

    fn live(&self, code: &str) -> Option<RoomId> {
        self.codes.get(code).filter(|(_, at)| now_secs().saturating_sub(*at) < CODE_LIFETIME_SECS).map(|(r, _)| *r)
    }

    fn claim(&mut self, code: &str, room: RoomId) -> bool {
        match self.live(code) {
            Some(existing) => existing == room,
            None => {
                let at = now_secs();
                self.codes.insert(code.to_string(), (room, at));
                if let Some(f) = self.file.as_mut() {
                    let _ = writeln!(f, "{code} {} {at}", hex(&room));
                }
                true
            }
        }
    }
}

/// Runs a relay forever: every frame from one member of a room goes to the others.
/// The relay cannot forge session changes, because ops are signed by their authors.
/// With `data_dir`, rooms survive restarts.
pub fn run_relay(listener: TcpListener, data_dir: Option<PathBuf>) {
    if let Some(dir) = &data_dir {
        let _ = std::fs::create_dir_all(dir);
    }
    let rooms: Arc<Mutex<HashMap<String, Room>>> = Arc::default();
    let directory = Arc::new(Mutex::new(Directory::open(data_dir.as_deref())));
    let data_dir = Arc::new(data_dir);
    let mut next_id = 0u64;
    for conn in listener.incoming() {
        let Ok(stream) = conn else { continue };
        let _ = stream.set_nodelay(true);
        next_id += 1;
        let id = next_id;
        let rooms = rooms.clone();
        let data_dir = data_dir.clone();
        let directory = directory.clone();
        thread::spawn(move || serve_client(stream, id, rooms, data_dir, directory));
    }
}

fn serve_client(
    mut stream: TcpStream,
    id: u64,
    rooms: Arc<Mutex<HashMap<String, Room>>>,
    data_dir: Arc<Option<PathBuf>>,
    directory: Arc<Mutex<Directory>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let room = match read_frame(&mut stream) {
        Ok(Frame::Hello { room }) => room,
        Ok(Frame::Register { code, room }) => {
            let ok = crate::room::normalize_code(&code).map_or(false, |c| directory.lock().unwrap().claim(&c, room));
            let _ = stream.write_all(&encode(&Frame::Registered { ok }));
            return;
        }
        Ok(Frame::Lookup { code }) => {
            thread::sleep(LOOKUP_DELAY);
            let room = crate::room::normalize_code(&code).and_then(|c| directory.lock().unwrap().live(&c));
            let _ = stream.write_all(&encode(&Frame::Resolved { room }));
            return;
        }
        _ => return,
    };
    let _ = stream.set_read_timeout(None);
    let Ok(mut writer) = stream.try_clone() else { return };

    // One writer thread per client, so a slow client never stalls the room.
    let (queue, outgoing) = sync_channel::<Arc<Vec<u8>>>(CLIENT_QUEUE);
    thread::spawn(move || {
        for msg in outgoing {
            if writer.write_all(&msg).is_err() {
                break;
            }
        }
        // Either the socket failed or the room dropped this client: close it so
        // the client notices and reconnects.
        let _ = writer.shutdown(std::net::Shutdown::Both);
    });

    {
        let mut rooms = rooms.lock().unwrap();
        let r = rooms.entry(room.clone()).or_insert_with(|| Room::open(data_dir.as_deref(), &room));
        let backlog = r.log.clone();
        // Replay without holding the lock if the backlog is bigger than the queue.
        r.members.push(Member { id, queue: queue.clone() });
        drop(rooms);
        for msg in backlog {
            if queue.send(msg).is_err() {
                return;
            }
        }
        // From here the room holds the only sender, so removing this member closes its socket.
        drop(queue);
    }

    while let Ok(raw) = read_raw(&mut stream) {
        let kind = bincode::deserialize::<Frame>(&raw);
        let keep = matches!(
            kind,
            Ok(Frame::Op(_)) | Ok(Frame::Blob { .. }) | Ok(Frame::Sealed { persist: true, .. }) | Ok(Frame::Door(_))
        );
        let relayed = matches!(
            kind,
            Ok(Frame::Op(_)) | Ok(Frame::Audio { .. }) | Ok(Frame::Blob { .. }) | Ok(Frame::Sealed { .. }) | Ok(Frame::Door(_))
        );
        if !relayed {
            continue;
        }
        let mut rooms = rooms.lock().unwrap();
        let Some(r) = rooms.get_mut(&room) else { break };
        let msg = Arc::new(with_len(&raw));
        if keep {
            // Clients resend everything they authored after reconnecting; store it once.
            if !r.seen.insert(*blake3::hash(&raw).as_bytes()) {
                continue;
            }
            if let Some(f) = r.file.as_mut() {
                let _ = f.write_all(&msg).and_then(|_| f.flush());
            }
            r.log.push(msg.clone());
        }
        r.members.retain(|m| {
            if m.id == id {
                return true;
            }
            match m.queue.try_send(msg.clone()) {
                Ok(()) => true,
                // A lagging client loses live audio but stays connected.
                Err(TrySendError::Full(_)) if !keep => true,
                // If it can't keep up with ops, drop it; it will reconnect and replay.
                Err(_) => false,
            }
        });
    }
    if let Some(r) = rooms.lock().unwrap().get_mut(&room) {
        r.members.retain(|m| m.id != id);
    }
}

pub struct Client {
    writer: TcpStream,
    pub incoming: Receiver<Frame>,
}

impl Client {
    pub fn connect(addr: &str, room: &str) -> io::Result<Self> {
        Self::connect_timeout(addr, room, Duration::from_secs(5))
    }

    pub fn connect_timeout(addr: &str, room: &str, timeout: Duration) -> io::Result<Self> {
        let addrs: Vec<SocketAddr> = addr.to_socket_addrs()?.collect();
        let mut last = io::Error::new(io::ErrorKind::NotFound, "address did not resolve");
        let mut stream = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, timeout) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = e,
            }
        }
        let mut writer = stream.ok_or(last)?;
        writer.set_nodelay(true)?;
        writer.set_write_timeout(Some(Duration::from_secs(10)))?;
        writer.write_all(&encode(&Frame::Hello { room: room.into() }))?;
        let mut reader = writer.try_clone()?;
        let (tx, incoming) = channel();
        thread::spawn(move || {
            while let Ok(frame) = read_frame(&mut reader) {
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Ok(Self { writer, incoming })
    }

    /// Claims a short code for a room on this relay. `false` if the code is taken.
    pub fn register(addr: &str, code: &str, room: RoomId) -> io::Result<bool> {
        match Self::one_shot(addr, &Frame::Register { code: code.to_string(), room })? {
            Frame::Registered { ok } => Ok(ok),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    /// Asks the relay which room a short code belongs to.
    pub fn lookup(addr: &str, code: &str) -> io::Result<Option<RoomId>> {
        match Self::one_shot(addr, &Frame::Lookup { code: code.to_string() })? {
            Frame::Resolved { room } => Ok(room),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected reply")),
        }
    }

    fn one_shot(addr: &str, request: &Frame) -> io::Result<Frame> {
        let a = addr.to_socket_addrs()?.next().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "address did not resolve"))?;
        let mut s = TcpStream::connect_timeout(&a, Duration::from_secs(5))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(&encode(request))?;
        read_frame(&mut s)
    }

    pub fn send(&mut self, frame: &Frame) -> io::Result<()> {
        self.writer.write_all(&encode(frame))
    }

    /// Sends everything the peer has queued and feeds it everything that has arrived.
    /// Returns an error once the connection is gone.
    pub fn sync(&mut self, peer: &mut Peer) -> io::Result<()> {
        for frame in peer.outbox.drain(..) {
            self.writer.write_all(&encode(&frame))?;
        }
        loop {
            match self.incoming.try_recv() {
                Ok(frame) => peer.handle(frame),
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "relay closed the connection"))
                }
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
    }
}
