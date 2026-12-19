//! The relay's web site: a page where hosts list their session and anyone can search
//! the sessions that are open right now.
//!
//! * `GET /` is the page (`site/index.html`).
//! * `GET /sessions?q=words` lists open sessions as JSON, newest first: each has its
//!   `code`, `title`, `tags`, how many are `connected`, and `listed` (seconds ago).
//!   Every word of `q` must appear in the title or a tag.
//! * `POST /sessions` with a form (`code`, `title`, `tags` separated by commas) lists a
//!   session. The code must be one this relay knows, and someone must be in the session.
//!   The answer carries a `token`, which takes the listing down again.
//! * `POST /sessions/remove` with `code` and `token` takes it down.
//!
//! A listing only shows while someone is in its session, and goes once the session has
//! been empty for 10 minutes, or after a day. Listing a session doesn't let anyone in:
//! joining still sends the host a knock to accept. Listings are kept in memory only.

use crate::room::{normalize_code, RoomId};
use crate::ws::{WebRequest, WebResponse};
use rand::RngCore;
use std::collections::HashMap;

pub const MAX_TITLE: usize = 80;
pub const MAX_TAGS: usize = 6;
pub const MAX_TAG: usize = 24;
pub const MAX_LISTINGS: usize = 500;
/// A listing whose session has been empty this long is taken down.
pub const EMPTY_SECS: u64 = 10 * 60;
/// Listings last at most this long; list again to keep one up.
pub const LISTING_SECS: u64 = 24 * 3600;
/// Most sessions one search returns.
const MAX_RESULTS: usize = 100;

const PAGE: &str = include_str!("site/index.html");
const JSON: &str = "application/json; charset=utf-8";
const TEXT: &str = "text/plain; charset=utf-8";

struct Listing {
    room: RoomId,
    title: String,
    tags: Vec<String>,
    listed_at: u64,
    empty_since: Option<u64>,
    token: String,
}

/// The sessions listed on the site, by code.
#[derive(Default)]
pub struct Listings {
    by_code: HashMap<String, Listing>,
}

/// What the site needs to know about the relay.
pub trait Rooms {
    /// The room a short code points at, if it's claimed.
    fn room_of(&self, code: &str) -> Option<RoomId>;
    /// How many are connected to a room right now.
    fn connected(&self, room: &RoomId) -> usize;
}

impl Listings {
    /// Forgets listings whose session has been empty too long, or that are too old.
    fn prune(&mut self, rooms: &dyn Rooms, now: u64) {
        self.by_code.retain(|_, l| {
            if rooms.connected(&l.room) > 0 {
                l.empty_since = None;
            } else if l.empty_since.is_none() {
                l.empty_since = Some(now);
            }
            let empty_too_long = l.empty_since.map_or(false, |t| now.saturating_sub(t) >= EMPTY_SECS);
            !empty_too_long && now.saturating_sub(l.listed_at) < LISTING_SECS
        });
    }

    /// Answers a web request to the relay.
    pub fn handle(&mut self, req: &WebRequest, rooms: &dyn Rooms, now: u64) -> WebResponse {
        match (req.method.as_str(), req.path.as_str()) {
            ("GET" | "HEAD", "/") => WebResponse::new("200 OK", "text/html; charset=utf-8", PAGE),
            ("GET" | "HEAD", "/healthz") => WebResponse::new("200 OK", TEXT, "ok\n"),
            ("GET", "/sessions") => {
                self.prune(rooms, now);
                let q = form_value(&req.query, "q").unwrap_or_default();
                WebResponse::new("200 OK", JSON, self.search(&q, rooms, now))
            }
            ("POST", "/sessions") => {
                self.prune(rooms, now);
                let body = String::from_utf8_lossy(&req.body);
                match self.list(&body, rooms, now) {
                    Ok((code, token)) => WebResponse::new("200 OK", JSON, format!("{{\"ok\":true,\"code\":{},\"token\":{}}}", json(&code), json(&token))),
                    Err((status, why)) => WebResponse::new(status, JSON, format!("{{\"error\":{}}}", json(why))),
                }
            }
            ("POST", "/sessions/remove") => {
                let body = String::from_utf8_lossy(&req.body);
                let code = form_value(&body, "code").and_then(|c| normalize_code(&c));
                let token = form_value(&body, "token").unwrap_or_default();
                match code {
                    Some(code) if self.by_code.get(&code).map_or(false, |l| !token.is_empty() && l.token == token) => {
                        self.by_code.remove(&code);
                        WebResponse::new("200 OK", JSON, "{\"ok\":true}")
                    }
                    _ => WebResponse::new("404 Not Found", JSON, "{\"error\":\"no listing with that code and token\"}"),
                }
            }
            (_, "/sessions" | "/sessions/remove") => WebResponse::new("405 Method Not Allowed", TEXT, "method not allowed\n"),
            _ => WebResponse::new("404 Not Found", TEXT, "farwire relay: connect a DAW to wss:// at this address\n"),
        }
    }

