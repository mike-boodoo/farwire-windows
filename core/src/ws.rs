//! Relay connections carried over WebSocket (RFC 6455), for hosts that only pass web
//! traffic: a relay behind an HTTPS proxy such as Render's, reached as `wss://host`.
//!
//! The relay's byte stream (length-prefixed frames) travels in binary WebSocket
//! messages; message boundaries mean nothing. Clients ping every 25 seconds so proxies
//! don't close a quiet connection.

pub use crate::public::{WebReply, WebRequest};
use rand::RngCore;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Largest message payload accepted: a relay frame plus some room.
const MAX_PAYLOAD: u64 = 300 * 1024 * 1024;
/// Most bytes put in one outgoing message.
const CHUNK: usize = 64 * 1024;
/// Longest HTTP header block read during the handshake.
const MAX_HEADERS: usize = 16 * 1024;
const PING_EVERY: Duration = Duration::from_secs(25);

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// Sends binary messages; masked when this is the client.
pub struct WsWriter {
    out: SharedWriter,
    client: bool,
}

/// Reads the payload of data messages as one stream, answering pings on the way.
pub struct WsReader {
    inner: Box<dyn Read + Send>,
    out: SharedWriter,
    client: bool,
    remaining: u64,
    mask: Option<[u8; 4]>,
    offset: usize,
}

fn frame(opcode: u8, payload: &[u8], masked: bool) -> Vec<u8> {
    let mut f = Vec::with_capacity(payload.len() + 14);
    f.push(0x80 | opcode);
    let m = if masked { 0x80 } else { 0 };
    match payload.len() {
        n if n < 126 => f.push(m | n as u8),
        n if n <= u16::MAX as usize => {
            f.push(m | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            f.push(m | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    if masked {
        let mut key = [0u8; 4];
        rand::rngs::OsRng.fill_bytes(&mut key);
        f.extend_from_slice(&key);
        f.extend(payload.iter().enumerate().map(|(i, b)| b ^ key[i % 4]));
    } else {
        f.extend_from_slice(payload);
    }
    f
}

fn send(out: &SharedWriter, frame: &[u8]) -> io::Result<()> {
    let mut w = out.lock().unwrap();
    w.write_all(frame)?;
    w.flush()
}

impl Write for WsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(CHUNK);
        if n > 0 {
            send(&self.out, &frame(0x2, &buf[..n], self.client))?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.lock().unwrap().flush()
    }
}

impl Read for WsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.remaining > 0 {
                let want = (buf.len() as u64).min(self.remaining) as usize;
                let n = self.inner.read(&mut buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed mid-message"));
                }
                if let Some(key) = self.mask {
                    for (i, b) in buf[..n].iter_mut().enumerate() {
                        *b ^= key[(self.offset + i) % 4];
                    }
                }
                self.offset += n;
                self.remaining -= n as u64;
                return Ok(n);
            }
            let mut head = [0u8; 2];
            self.inner.read_exact(&mut head)?;
            let opcode = head[0] & 0x0f;
            let masked = head[1] & 0x80 != 0;
            let len = match head[1] & 0x7f {
                126 => {
                    let mut b = [0u8; 2];
                    self.inner.read_exact(&mut b)?;
                    u16::from_be_bytes(b) as u64
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.inner.read_exact(&mut b)?;
                    u64::from_be_bytes(b)
                }
                n => n as u64,
            };
            // Clients mask, servers don't (RFC 6455 section 5.1).
            if masked == self.client {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "WebSocket masking is the wrong way round"));
            }
            let mask = if masked {
                let mut k = [0u8; 4];
                self.inner.read_exact(&mut k)?;
                Some(k)
            } else {
                None
            };
            if opcode >= 0x8 {
                // Control: close, ping or pong, at most 125 bytes.
                if len > 125 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "WebSocket control message too long"));
                }
                let mut payload = vec![0u8; len as usize];
                self.inner.read_exact(&mut payload)?;
                if let Some(k) = mask {
                    payload.iter_mut().enumerate().for_each(|(i, b)| *b ^= k[i % 4]);
                }
                match opcode {
                    0x8 => {
                        let _ = send(&self.out, &frame(0x8, &payload, self.client));
                        return Ok(0);
                    }
                    0x9 => send(&self.out, &frame(0xA, &payload, self.client))?,
                    _ => {}
                }
                continue;
            }
            if len > MAX_PAYLOAD {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "WebSocket message too large"));
            }
            self.remaining = len;
            self.mask = mask;
            self.offset = 0;
        }
    }
}

fn pair(reader: Box<dyn Read + Send>, writer: Box<dyn Write + Send>, client: bool) -> (WsReader, WsWriter) {
    let out: SharedWriter = Arc::new(Mutex::new(writer));
    if client {
        keep_alive(Arc::downgrade(&out));
    }
    (WsReader { inner: reader, out: out.clone(), client, remaining: 0, mask: None, offset: 0 }, WsWriter { out, client })
}

