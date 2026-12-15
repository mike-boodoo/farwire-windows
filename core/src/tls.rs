//! TLS for relay connections, as two halves: one thread reads while another writes.
//!
//! `rustls::StreamOwned` is one object that both reads and writes, so a thread blocked
//! reading it would hold up every write. Here the socket is cloned instead: the reader
//! waits for bytes on its own copy without holding any lock, and both halves take the
//! TLS state's lock only to encrypt or decrypt what's already in memory. Writes go out
//! under a separate socket lock, taken before the state lock, so bytes leave in the
//! order they were encrypted.

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, Connection, RootCertStore, ServerConfig, ServerConnection};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

/// Plaintext encrypted per lock: one TLS record.
const CHUNK: usize = 16 * 1024;

struct State {
    conn: Mutex<Connection>,
    /// The socket that encrypted bytes are written to.
    out: Mutex<TcpStream>,
}

impl State {
    /// Sends whatever TLS wants to send (records, alerts, key updates).
    fn flush(&self) -> io::Result<()> {
        let mut out = self.out.lock().unwrap();
        loop {
            let mut bytes = Vec::new();
            {
                let mut c = self.conn.lock().unwrap();
                while c.wants_write() {
                    c.write_tls(&mut bytes)?;
                }
            }
            if bytes.is_empty() {
                return Ok(());
            }
            out.write_all(&bytes)?;
        }
    }
}

pub struct TlsReader {
    state: Arc<State>,
    sock: TcpStream,
    /// Bytes read from the socket that TLS hasn't taken yet.
    buf: Vec<u8>,
    pos: usize,
}

pub struct TlsWriter {
    state: Arc<State>,
}

impl Read for TlsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let mut reply = false;
            let mut fed = false;
            {
                let mut c = self.state.conn.lock().unwrap();
                // Records that arrived with the end of the handshake may not be decrypted yet.
                c.process_new_packets().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                match c.reader().read(buf) {
                    // 0: the other side closed the connection properly.
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                if self.pos < self.buf.len() {
                    let mut rest = &self.buf[self.pos..];
                    let before = rest.len();
                    c.read_tls(&mut rest)?;
                    self.pos += before - rest.len();
                    c.process_new_packets().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    reply = c.wants_write();
                    fed = true;
                }
            }
            if reply {
                self.state.flush()?;
            }
            if fed {
                continue; // see what that decrypted to
            }
            // Nothing left in memory: wait for the network, holding no lock.
            self.buf.resize(64 * 1024, 0);
            self.pos = 0;
            let n = self.sock.read(&mut self.buf)?;
            self.buf.truncate(n);
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed"));
            }
        }
    }
}

impl Write for TlsWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let take = buf.len().min(CHUNK);
        let mut out = self.state.out.lock().unwrap();
        let (n, bytes) = {
            let mut c = self.state.conn.lock().unwrap();
            let n = c.writer().write(&buf[..take])?;
            let mut bytes = Vec::with_capacity(n + 64);
            while c.wants_write() {
                c.write_tls(&mut bytes)?;
            }
            (n, bytes)
        };
        out.write_all(&bytes)?;
        if n == 0 && take > 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "TLS would not take more data"));
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.state.flush()
    }
}

/// Finishes the handshake on `sock` (within its timeouts), then splits the connection.
fn split(mut conn: Connection, mut sock: TcpStream) -> io::Result<(TlsReader, TlsWriter)> {
    while conn.is_handshaking() {
        conn.complete_io(&mut sock)?;
    }
    while conn.wants_write() {
        conn.write_tls(&mut sock)?;
    }
    let out = sock.try_clone()?;
    let state = Arc::new(State { conn: Mutex::new(conn), out: Mutex::new(out) });
    Ok((TlsReader { state: state.clone(), sock, buf: Vec::new(), pos: 0 }, TlsWriter { state }))
}

