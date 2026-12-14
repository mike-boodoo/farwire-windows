//! Remote features: a server picks which *preloaded* effect the plugin runs.
//!
//! The effects themselves ship inside the plugin and are allocated when the
//! plugin starts (see `reverb`). A feature server only says which one is
//! active and with what settings, so a developer can swap a feature in or out
//! of every running plugin from wherever the server runs (a dev box, a cloud
//! environment, a laptop) without rebuilding or reloading anything.
//!
//! The wire format is HTTP/1.0 (plain, or over TLS when the server is given a
//! certificate) with a small text body, so it can be driven with curl and read by eye:
//!
//! ```text
//! feature = reverb
//! mix = 0.30
//! room = 0.80
//! damp = 0.50
//! width = 1.00
//! version = 4
//! ```
//!
//! * `GET  /feature` returns the active feature.
//! * `POST /feature` (or `PUT`) with such a body swaps it. The server bumps `version`.
//! * `GET  /messages` returns the banner messages the plugin scrolls across its
//!   window, one per line (after a `# version N` line).
//! * `POST /messages` replaces them: one message per line; an empty body clears them.
//!
//! Changes (`POST`/`PUT`) need the server's write token as `Authorization: Bearer
//! <token>`. A server can also require a read token for `GET`s.

use crate::reverb::ReverbParams;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

/// Default port for `feature-server`.
pub const DEFAULT_PORT: u16 = 7450;
/// Most banner messages a server keeps, and the longest one, in characters.
pub const MAX_MESSAGES: usize = 20;
pub const MAX_MESSAGE_CHARS: usize = 200;

/// Banner messages: one per line, `#` lines skipped, blank lines dropped, capped.
pub fn parse_messages(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.chars().filter(|c| !c.is_control()).take(MAX_MESSAGE_CHARS).collect())
        .take(MAX_MESSAGES)
        .collect()
}

/// The catalog of preloaded features. A server can only choose among these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureKind {
    /// Nothing: the plugin's audio passes through as before.
    None,
    Reverb,
}

impl FeatureKind {
    pub const ALL: [FeatureKind; 2] = [FeatureKind::None, FeatureKind::Reverb];

    pub fn name(self) -> &'static str {
        match self {
            FeatureKind::None => "none",
            FeatureKind::Reverb => "reverb",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name().eq_ignore_ascii_case(s.trim()))
    }

    /// Stable small number, for passing through an atomic to the audio thread.
    pub fn to_u8(self) -> u8 {
        match self {
            FeatureKind::None => 0,
            FeatureKind::Reverb => 1,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => FeatureKind::Reverb,
            _ => FeatureKind::None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FeatureSpec {
    pub kind: FeatureKind,
    /// 0..1: how much of the effect is mixed in.
    pub mix: f32,
    pub reverb: ReverbParams,
    /// Bumped by the server on every change.
    pub version: u64,
}

impl Default for FeatureSpec {
    fn default() -> Self {
        Self { kind: FeatureKind::None, mix: 0.3, reverb: ReverbParams::default(), version: 0 }
    }
}

impl FeatureSpec {
    /// The feature a fresh `feature-server` serves: the preloaded reverb.
    pub fn preloaded_reverb() -> Self {
        Self { kind: FeatureKind::Reverb, ..Self::default() }
    }

    pub fn to_text(&self) -> String {
        format!(
            "feature = {}\nmix = {:.2}\nroom = {:.2}\ndamp = {:.2}\nwidth = {:.2}\nversion = {}\n",
            self.kind.name(),
            self.mix,
            self.reverb.room,
            self.reverb.damp,
            self.reverb.width,
            self.version
        )
    }

    /// Parses `key = value` lines on top of `base`. `#` starts a comment.
    /// Keys left out keep `base`'s value, so `feature = none` alone is a valid swap.
    pub fn parse_onto(base: &FeatureSpec, text: &str) -> Result<FeatureSpec, String> {
        let mut spec = *base;
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = line.split_once('=').or_else(|| line.split_once(':')) else {
                return Err(format!("expected `key = value`, got `{line}`"));
            };
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            let num = || value.parse::<f32>().map_err(|_| format!("`{key}` needs a number, got `{value}`")).map(|v| if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 });
            match key.as_str() {
                "feature" => {
                    spec.kind = FeatureKind::parse(value).ok_or_else(|| {
                        let names: Vec<_> = FeatureKind::ALL.iter().map(|k| k.name()).collect();
                        format!("unknown feature `{value}`; preloaded features: {}", names.join(", "))
                    })?
                }
                "mix" => spec.mix = num()?,
                "room" => spec.reverb.room = num()?,
                "damp" => spec.reverb.damp = num()?,
                "width" => spec.reverb.width = num()?,
                "version" => spec.version = value.parse().map_err(|_| format!("bad version `{value}`"))?,
                other => return Err(format!("unknown setting `{other}` (known: feature, mix, room, damp, width)")),
            }
        }
        Ok(spec)
    }

    pub fn parse(text: &str) -> Result<FeatureSpec, String> {
        Self::parse_onto(&FeatureSpec::default(), text)
    }

    /// One line for status displays: "reverb (mix 0.30, room 0.80) v4".
    pub fn summary(&self) -> String {
        match self.kind {
            FeatureKind::None => format!("none v{}", self.version),
            FeatureKind::Reverb => format!("reverb (mix {:.2}, room {:.2}, damp {:.2}) v{}", self.mix, self.reverb.room, self.reverb.damp, self.version),
        }
    }
}