/// Pings now and then while the connection lasts.
fn keep_alive(out: Weak<Mutex<Box<dyn Write + Send>>>) {
    let _ = std::thread::Builder::new().name("farwire-ws-ping".into()).spawn(move || loop {
        std::thread::sleep(PING_EVERY);
        match out.upgrade() {
            Some(out) if send(&out, &frame(0x9, b"", true)).is_ok() => {}
            _ => return,
        }
    });
}

/// Reads an HTTP header block, up to and including the blank line.
fn read_headers(r: &mut dyn Read) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() > MAX_HEADERS {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP headers too long"));
        }
        if r.read(&mut byte)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed during the WebSocket handshake"));
        }
        buf.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn accept_key(key: &str) -> String {
    data_encoding::BASE64.encode(&sha1(format!("{key}{GUID}").as_bytes()))
}

/// Opens a WebSocket on an established connection (TCP or TLS) to `host`.
pub fn connect(mut reader: Box<dyn Read + Send>, mut writer: Box<dyn Write + Send>, host: &str, port: u16, tls: bool) -> io::Result<(WsReader, WsWriter)> {
    let mut nonce = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let key = data_encoding::BASE64.encode(&nonce);
    let host_header = if (tls && port == 443) || (!tls && port == 80) { host.to_string() } else { format!("{host}:{port}") };
    write!(
        writer,
        "GET / HTTP/1.1\r\nHost: {host_header}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: farwire\r\n\r\n"
    )?;
    writer.flush()?;
    let reply = read_headers(&mut reader)?;
    let status = reply.lines().next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("101") {
        return Err(io::Error::new(io::ErrorKind::ConnectionRefused, format!("not a farwire relay (it said `{status}`)")));
    }
    if header(&reply, "Sec-WebSocket-Accept") != Some(accept_key(&key).as_str()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the server's WebSocket handshake doesn't check out"));
    }
    Ok(pair(reader, writer, true))
}

/// What came in on a WebSocket port.
pub enum Incoming {
    /// A WebSocket, and the client's address as the proxy in front reported it, if asked to trust one.
    Socket(WsReader, WsWriter, Option<std::net::IpAddr>),
    /// A plain web request (a health check, a browser): answered and done.
    Answered,
}

/// Answers the HTTP request on a new connection: a WebSocket upgrade becomes a socket;
/// anything else is a web page, which `web` writes.
pub fn accept(
    mut reader: Box<dyn Read + Send>,
    mut writer: Box<dyn Write + Send>,
    trust_forwarded: bool,
    web: &dyn Fn(&WebRequest) -> WebReply,
) -> io::Result<Incoming> {
    let req = read_headers(&mut reader)?;
    let upgrade = header(&req, "Upgrade").map_or(false, |v| v.eq_ignore_ascii_case("websocket"));
    let Some(key) = header(&req, "Sec-WebSocket-Key").filter(|_| upgrade) else {
        let mut first = req.lines().next().unwrap_or("").split_whitespace();
        let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or("/"));
        let https = trust_forwarded && header(&req, "X-Forwarded-Proto").map_or(false, |p| p.eq_ignore_ascii_case("https"));
        let reply = web(&WebRequest { method, target, host: header(&req, "Host"), https });
        let reason = match reply.status {
            200 => "OK",
            302 => "Found",
            404 => "Not Found",
            405 => "Method Not Allowed",
            _ => "Error",
        };
        let mut head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-cache\r\n\
X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'\r\n",
            reply.status,
            reply.content_type,
            reply.body.len()
        );
        if let Some(loc) = &reply.location {
            head.push_str(&format!("Location: {loc}\r\n"));
        }
        head.push_str("\r\n");
        writer.write_all(head.as_bytes())?;
        if method != "HEAD" {
            writer.write_all(reply.body.as_bytes())?;
        }
        writer.flush()?;
        return Ok(Incoming::Answered);
    };
    write!(
        writer,
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
        accept_key(key)
    )?;
    writer.flush()?;
    // The proxy adds the address it saw last; earlier entries could be anything.
    let forwarded = trust_forwarded
        .then(|| header(&req, "X-Forwarded-For"))
        .flatten()
        .and_then(|v| v.rsplit(',').next())
        .and_then(|ip| ip.trim().parse().ok());
    let (r, w) = pair(reader, writer, false);
    Ok(Incoming::Socket(r, w, forwarded))
}

/// SHA-1, which the WebSocket handshake uses (not for security).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, x) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn handshake_key_matches_the_rfc_example() {
        // RFC 6455, section 1.3.
        assert_eq!(super::accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }
}
