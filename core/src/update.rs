//! Releases and updates: what the newest build is, and fetching it.
//!
//! Every push to `main` is built by CI and published as a GitHub release
//! `v<major>.<minor>.<build>`, with a `latest.txt` next to the zips:
//!
//! ```text
//! version 0.1.57
//! notes Play with people on other computers
//! windows-x86_64 <sha256 of the zip, hex> https://github.com/…/farwire-windows-x86_64.zip
//! linux-x86_64 <sha256> https://github.com/…/farwire-linux-x86_64.zip
//! ```
//!
//! The plugin reads it from `…/releases/latest/download/latest.txt`, says when a newer
//! version is out, and on request downloads its platform's zip and checks its hash.

use crate::feature::{client_config, connect, exchange};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use std::time::Duration;

/// Largest `latest.txt` read.
pub const MAX_MANIFEST: u64 = 64 * 1024;
/// Largest release zip read.
pub const MAX_DOWNLOAD: u64 = 512 * 1024 * 1024;

/// A version like `0.1.57`; anything else (`0.1.1-dev`) isn't a release.
pub fn parse_version(v: &str) -> Option<[u64; 3]> {
    let v = v.trim().trim_start_matches('v');
    let mut parts = v.split('.');
    let mut out = [0u64; 3];
    for slot in &mut out {
        let p = parts.next()?;
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *slot = p.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// Whether `candidate` is a newer release than `current`. A build that isn't a
/// release (a dev build) is never offered an update, and never offered as one.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    /// `windows-x86_64`, `linux-x86_64`, `macos-universal`.
    pub platform: String,
    /// SHA-256 of the zip, lowercase hex.
    pub sha256: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    /// One line about what changed.
    pub notes: String,
    pub assets: Vec<Asset>,
}

impl Release {
    pub fn parse(text: &str) -> Result<Release, String> {
        let mut version = None;
        let mut notes = String::new();
        let mut assets = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (key, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let rest = rest.trim();
            match key {
                "version" => {
                    parse_version(rest).ok_or_else(|| format!("`{rest}` isn't a release version"))?;
                    version = Some(rest.trim_start_matches('v').to_string());
                }
                "notes" => notes = rest.to_string(),
                platform => {
                    let mut words = rest.split_whitespace();
                    let (Some(sha), Some(url), None) = (words.next(), words.next(), words.next()) else {
                        return Err(format!("bad line `{line}`"));
                    };
                    if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Err(format!("bad SHA-256 for {platform}"));
                    }
                    if !url.starts_with("https://") && !url.starts_with("http://") {
                        return Err(format!("bad address for {platform}"));
                    }
                    assets.push(Asset { platform: platform.to_string(), sha256: sha.to_ascii_lowercase(), url: url.to_string() });
                }
            }
        }
        Ok(Release { version: version.ok_or("no version line")?, notes, assets })
    }

    pub fn asset(&self, platform: &str) -> Option<&Asset> {
        self.assets.iter().find(|a| a.platform == platform)
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, data).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Fetches and parses a `latest.txt`.
pub fn fetch_release(url: &str, timeout: Duration) -> Result<Release, String> {
    let body = get(url, MAX_MANIFEST, timeout)?;
    Release::parse(&String::from_utf8_lossy(&body))
}

/// Downloads a release's zip and checks it against its hash.
pub fn download(asset: &Asset, timeout: Duration) -> Result<Vec<u8>, String> {
    let zip = get(&asset.url, MAX_DOWNLOAD, timeout)?;
    let got = sha256_hex(&zip);
    if got != asset.sha256 {
        return Err(format!("the download doesn't match its checksum (got {}, expected {})", &got[..12], &asset.sha256[..12]));
    }
    Ok(zip)
}

struct Url {
    tls: bool,
    host: String,
    port: u16,
    path: String,
}

fn parse_url(url: &str) -> Result<Url, String> {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    let (tls, rest) = if lower.starts_with("https://") {
        (true, &u[8..])
    } else if lower.starts_with("http://") {
        (false, &u[7..])
    } else {
        return Err(format!("`{u}` should start with https://"));
    };
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().map_err(|_| format!("bad port in `{u}`"))?),
        None => (hostport.to_string(), if tls { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("no host in `{u}`"));
    }
    Ok(Url { tls, host, port, path: path.to_string() })
}