// ---- client ---------------------------------------------------------------

/// Where a feature server is, and how to talk to it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Endpoint {
    /// `host:port`, `http://host[:port]` or `https://host[:port]`, optionally with a path.
    /// Without a port, http uses 7450 and https uses 443.
    pub url: String,
    /// Sent as `Authorization: Bearer <token>` when not empty.
    pub token: String,
    /// Extra certificates (PEM) to trust for https, e.g. a self-signed server's.
    /// The usual public certificate authorities are always trusted.
    pub ca_file: Option<PathBuf>,
}

impl Endpoint {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), ..Self::default() }
    }

    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = token.into();
        self
    }

    pub fn with_ca_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_file = Some(path.into());
        self
    }

    pub fn is_https(&self) -> bool {
        self.url.trim().to_ascii_lowercase().starts_with("https://")
    }
}

struct Target {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Target, String> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    let (tls, rest) = if lower.starts_with("https://") {
        (true, &u[8..])
    } else if lower.starts_with("http://") {
        (false, &u[7..])
    } else if lower.contains("://") {
        return Err(format!("unsupported address `{u}`: use http:// or https://"));
    } else {
        (false, u)
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/feature"),
    };
    let path = if path == "/" { "/feature" } else { path };
    let default_port = if tls { 443 } else { DEFAULT_PORT };
    let bad_port = |p: &str| format!("bad port `{p}` in `{u}`");
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']').ok_or_else(|| format!("bad address `{u}`"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().map_err(|_| bad_port(p))?,
            None => default_port,
        };
        (h.to_string(), port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| bad_port(p))?),
            None => (hostport.to_string(), default_port),
        }
    };
    if host.is_empty() {
        return Err(format!("no host in `{u}`"));
    }
    Ok(Target { tls, host, port, path: path.to_string() })
}

/// rustls with the `ring` backend. rustls marks it deprecated only because ring has no
/// post-quantum key exchange; the alternative (aws-lc-rs) needs CMake and NASM to build
/// on Windows, which would make the plugin much harder to build there.
#[allow(deprecated)]
fn ring() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Public roots, plus the certificates in `ca_file` if given.
fn client_config(ca_file: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    static PUBLIC: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    let build = |roots: RootCertStore| -> Result<Arc<ClientConfig>, String> {
        Ok(Arc::new(
            ClientConfig::builder_with_provider(ring())
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ))
    };
    let public = || RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    match ca_file {
        None => {
            if let Some(cfg) = PUBLIC.get() {
                return Ok(cfg.clone());
            }
            let cfg = build(public())?;
            Ok(PUBLIC.get_or_init(|| cfg).clone())
        }
        Some(path) => {
            let mut roots = public();
            let certs = CertificateDer::pem_file_iter(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
            let mut added = 0;
            for cert in certs {
                let cert = cert.map_err(|e| format!("bad certificate in {}: {e}", path.display()))?;
                roots.add(cert).map_err(|e| format!("can't trust a certificate in {}: {e}", path.display()))?;
                added += 1;
            }
            if added == 0 {
                return Err(format!("no certificates in {}", path.display()));
            }
            build(roots)
        }
    }
}

fn exchange(s: &mut (impl Read + Write), req: &[u8]) -> Result<Vec<u8>, String> {
    s.write_all(req).and_then(|_| s.flush()).map_err(|e| format!("send failed: {e}"))?;
    let mut resp = Vec::new();
    match Read::by_ref(s).take(64 * 1024).read_to_end(&mut resp) {
        Ok(_) => Ok(resp),
        // A peer that closes without a TLS close_notify, after answering in full.
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !resp.is_empty() => Ok(resp),
        Err(e) => Err(format!("read failed: {e}")),
    }
}

/// Connects to the first address `host` resolves to that answers. A name like
/// `localhost` can resolve to both `::1` and `127.0.0.1`, and the server may only
/// listen on one of them.
fn connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    connect_any((host, port).to_socket_addrs()?, timeout)
}