    fn search(&self, q: &str, rooms: &dyn Rooms, now: u64) -> String {
        let words: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
        let mut hits: Vec<(&String, &Listing, usize)> = self
            .by_code
            .iter()
            .filter_map(|(code, l)| {
                let n = rooms.connected(&l.room);
                (n > 0).then_some((code, l, n))
            })
            .filter(|(_, l, _)| {
                let hay = format!("{} {}", l.title, l.tags.join(" ")).to_lowercase();
                words.iter().all(|w| hay.contains(w.as_str()))
            })
            .collect();
        hits.sort_by(|a, b| b.1.listed_at.cmp(&a.1.listed_at).then(a.0.cmp(b.0)));
        let items: Vec<String> = hits
            .iter()
            .take(MAX_RESULTS)
            .map(|(code, l, n)| {
                let tags: Vec<String> = l.tags.iter().map(|t| json(t)).collect();
                format!(
                    "{{\"code\":{},\"title\":{},\"tags\":[{}],\"connected\":{},\"listed\":{}}}",
                    json(code),
                    json(&l.title),
                    tags.join(","),
                    n,
                    now.saturating_sub(l.listed_at)
                )
            })
            .collect();
        format!("[{}]", items.join(","))
    }

    fn list(&mut self, body: &str, rooms: &dyn Rooms, now: u64) -> Result<(String, String), (&'static str, &'static str)> {
        let bad = "400 Bad Request";
        let code = form_value(body, "code").and_then(|c| normalize_code(&c)).ok_or((bad, "the code should be the session's 10 digits"))?;
        let title = clean(&form_value(body, "title").unwrap_or_default());
        if title.is_empty() {
            return Err((bad, "give the session a title"));
        }
        if title.chars().count() > MAX_TITLE {
            return Err((bad, "the title is too long (80 characters at most)"));
        }
        let mut tags: Vec<String> = Vec::new();
        for tag in form_value(body, "tags").unwrap_or_default().split(',').map(clean).filter(|t| !t.is_empty()) {
            if tag.chars().count() > MAX_TAG {
                return Err((bad, "a tag is too long (24 characters at most)"));
            }
            if !tags.iter().any(|t| t.eq_ignore_ascii_case(&tag)) {
                tags.push(tag);
            }
        }
        if tags.len() > MAX_TAGS {
            return Err((bad, "too many tags (6 at most)"));
        }
        let room = rooms.room_of(&code).ok_or(("404 Not Found", "no session has that code on this relay"))?;
        if rooms.connected(&room) == 0 {
            return Err(("409 Conflict", "nobody is in that session right now: open it in your DAW first"));
        }
        let token = form_value(body, "token").unwrap_or_default();
        if let Some(old) = self.by_code.get(&code) {
            // Someone else's listing stays until its session empties, unless its token is given.
            if old.token != token && old.empty_since.is_none() {
                return Err(("409 Conflict", "that session is already listed: give its token to change the listing"));
            }
        } else if self.by_code.len() >= MAX_LISTINGS {
            return Err(("503 Service Unavailable", "the list is full right now: try again later"));
        }
        let token = match self.by_code.get(&code) {
            Some(old) if old.token == token => token,
            _ => {
                let mut b = [0u8; 16];
                rand::rngs::OsRng.fill_bytes(&mut b);
                b.iter().map(|x| format!("{x:02x}")).collect()
            }
        };
        self.by_code.insert(code.clone(), Listing { room, title, tags, listed_at: now, empty_since: None, token: token.clone() });
        Ok((code, token))
    }
}

