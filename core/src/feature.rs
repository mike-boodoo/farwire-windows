//! Remote features: a server picks which *preloaded* effect the plugin runs.
//!
//! The effects themselves ship inside the plugin and are allocated when the
//! plugin starts (see `reverb`). A feature server only says which one is
//! active and with what settings, so a developer can swap a feature in or out
//! of every running plugin from wherever the server runs (a dev box, a cloud
//! environment, a laptop) without rebuilding or reloading anything.
//!
//! The wire format is plain HTTP/1.0 with a small text body, so it can be
//! driven with curl and read by eye:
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

use crate::reverb::ReverbParams;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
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

/// `host:port`, `http://host:port` or `http://host:port/path` -> (host:port, path).
fn split_addr(addr: &str) -> (String, String) {
    let a = addr.trim();
    let a = a.strip_prefix("http://").unwrap_or(a);
    let (hostport, path) = match a.find('/') {
        Some(i) => (&a[..i], &a[i..]),
        None => (a, "/feature"),
    };
    let path = if path == "/" { "/feature" } else { path };
    let hostport = if hostport.contains(':') { hostport.to_string() } else { format!("{hostport}:{DEFAULT_PORT}") };
    (hostport, path.to_string())
}

fn request(addr: &str, method: &str, body: &str, timeout: Duration) -> Result<String, String> {
    let (hostport, path) = split_addr(addr);
    request_path(addr, &hostport, &path, method, body, timeout)
}

/// The same server as `addr`, at another path.
fn request_at(addr: &str, path: &str, method: &str, body: &str, timeout: Duration) -> Result<String, String> {
    let (hostport, _) = split_addr(addr);
    request_path(addr, &hostport, path, method, body, timeout)
}

fn request_path(addr: &str, hostport: &str, path: &str, method: &str, body: &str, timeout: Duration) -> Result<String, String> {
    if addr.trim().starts_with("https://") {
        return Err("https is not supported; use http:// (e.g. through an SSH tunnel)".into());
    }
    let sock = hostport
        .to_socket_addrs()
        .map_err(|e| format!("can't resolve {hostport}: {e}"))?
        .next()
        .ok_or_else(|| format!("can't resolve {hostport}"))?;
    let mut s = TcpStream::connect_timeout(&sock, timeout).map_err(|e| format!("can't reach {hostport}: {e}"))?;
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let req = format!("{method} {path} HTTP/1.0\r\nHost: {hostport}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    s.write_all(req.as_bytes()).map_err(|e| format!("send failed: {e}"))?;
    let mut resp = Vec::new();
    s.take(64 * 1024).read_to_end(&mut resp).map_err(|e| format!("read failed: {e}"))?;
    let resp = String::from_utf8_lossy(&resp);
    let (head, body) = resp.split_once("\r\n\r\n").ok_or("malformed response")?;
    let status = head.lines().next().unwrap_or("");
    if status.split_whitespace().nth(1) != Some("200") {
        return Err(format!("server said {}: {}", status.trim(), body.trim()));
    }
    Ok(body.to_string())
}

/// Asks a feature server which feature is active.
pub fn fetch(addr: &str, timeout: Duration) -> Result<FeatureSpec, String> {
    FeatureSpec::parse(&request(addr, "GET", "", timeout)?)
}

/// Swaps the active feature on a server. `changes` uses the same `key = value` lines
/// (or `key=value` words separated by spaces). Returns what the server now serves.
pub fn push(addr: &str, changes: &str, timeout: Duration) -> Result<FeatureSpec, String> {
    let body = changes.split_whitespace().collect::<Vec<_>>().join("\n");
    let body = if changes.contains('\n') { changes.to_string() } else { body };
    FeatureSpec::parse(&request(addr, "POST", &body, timeout)?)
}

/// The banner messages a server is showing. A server without them (404) has none.
pub fn fetch_messages(addr: &str, timeout: Duration) -> Result<Vec<String>, String> {
    match request_at(addr, "/messages", "GET", "", timeout) {
        Ok(body) => Ok(parse_messages(&body)),
        Err(e) if e.contains(" 404 ") => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Replaces a server's banner messages. An empty list clears them.
pub fn push_messages(addr: &str, messages: &[String], timeout: Duration) -> Result<Vec<String>, String> {
    Ok(parse_messages(&request_at(addr, "/messages", "POST", &messages.join("\n"), timeout)?))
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

fn respond(s: &mut TcpStream, code: &str, body: &str) {
    let _ = write!(s, "HTTP/1.0 {code}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}", body.len());
}

fn handle(mut s: TcpStream, state: &FeatureState, log: bool) -> io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut r = BufReader::new(s.try_clone()?);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if len > 16 * 1024 {
        respond(&mut s, "413 Payload Too Large", "too large\n");
        return Ok(());
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    let body = String::from_utf8_lossy(&body);
    let path = path.split('?').next().unwrap_or("");
    match (method.as_str(), path) {
        ("GET", "/feature") => respond(&mut s, "200 OK", &state.get().to_text()),
        ("POST" | "PUT", "/feature") => match state.apply(&body) {
            Ok(spec) => {
                if log {
                    println!("swapped in: {}", spec.summary());
                }
                respond(&mut s, "200 OK", &spec.to_text())
            }
            Err(e) => respond(&mut s, "400 Bad Request", &format!("{e}\n")),
        },
        ("GET", "/messages") => respond(&mut s, "200 OK", &state.messages_text()),
        ("POST" | "PUT", "/messages") => {
            let (version, list) = state.set_messages(&body);
            if log {
                println!("messages v{version}: {}", if list.is_empty() { "(cleared)".to_string() } else { list.join(" | ") });
            }
            respond(&mut s, "200 OK", &state.messages_text())
        }
        ("GET", "/") => respond(&mut s, "200 OK", &format!(
            "farwire feature server\n\nGET  /feature  the active feature\nPOST /feature  swap it, e.g. body `feature = none` or `feature = reverb\\nmix = 0.5`\nGET  /messages the banner messages, one per line\nPOST /messages replace them (empty body clears)\n\nnow serving: {}\nmessages: {}\n",
            state.get().summary(),
            state.messages().1.len()
        )),
        _ => respond(&mut s, "404 Not Found", "try GET /feature\n"),
    }
    Ok(())
}

/// Serves `state` on `listener` until the process exits. One thread per request.
pub fn serve(listener: TcpListener, state: FeatureState, log: bool) {
    for conn in listener.incoming().flatten() {
        let state = state.clone();
        thread::spawn(move || {
            let _ = handle(conn, &state, log);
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