/// The first of `addrs` that accepts a connection, else the last error.
fn connect_any(addrs: impl IntoIterator<Item = std::net::SocketAddr>, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, "the name resolved to no addresses");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Sends one request to `ep`, at `path` or else at the path in its URL.
fn request(ep: &Endpoint, path: Option<&str>, method: &str, body: &str, timeout: Duration) -> Result<String, String> {
    let t = parse_url(&ep.url)?;
    let path = path.unwrap_or(&t.path);
    let shown = format!("{}:{}", t.host, t.port);
    let mut tcp = connect(&t.host, t.port, timeout).map_err(|e| format!("can't reach {shown}: {e}"))?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let auth = if ep.token.is_empty() { String::new() } else { format!("Authorization: Bearer {}\r\n", ep.token.trim()) };
    let req = format!(
        "{method} {path} HTTP/1.0\r\nHost: {shown}\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let raw = if t.tls {
        let name = ServerName::try_from(t.host.clone()).map_err(|_| format!("bad host name `{}`", t.host))?;
        let conn = ClientConnection::new(client_config(ep.ca_file.as_deref())?, name).map_err(|e| e.to_string())?;
        exchange(&mut StreamOwned::new(conn, tcp), req.as_bytes())?
    } else {
        exchange(&mut tcp, req.as_bytes())?
    };
    let resp = String::from_utf8_lossy(&raw);
    let (head, body) = resp.split_once("\r\n\r\n").ok_or("malformed response (is it the right scheme, http or https?)")?;
    let status = head.lines().next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!("server said {}: {}", status.trim(), body.trim()));
    }
    Ok(body.to_string())
}

/// Asks a feature server which feature is active.
pub fn fetch(ep: &Endpoint, timeout: Duration) -> Result<FeatureSpec, String> {
    FeatureSpec::parse(&request(ep, None, "GET", "", timeout)?)
}

/// Swaps the active feature on a server. `changes` uses the same `key = value` lines
/// (or `key=value` words separated by spaces). Returns what the server now serves.
pub fn push(ep: &Endpoint, changes: &str, timeout: Duration) -> Result<FeatureSpec, String> {
    let body = if changes.contains('\n') { changes.to_string() } else { changes.split_whitespace().collect::<Vec<_>>().join("\n") };
    FeatureSpec::parse(&request(ep, None, "POST", &body, timeout)?)
}