/// GET over HTTP(S), following redirects (GitHub's release downloads redirect twice).
pub fn get(url: &str, limit: u64, timeout: Duration) -> Result<Vec<u8>, String> {
    let mut url = url.trim().to_string();
    for _ in 0..8 {
        let u = parse_url(&url)?;
        let (status, head, body) = get_once(&u, limit, timeout)?;
        match status {
            200 => return Ok(body),
            301 | 302 | 303 | 307 | 308 => {
                let location = head
                    .lines()
                    .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("location")).map(|(_, v)| v.trim().to_string()))
                    .ok_or("a redirect without a Location")?;
                url = if location.starts_with('/') {
                    let scheme = if u.tls { "https" } else { "http" };
                    format!("{scheme}://{}:{}{location}", u.host, u.port)
                } else {
                    location
                };
            }
            _ => {
                let first = head.lines().next().unwrap_or("").trim().to_string();
                return Err(format!("{} said {first}", u.host));
            }
        }
    }
    Err("too many redirects".into())
}

fn get_once(u: &Url, limit: u64, timeout: Duration) -> Result<(u16, String, Vec<u8>), String> {
    let shown = format!("{}:{}", u.host, u.port);
    let mut tcp = connect(&u.host, u.port, timeout).map_err(|e| format!("can't reach {shown}: {e}"))?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    let host_header = if (u.tls && u.port == 443) || (!u.tls && u.port == 80) { u.host.clone() } else { shown.clone() };
    // HTTP/1.0: the answer comes whole, never chunked, and ends when the server closes.
    let req = format!("GET {} HTTP/1.0\r\nHost: {host_header}\r\nUser-Agent: farwire-updater\r\nAccept: */*\r\nConnection: close\r\n\r\n", u.path).into_bytes();
    // Headers on top of the body.
    let limit = limit + 64 * 1024;
    let raw = if u.tls {
        let name = ServerName::try_from(u.host.clone()).map_err(|_| format!("bad host name `{}`", u.host))?;
        let conn = ClientConnection::new(client_config(None)?, name).map_err(|e| e.to_string())?;
        exchange(&mut StreamOwned::new(conn, tcp), &req, limit)?
    } else {
        exchange(&mut tcp, &req, limit)?
    };
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| format!("{shown} sent a malformed response"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or_else(|| format!("{shown} sent a malformed status"))?;
    Ok((status, head, raw[split + 4..].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("0.1.57"), Some([0, 1, 57]));
        assert_eq!(parse_version("v1.2.3"), Some([1, 2, 3]));
        assert_eq!(parse_version("0.1.1-dev"), None);
        assert_eq!(parse_version("0.1"), None);
        assert_eq!(parse_version("0.1.2.3"), None);
        assert!(is_newer("0.1.58", "0.1.57"));
        assert!(is_newer("0.2.1", "0.1.99"));
        assert!(!is_newer("0.1.57", "0.1.57"));
        assert!(!is_newer("0.1.9", "0.1.10"), "numbers, not text");
        assert!(!is_newer("0.1.99", "0.1.1-dev"), "a dev build isn't nagged");
    }

    #[test]
    fn manifest() {
        let sha = "ab".repeat(32);
        let text = format!("version 0.1.57\nnotes Faster joins\n\nwindows-x86_64 {sha} https://example.com/w.zip\nlinux-x86_64 {} https://example.com/l.zip\n", "CD".repeat(32));
        let r = Release::parse(&text).unwrap();
        assert_eq!(r.version, "0.1.57");
        assert_eq!(r.notes, "Faster joins");
        assert_eq!(r.asset("windows-x86_64").unwrap().url, "https://example.com/w.zip");
        assert_eq!(r.asset("linux-x86_64").unwrap().sha256, "cd".repeat(32));
        assert!(r.asset("macos-universal").is_none());
        assert!(Release::parse("notes x").is_err(), "needs a version");
        assert!(Release::parse("version 0.1.1-dev").is_err());
        assert!(Release::parse(&format!("version 0.1.2\nwin {sha}")).is_err());
        assert!(Release::parse("version 0.1.2\nwin 1234 https://x/y").is_err());
    }

    #[test]
    fn sha256() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