pub fn connect(sock: TcpStream, host: &str) -> io::Result<(TlsReader, TlsWriter)> {
    let name = ServerName::try_from(host.trim_start_matches('[').trim_end_matches(']').to_string())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("`{host}` isn't a host name TLS can check")))?;
    let conn = ClientConnection::new(client_config()?, name).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    split(conn.into(), sock)
}

pub fn accept(sock: TcpStream, config: Arc<ServerConfig>) -> io::Result<(TlsReader, TlsWriter)> {
    let conn = ServerConnection::new(config).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;
    split(conn.into(), sock)
}

// ---- which relays to trust ------------------------------------------------------

static EXTRA_ROOTS: RwLock<Vec<CertificateDer<'static>>> = RwLock::new(Vec::new());

/// Trusts this certificate (PEM) for relay connections from now on, besides the public
/// certificate authorities. For a relay with a self-signed certificate.
pub fn trust_relay_certificate(pem: &str) -> Result<(), String> {
    let certs = CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<Vec<_>, _>>().map_err(|e| format!("bad certificate: {e}"))?;
    if certs.is_empty() {
        return Err("no certificate in that text".into());
    }
    EXTRA_ROOTS.write().unwrap().extend(certs);
    Ok(())
}

/// Public certificate authorities, plus anything trusted with `trust_relay_certificate`
/// or listed in the PEM file named by `FARWIRE_RELAY_CA`.
fn client_config() -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let mut extra = EXTRA_ROOTS.read().unwrap().clone();
    if let Some(path) = std::env::var_os("FARWIRE_RELAY_CA").filter(|p| !p.is_empty()) {
        let certs = CertificateDer::pem_file_iter(&path).and_then(|i| i.collect::<Result<Vec<_>, _>>());
        match certs {
            Ok(certs) => extra.extend(certs),
            Err(e) => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("FARWIRE_RELAY_CA: {e}"))),
        }
    }
    for cert in extra {
        let _ = roots.add(cert);
    }
    let config = ClientConfig::builder_with_provider(crate::feature::ring())
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

// ---- the relay's certificate ---------------------------------------------------

/// The certificate a relay presents. Loaded from PEM files, it's read again when the
/// files change, so a renewed certificate (Let's Encrypt every 60-90 days) is picked up
/// without a restart.
pub struct ServerTls {
    config: RwLock<Arc<ServerConfig>>,
    files: Option<(PathBuf, PathBuf)>,
    stamp: Mutex<(Option<SystemTime>, SystemTime)>,
}

impl ServerTls {
    pub fn from_config(config: Arc<ServerConfig>) -> Arc<Self> {
        Arc::new(Self { config: RwLock::new(config), files: None, stamp: Mutex::new((None, SystemTime::now())) })
    }

    pub fn from_pem_files(cert: &Path, key: &Path) -> Result<Arc<Self>, String> {
        let config = crate::feature::tls_from_pem_files(cert, key)?;
        Ok(Arc::new(Self {
            config: RwLock::new(config),
            files: Some((cert.to_path_buf(), key.to_path_buf())),
            stamp: Mutex::new((modified(cert), SystemTime::now())),
        }))
    }

    /// The configuration to use now, reloaded at most once a minute if the files changed.
    pub fn current(&self) -> Arc<ServerConfig> {
        if let Some((cert, key)) = &self.files {
            let mut stamp = self.stamp.lock().unwrap();
            if stamp.1.elapsed().map_or(true, |e| e > Duration::from_secs(60)) {
                stamp.1 = SystemTime::now();
                let now = modified(cert);
                if now != stamp.0 {
                    match crate::feature::tls_from_pem_files(cert, key) {
                        Ok(c) => {
                            *self.config.write().unwrap() = c;
                            stamp.0 = now;
                            eprintln!("farwire relay: loaded the renewed certificate from {}", cert.display());
                        }
                        // Half-written during renewal, probably: keep the old one, try again later.
                        Err(e) => eprintln!("farwire relay: can't load the new certificate yet: {e}"),
                    }
                }
            }
        }
        self.config.read().unwrap().clone()
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}