/// The banner messages a server is showing. A server without them (404) has none.
pub fn fetch_messages(ep: &Endpoint, timeout: Duration) -> Result<Vec<String>, String> {
    match request(ep, Some("/messages"), "GET", "", timeout) {
        Ok(body) => Ok(parse_messages(&body)),
        Err(e) if e.contains(" 404 ") => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Replaces a server's banner messages. An empty list clears them.
pub fn push_messages(ep: &Endpoint, messages: &[String], timeout: Duration) -> Result<Vec<String>, String> {
    Ok(parse_messages(&request(ep, Some("/messages"), "POST", &messages.join("\n"), timeout)?))
}

// ---- server ---------------------------------------------------------------

/// The active feature, shared between a server's connections and its file watcher.
#[derive(Clone)]
pub struct FeatureState {
    spec: Arc<Mutex<FeatureSpec>>,
    /// (version, messages)
    messages: Arc<Mutex<(u64, Vec<String>)>>,
}

impl FeatureState {
    pub fn new(initial: FeatureSpec) -> Self {
        Self { spec: Arc::new(Mutex::new(initial)), messages: Arc::new(Mutex::new((0, Vec::new()))) }
    }

    pub fn messages(&self) -> (u64, Vec<String>) {
        self.messages.lock().unwrap().clone()
    }

    /// Replaces the banner messages (one per line) and bumps their version.
    pub fn set_messages(&self, text: &str) -> (u64, Vec<String>) {
        let mut m = self.messages.lock().unwrap();
        *m = (m.0 + 1, parse_messages(text));
        m.clone()
    }

    fn messages_text(&self) -> String {
        let (version, list) = self.messages();
        let mut out = format!("# version {version}\n");
        for line in list {
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    pub fn get(&self) -> FeatureSpec {
        *self.spec.lock().unwrap()
    }

    /// Applies `key = value` changes and bumps the version.
    pub fn apply(&self, text: &str) -> Result<FeatureSpec, String> {
        let mut cur = self.spec.lock().unwrap();
        let mut next = FeatureSpec::parse_onto(&cur, text)?;
        next.version = cur.version + 1;
        *cur = next;
        Ok(next)
    }
}

/// Who may do what on a server, and whether it speaks TLS.
#[derive(Clone)]
pub struct ServerOptions {
    /// Needed to change the feature or the messages.
    pub write_token: String,
    /// When set, needed to read them too. The write token can always read.
    pub read_token: Option<String>,
    /// Serve https with this configuration; plain http when `None`.
    pub tls: Option<Arc<ServerConfig>>,
    pub log: bool,
}

impl ServerOptions {
    pub fn new(write_token: impl Into<String>) -> Self {
        Self { write_token: write_token.into(), read_token: None, tls: None, log: false }
    }
}

/// A random token for a server that wasn't given one: 32 characters, 160 bits.
pub fn generate_token() -> String {
    let bytes: [u8; 20] = rand::random();
    data_encoding::BASE32_NOPAD.encode(&bytes).to_ascii_lowercase()
}

fn server_config(certs: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Arc<ServerConfig>, String> {
    Ok(Arc::new(
        ServerConfig::builder_with_provider(ring())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| format!("certificate and key don't work together: {e}"))?,
    ))
}

/// TLS from a certificate chain and private key in PEM files (e.g. Let's Encrypt's
/// `fullchain.pem` and `privkey.pem`).
pub fn tls_from_pem_files(cert: &Path, key: &Path) -> Result<Arc<ServerConfig>, String> {
    let certs = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("can't read {}: {e}", cert.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("bad certificate in {}: {e}", cert.display()))?;
    if certs.is_empty() {
        return Err(format!("no certificates in {}", cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("can't read a private key from {}: {e}", key.display()))?;
    server_config(certs, key)
}

/// A fresh self-signed certificate for `names` (host names or IP addresses).
/// Returns the server configuration and the certificate in PEM, for clients to trust.
pub fn tls_self_signed(names: &[String]) -> Result<(Arc<ServerConfig>, String), String> {
    let ck = rcgen::generate_simple_self_signed(names.to_vec()).map_err(|e| format!("can't make a certificate: {e}"))?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.key_pair.serialize_der()));
    Ok((server_config(vec![ck.cert.der().clone()], key)?, ck.cert.pem()))
}

/// Compares in time that doesn't depend on where the strings differ.
fn token_matches(given: &str, want: &str) -> bool {
    let (a, b) = (given.as_bytes(), want.as_bytes());
    !want.is_empty() && a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn respond(s: &mut impl Write, code: &str, body: &str) {
    let auth = if code.starts_with("401") { "WWW-Authenticate: Bearer\r\n" } else { "" };
    let _ = write!(s, "HTTP/1.0 {code}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{auth}Connection: close\r\n\r\n{body}", body.len());
    let _ = s.flush();
}

fn handle(s: &mut (impl Read + Write), state: &FeatureState, opts: &ServerOptions) -> io::Result<()> {
    let (method, path, token, body) = {
        let mut r = BufReader::new(&mut *s);
        let mut line = String::new();
        r.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
        let mut len = 0usize;
        let mut token = String::new();
        loop {
            let mut h = String::new();
            if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let k = k.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(usize::MAX);
                } else if k.eq_ignore_ascii_case("authorization") {
                    let v = v.trim();
                    if v.len() > 7 && v[..7].eq_ignore_ascii_case("bearer ") {
                        token = v[7..].trim().to_string();
                    }
                }
            }
        }
        if len > 16 * 1024 {
            drop(r);
            respond(s, "413 Payload Too Large", "too large\n");
            return Ok(());
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body)?;
        (method, path, token, String::from_utf8_lossy(&body).into_owned())
    };
    let path = path.split('?').next().unwrap_or("").to_string();
    let can_write = token_matches(&token, &opts.write_token);
    let can_read = can_write || opts.read_token.as_deref().map_or(true, |t| token_matches(&token, t));
    let writing = matches!(method.as_str(), "POST" | "PUT");
    if (writing && !can_write) || (!writing && !can_read) {
        if opts.log && !token.is_empty() {
            println!("refused {method} {path}: wrong token");
        }
        let need = if writing { "the write token" } else { "a read or write token" };
        respond(s, "401 Unauthorized", &format!("{need} is required (Authorization: Bearer <token>)\n"));
        return Ok(());
    }
    match (method.as_str(), path.as_str()) {
        ("GET", "/feature") => respond(s, "200 OK", &state.get().to_text()),
        ("POST" | "PUT", "/feature") => match state.apply(&body) {
            Ok(spec) => {
                if opts.log {
                    println!("swapped in: {}", spec.summary());
                }
                respond(s, "200 OK", &spec.to_text())
            }
            Err(e) => respond(s, "400 Bad Request", &format!("{e}\n")),
        },
        ("GET", "/messages") => respond(s, "200 OK", &state.messages_text()),
        ("POST" | "PUT", "/messages") => {
            let (version, list) = state.set_messages(&body);
            if opts.log {
                println!("messages v{version}: {}", if list.is_empty() { "(cleared)".to_string() } else { list.join(" | ") });
            }
            respond(s, "200 OK", &state.messages_text())
        }
        ("GET", "/") => respond(s, "200 OK", &format!(
            "farwire feature server\n\nGET  /feature  the active feature\nPOST /feature  swap it, e.g. body `feature = none` or `feature = reverb\\nmix = 0.5`\nGET  /messages the banner messages, one per line\nPOST /messages replace them (empty body clears)\nChanges need `Authorization: Bearer <write token>`.\n\nnow serving: {}\nmessages: {}\n",
            state.get().summary(),
            state.messages().1.len()
        )),
        _ => respond(s, "404 Not Found", "try GET /feature\n"),
    }
    Ok(())
}

/// Serves `state` on `listener` until the process exits. One thread per request.
pub fn serve(listener: TcpListener, state: FeatureState, opts: ServerOptions) {
    let opts = Arc::new(opts);
    for conn in listener.incoming().flatten() {
        let (state, opts) = (state.clone(), opts.clone());
        thread::spawn(move || {
            let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = conn.set_write_timeout(Some(Duration::from_secs(5)));
            match &opts.tls {
                Some(cfg) => {
                    let Ok(tls) = ServerConnection::new(cfg.clone()) else { return };
                    let mut s = StreamOwned::new(tls, conn);
                    if handle(&mut s, &state, &opts).is_ok() {
                        s.conn.send_close_notify();
                        let _ = s.flush();
                    }
                }
                None => {
                    let mut conn = conn;
                    let _ = handle(&mut conn, &state, &opts);
                }
            }
        });
    }
}

/// Calls `apply` with a file's text whenever the file changes.
fn watch(path: PathBuf, apply: impl Fn(&str) + Send + 'static) {
    thread::spawn(move || {
        let mut last: Option<SystemTime> = None;
        loop {
            let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
            if modified.is_some() && modified != last {
                last = modified;
                if let Ok(text) = std::fs::read_to_string(&path) {
                    apply(&text);
                }
            }
            thread::sleep(Duration::from_millis(250));
        }
    });
}

/// Watches a text file and applies it whenever it changes, so a developer can
/// swap features by editing a file in their environment.
pub fn watch_file(path: PathBuf, state: FeatureState, log: bool) {
    let shown = path.display().to_string();
    watch(path, move |text| match state.apply(text) {
        Ok(spec) if log => println!("{shown} changed; swapped in: {}", spec.summary()),
        Err(e) if log => eprintln!("{shown}: {e} (keeping {})", state.get().summary()),
        _ => {}
    });
}

/// Watches a text file of banner messages (one per line) and serves it whenever it changes.
pub fn watch_messages_file(path: PathBuf, state: FeatureState, log: bool) {
    let shown = path.display().to_string();
    watch(path, move |text| {
        let (version, list) = state.set_messages(text);
        if log {
            println!("{shown} changed; messages v{version}: {} line(s)", list.len());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `localhost` can resolve to `::1` before `127.0.0.1` while a server listens on
    /// only one of them: the client must move on to the next address.
    #[test]
    fn connect_tries_every_resolved_address() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let live_addr = live.local_addr().unwrap();
        let t = Duration::from_secs(2);
        let s = connect_any([dead, live_addr], t).expect("falls through to the address that answers");
        assert_eq!(s.peer_addr().unwrap(), live_addr);
        assert!(connect_any([dead], t).is_err());
        assert!(connect_any([], t).is_err());
    }
}