/// Trims, folds runs of whitespace to one space and drops control characters.
fn clean(s: &str) -> String {
    s.split_whitespace().map(|w| w.chars().filter(|c| !c.is_control()).collect::<String>()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

/// The value of `key` in a `a=1&b=2` form or query string, decoded.
pub fn form_value(form: &str, key: &str) -> Option<String> {
    form.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (url_decode(k) == key).then(|| url_decode(v))
    })
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()).ok_or(()) {
                    Ok(x) => {
                        out.push(x);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A JSON string literal.
fn json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        codes: HashMap<String, RoomId>,
        connected: RefCell<HashMap<RoomId, usize>>,
    }
    impl Rooms for Fake {
        fn room_of(&self, code: &str) -> Option<RoomId> {
            self.codes.get(code).copied()
        }
        fn connected(&self, room: &RoomId) -> usize {
            self.connected.borrow().get(room).copied().unwrap_or(0)
        }
    }

    fn req(method: &str, target: &str, body: &str) -> WebRequest {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        WebRequest { method: method.into(), path: path.into(), query: query.into(), headers: String::new(), body: body.as_bytes().to_vec(), forwarded: None }
    }

    fn text(r: &WebResponse) -> String {
        String::from_utf8(r.body.clone()).unwrap()
    }

    #[test]
    fn list_search_and_take_down() {
        let rooms = Fake { codes: HashMap::from([("123-456-7890".to_string(), [1; 32])]), connected: RefCell::new(HashMap::from([([1; 32], 2)])) };
        let mut l = Listings::default();
        let r = l.handle(&req("POST", "/sessions", "code=1234567890&title=Late+night+%22lo-fi%22+%3Cjam%3E&tags=lofi%2C+keys%2C%2CLoFi"), &rooms, 100);
        assert_eq!(r.status, "200 OK", "{}", text(&r));
        let token = text(&r).split("\"token\":\"").nth(1).unwrap().split('"').next().unwrap().to_string();

        let found = text(&l.handle(&req("GET", "/sessions?q=LOFI+night", ""), &rooms, 130));
        assert_eq!(found, "[{\"code\":\"123-456-7890\",\"title\":\"Late night \\\"lo-fi\\\" \\u003cjam>\",\"tags\":[\"lofi\",\"keys\"],\"connected\":2,\"listed\":30}]");
        assert_eq!(text(&l.handle(&req("GET", "/sessions?q=drums", ""), &rooms, 130)), "[]");

        // Someone else can't take it over while it's open.
        let r = l.handle(&req("POST", "/sessions", "code=123-456-7890&title=mine"), &rooms, 140);
        assert_eq!(r.status, "409 Conflict");
        // Its token changes it, and takes it down.
        let r = l.handle(&req("POST", "/sessions", &format!("code=123-456-7890&title=Renamed&token={token}")), &rooms, 150);
        assert_eq!(r.status, "200 OK");
        assert!(text(&l.handle(&req("GET", "/sessions", ""), &rooms, 150)).contains("Renamed"));
        assert_eq!(l.handle(&req("POST", "/sessions/remove", "code=1234567890&token=wrong"), &rooms, 160).status, "404 Not Found");
        assert_eq!(l.handle(&req("POST", "/sessions/remove", &format!("code=1234567890&token={token}")), &rooms, 160).status, "200 OK");
        assert_eq!(text(&l.handle(&req("GET", "/sessions", ""), &rooms, 170)), "[]");
    }

    #[test]
    fn only_open_sessions_show_and_empty_ones_go() {
        let rooms = Fake { codes: HashMap::from([("123-456-7890".to_string(), [1; 32])]), connected: RefCell::new(HashMap::from([([1; 32], 1)])) };
        let mut l = Listings::default();
        assert_eq!(l.handle(&req("POST", "/sessions", "code=111-111-1111&title=x"), &rooms, 0).status, "404 Not Found");
        assert_eq!(l.handle(&req("POST", "/sessions", "code=123-456-7890&title=+"), &rooms, 0).status, "400 Bad Request");
        assert_eq!(l.handle(&req("POST", "/sessions", "code=123-456-7890&title=Open"), &rooms, 0).status, "200 OK");

        rooms.connected.borrow_mut().clear();
        assert_eq!(text(&l.handle(&req("GET", "/sessions", ""), &rooms, 10)), "[]", "hidden while nobody is in it");
        rooms.connected.borrow_mut().insert([1; 32], 1);
        assert!(text(&l.handle(&req("GET", "/sessions", ""), &rooms, 20)).contains("Open"), "back when someone returns");
        rooms.connected.borrow_mut().clear();
        l.handle(&req("GET", "/sessions", ""), &rooms, 30);
        l.handle(&req("GET", "/sessions", ""), &rooms, 30 + EMPTY_SECS);
        rooms.connected.borrow_mut().insert([1; 32], 1);
        assert_eq!(text(&l.handle(&req("GET", "/sessions", ""), &rooms, 40 + EMPTY_SECS)), "[]", "gone after being empty for a while");
        assert_eq!(l.handle(&req("POST", "/sessions", "code=123-456-7890&title=Nobody"), &rooms, 0).status, "200 OK");
        rooms.connected.borrow_mut().clear();
        assert_eq!(l.handle(&req("POST", "/sessions", "code=123-456-7890&title=Again"), &rooms, 0).status, "409 Conflict");
    }

    #[test]
    fn forms_decode() {
        assert_eq!(form_value("a=1&title=a+b%26c%2", "title").as_deref(), Some("a b&c%2"));
        assert_eq!(form_value("q=%E2%99%AA", "q").as_deref(), Some("♪"));
        assert_eq!(form_value("x", "x").as_deref(), Some(""));
        assert_eq!(form_value("x=1", "y"), None);
    }
}
