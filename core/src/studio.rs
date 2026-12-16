//! The cloud studio: a virtual DAW's effects rack on a web server.
//!
//! A browser records a track (the Nanofax website's Studio page), sends the take
//! here, and gets it back processed. Today the rack has pitch correction
//! ([`crate::autotune`]) followed by the preloaded reverb ([`crate::reverb`]).
//! Correction can follow a key and scale, or the notes of the page's MIDI track.
//!
//! ```text
//! GET  /healthz        "ok" (also wakes a sleeping free-plan host)
//! GET  /v1/info        keys, scales and limits, as JSON
//! POST /v1/autotune    a WAV in, the processed WAV out
//! ```
//!
//! `POST /v1/autotune` takes its settings in the query string (`key`, `scale`,
//! `follow=scale|midi`, `amount`, `speed`, `transpose`, `reverb`, `room`) and the
//! take as the body: either a WAV file (`Content-Type: audio/wav`) or a
//! `multipart/form-data` form with an `audio` file and, to follow a MIDI track,
//! a `notes` field with one `start end note` line per note (seconds from the
//! start of the take). The answer is a 16-bit WAV at the take's sample rate,
//! with `X-Studio-Report` summarising what was done. Takes are processed in
//! memory and forgotten; nothing is stored.

use crate::autotune::{self, NoteSpan, Settings, Target};
use crate::reverb::{Reverb, ReverbParams};
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 7470;

#[derive(Clone, Debug)]
pub struct Options {
    /// Origins allowed to call from a browser (CORS). `*` allows any; an entry
    /// ending in `:*` allows any port (`http://localhost:*`).
    pub allow_origins: Vec<String>,
    /// Longest take accepted, in seconds.
    pub max_seconds: f32,
    /// Largest request body, in bytes.
    pub max_body: usize,
    /// Takes processed at once; more are answered 503 (try again).
    pub jobs: usize,
    pub log: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            allow_origins: vec!["https://mike-boodoo.github.io".into(), "http://localhost:*".into(), "http://127.0.0.1:*".into()],
            max_seconds: 300.0,
            max_body: 64 * 1024 * 1024,
            jobs: 2,
            log: false,
        }
    }
}

impl Options {
    fn origin_allowed(&self, origin: &str) -> bool {
        self.allow_origins.iter().any(|a| {
            if a == "*" || a.eq_ignore_ascii_case(origin) {
                return true;
            }
            // `scheme://host:*`: that host with no port or any numeric port.
            let Some(base) = a.strip_suffix(":*") else { return false };
            let (Some(head), Some(rest)) = (origin.get(..base.len()), origin.get(base.len()..)) else { return false };
            head.eq_ignore_ascii_case(base)
                && (rest.is_empty() || rest.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())))
        })
    }
}

/// What the client asked for, from the query string.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub key: String,
    pub scale: String,
    pub follow_midi: bool,
    pub amount: f32,
    pub speed_ms: f32,
    pub transpose: f32,
    /// 0..1 reverb send; 0 leaves the take dry and mono.
    pub reverb: f32,
    pub room: f32,
}

impl Default for Request {
    fn default() -> Self {
        Self { key: "C".into(), scale: "major".into(), follow_midi: false, amount: 1.0, speed_ms: 20.0, transpose: 0.0, reverb: 0.0, room: 0.6 }
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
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

impl Request {
    pub fn parse_query(q: &str) -> Result<Self, String> {
        let mut r = Request::default();
        let num = |k: &str, v: &str, lo: f32, hi: f32| -> Result<f32, String> {
            let x: f32 = v.trim().parse().map_err(|_| format!("{k}: not a number: {v:?}"))?;
            if !x.is_finite() || x < lo || x > hi {
                return Err(format!("{k} must be between {lo} and {hi}"));
            }
            Ok(x)
        };
        for pair in q.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let v = percent_decode(v);
            match k {
                "key" => r.key = v,
                "scale" => r.scale = v,
                "follow" => {
                    r.follow_midi = match v.as_str() {
                        "midi" | "notes" => true,
                        "scale" | "key" | "" => false,
                        _ => return Err("follow must be scale or midi".into()),
                    }
                }
                "amount" => r.amount = num(k, &v, 0.0, 1.0)?,
                "speed" => r.speed_ms = num(k, &v, 0.0, 1000.0)?,
                "transpose" => r.transpose = num(k, &v, -12.0, 12.0)?,
                "reverb" => r.reverb = num(k, &v, 0.0, 1.0)?,
                "room" => r.room = num(k, &v, 0.0, 1.0)?,
                _ => {}
            }
        }
        autotune::scale(&r.key, &r.scale)?;
        Ok(r)
    }
}

/// `start end note` per line; `#` starts a comment.
pub fn parse_notes(text: &str) -> Result<Vec<NoteSpan>, String> {
    let mut notes = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(|c: char| c.is_whitespace() || c == ',').filter(|s| !s.is_empty()).collect();
        let bad = || format!("notes line {}: want `start end note`, got {line:?}", i + 1);
        if f.len() != 3 {
            return Err(bad());
        }
        let start: f64 = f[0].parse().map_err(|_| bad())?;
        let end: f64 = f[1].parse().map_err(|_| bad())?;
        let note: u8 = f[2].parse().map_err(|_| bad())?;
        if !(start.is_finite() && end.is_finite()) || end <= start || note > 127 {
            return Err(bad());
        }
        notes.push(NoteSpan { start, end, note });
        if notes.len() > 20_000 {
            return Err("too many notes".into());
        }
    }
    Ok(notes)
}

/// A decoded take: mono samples and their rate.
pub struct Take {
    pub samples: Vec<f32>,
    pub rate: u32,
}

/// Reads a WAV (8/16/24/32-bit integer or 32-bit float, any channel count),
/// mixed down to mono.
pub fn decode_wav(bytes: &[u8], max_seconds: f32) -> Result<Take, String> {
    let mut r = hound::WavReader::new(Cursor::new(bytes)).map_err(|e| format!("not a WAV file: {e}"))?;
    let spec = r.spec();
    if !(8_000..=192_000).contains(&spec.sample_rate) {
        return Err(format!("sample rate {} Hz isn't supported (8000..192000)", spec.sample_rate));
    }
    let ch = spec.channels.max(1) as usize;
    let frames = r.duration() as usize;
    if frames as f32 / spec.sample_rate as f32 > max_seconds {
        return Err(format!("the take is longer than {max_seconds} seconds"));
    }
    let interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>(),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample.clamp(1, 32) - 1)) as f32;
            r.samples::<i32>().map(|s| s.map(|v| v as f32 * scale)).collect::<Result<_, _>>()
        }
    }
    .map_err(|e| format!("broken WAV data: {e}"))?;
    let samples = interleaved.chunks(ch).map(|c| c.iter().sum::<f32>() / ch as f32).map(|v| if v.is_finite() { v } else { 0.0 }).collect();
    Ok(Take { samples, rate: spec.sample_rate })
}

/// 16-bit PCM WAV of `channels` (1 or 2) interleaved samples.
pub fn encode_wav(interleaved: &[f32], channels: u16, rate: u32) -> Vec<u8> {
    let spec = hound::WavSpec { channels, sample_rate: rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut out = Cursor::new(Vec::with_capacity(44 + interleaved.len() * 2));
    {
        let mut w = hound::WavWriter::new(&mut out, spec).expect("in-memory WAV");
        for &s in interleaved {
            let _ = w.write_sample((s.clamp(-1.0, 1.0) * 32767.0).round() as i16);
        }
        let _ = w.finalize();
    }
    out.into_inner()
}

/// The result of [`render`].
pub struct Rendered {
    pub wav: Vec<u8>,
    pub report: autotune::Report,
    pub seconds: f32,
    pub took: Duration,
}

/// Runs the rack over a take: pitch correction, then reverb (with its tail).
pub fn render(take: &Take, req: &Request, notes: Option<Vec<NoteSpan>>) -> Result<Rendered, String> {
    let started = Instant::now();
    let target = match (req.follow_midi, notes) {
        (true, Some(n)) => Target::Notes(n),
        (true, None) => return Err("follow=midi needs a `notes` field".into()),
        (false, _) => autotune::scale(&req.key, &req.scale)?,
    };
    let settings = Settings { target, amount: req.amount, speed_ms: req.speed_ms, transpose: req.transpose, ..Settings::default() };
    let (tuned, report) = autotune::process(&take.samples, take.rate, &settings);
    let (interleaved, channels) = if req.reverb > 0.0 {
        let mut rv = Reverb::new(take.rate);
        rv.set_params(ReverbParams { room: req.room, damp: 0.45, width: 1.0 });
        let tail = (take.rate as f32 * (1.0 + 3.0 * req.room)) as usize;
        let mut out = Vec::with_capacity((tuned.len() + tail) * 2);
        let send = req.reverb;
        // Equal-ish loudness: the dry part dips a little as the send goes up.
        let dry = 1.0 - 0.3 * send;
        for i in 0..tuned.len() + tail {
            let x = tuned.get(i).copied().unwrap_or(0.0);
            let (l, r) = rv.tick(x * send, x * send);
            out.push(x * dry + l * 3.0);
            out.push(x * dry + r * 3.0);
        }
        // Trim the silent end of the tail.
        let last = out.iter().rposition(|s| s.abs() > 1e-4).map_or(tuned.len() * 2, |p| (p + 2) & !1);
        out.truncate(last.max(tuned.len() * 2));
        (out, 2)
    } else {
        (tuned, 1)
    };
    // Never clip: scale down a hot result instead.
    let peak = interleaved.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    let interleaved = if peak > 0.99 { interleaved.iter().map(|s| s * 0.99 / peak).collect() } else { interleaved };
    Ok(Rendered {
        wav: encode_wav(&interleaved, channels, take.rate),
        report,
        seconds: take.samples.len() as f32 / take.rate as f32,
        took: started.elapsed(),
    })
}

// ---------------------------------------------------------------------------
// HTTP

struct HttpRequest {
    method: String,
    path: String,
    query: String,
    origin: Option<String>,
    content_type: String,
    body: Vec<u8>,
}

enum ReadError {
    TooLarge,
    Bad(String),
    Io(io::Error),
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        ReadError::Io(e)
    }
}

fn read_request(r: &mut impl BufRead, max_body: usize) -> Result<HttpRequest, ReadError> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Err(ReadError::Bad("empty request".into()));
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let (mut len, mut chunked, mut origin, mut content_type) = (0usize, false, None, String::new());
    let mut header_bytes = 0;
    loop {
        let mut h = String::new();
        let n = r.read_line(&mut h)?;
        header_bytes += n;
        if header_bytes > 64 * 1024 {
            return Err(ReadError::Bad("headers too large".into()));
        }
        if n == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            let (k, v) = (k.trim(), v.trim());
            if k.eq_ignore_ascii_case("content-length") {
                len = v.parse().map_err(|_| ReadError::Bad("bad Content-Length".into()))?;
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.to_ascii_lowercase().contains("chunked");
            } else if k.eq_ignore_ascii_case("origin") {
                origin = Some(v.to_string());
            } else if k.eq_ignore_ascii_case("content-type") {
                content_type = v.to_string();
            }
        }
    }
    let body = if chunked {
        let mut body = Vec::new();
        loop {
            let mut size = String::new();
            r.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("").trim(), 16).map_err(|_| ReadError::Bad("bad chunk".into()))?;
            if n == 0 {
                // Trailers, then the blank line.
                loop {
                    let mut t = String::new();
                    if r.read_line(&mut t)? == 0 || t.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len() + n > max_body {
                return Err(ReadError::TooLarge);
            }
            let at = body.len();
            body.resize(at + n, 0);
            r.read_exact(&mut body[at..])?;
            let mut crlf = [0u8; 2];
            r.read_exact(&mut crlf)?;
        }
        body
    } else {
        if len > max_body {
            // Read it and throw it away (up to a point), so the client gets the answer
            // instead of a connection reset.
            if len <= 4 * max_body {
                let _ = io::copy(&mut r.take(len as u64), &mut io::sink());
            }
            return Err(ReadError::TooLarge);
        }
        let mut body = vec![0u8; len];
        r.read_exact(&mut body)?;
        body
    };
    Ok(HttpRequest { method, path, query, origin, content_type, body })
}

/// The parts of a `multipart/form-data` body: (name, bytes).
pub fn parse_multipart(content_type: &str, body: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let boundary = content_type
        .split(';')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("boundary=").or_else(|| p.strip_prefix("BOUNDARY=")))
        .map(|b| b.trim_matches('"').to_string())
        .ok_or("multipart body without a boundary")?;
    let delim = format!("--{boundary}").into_bytes();
    let find = |hay: &[u8], needle: &[u8], from: usize| -> Option<usize> {
        if needle.is_empty() || hay.len() < needle.len() {
            return None;
        }
        (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
    };
    let mut parts = Vec::new();
    let mut at = find(body, &delim, 0).ok_or("multipart body has no parts")? + delim.len();
    loop {
        if body[at..].starts_with(b"--") {
            break; // closing delimiter
        }
        // Skip the CRLF after the delimiter.
        if body[at..].starts_with(b"\r\n") {
            at += 2;
        }
        let head_end = find(body, b"\r\n\r\n", at).ok_or("multipart part without headers")?;
        let head = String::from_utf8_lossy(&body[at..head_end]).into_owned();
        let start = head_end + 4;
        let mut next_delim = delim.clone();
        next_delim.splice(0..0, b"\r\n".iter().copied());
        let end = find(body, &next_delim, start).ok_or("multipart part not closed")?;
        let name = head
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("content-disposition"))
            .and_then(|l| l.split(';').map(str::trim).find_map(|p| p.strip_prefix("name=")))
            .map(|n| n.trim_matches('"').to_string())
            .unwrap_or_default();
        parts.push((name, body[start..end].to_vec()));
        at = end + next_delim.len();
        if at >= body.len() {
            break;
        }
    }
    Ok(parts)
}

struct Response<'a> {
    code: &'a str,
    content_type: &'a str,
    body: Vec<u8>,
    extra: Vec<(String, String)>,
}

impl<'a> Response<'a> {
    fn text(code: &'a str, body: impl Into<String>) -> Self {
        Self { code, content_type: "text/plain; charset=utf-8", body: body.into().into_bytes(), extra: vec![] }
    }
}

fn write_response(s: &mut impl Write, resp: Response, cors_origin: Option<&str>) {
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        resp.code,
        resp.content_type,
        resp.body.len()
    );
    if let Some(o) = cors_origin {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {o}\r\nVary: Origin\r\nAccess-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nAccess-Control-Expose-Headers: X-Studio-Report, X-Studio-Pitch\r\nAccess-Control-Max-Age: 600\r\n"
        ));
    }
    for (k, v) in &resp.extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = s.write_all(head.as_bytes());
    let _ = s.write_all(&resp.body);
    let _ = s.flush();
}

fn info_json(opts: &Options) -> String {
    let scales = autotune::SCALES.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(",");
    format!(
        "{{\"name\":\"farwire cloud studio\",\"effects\":[\"autotune\",\"reverb\"],\"keys\":[\"C\",\"C#\",\"D\",\"Eb\",\"E\",\"F\",\"F#\",\"G\",\"Ab\",\"A\",\"Bb\",\"B\"],\"scales\":[{scales}],\"max_seconds\":{},\"max_bytes\":{}}}\n",
        opts.max_seconds, opts.max_body
    )
}

/// The pitch track as `detected:corrected` Hz pairs (0 unvoiced), small enough
/// for a header. The step between points is in `X-Studio-Report` (`pitch_step`).
fn pitch_header(r: &autotune::Report) -> String {
    let step = (pitch_step(r) / r.hop_seconds.max(1e-4)).round().max(1.0) as usize;
    let mut s = String::new();
    for (i, (d, c)) in r.detected_hz.iter().zip(&r.corrected_hz).enumerate().step_by(step) {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{:.0}:{:.0}", d, c));
    }
    s
}

/// Seconds between points of the pitch header: every 20 ms, or sparser for long
/// takes (at most 600 points, about 5 KB).
fn pitch_step(r: &autotune::Report) -> f32 {
    let step = ((0.02 / r.hop_seconds.max(1e-4)).round() as usize).max(r.detected_hz.len().div_ceil(600)).max(1);
    step as f32 * r.hop_seconds
}

fn handle(stream: &mut (impl Read + Write), opts: &Options, busy: &AtomicUsize) -> io::Result<()> {
    let req = {
        let mut r = BufReader::new(&mut *stream);
        read_request(&mut r, opts.max_body)
    };
    let req = match req {
        Ok(r) => r,
        Err(ReadError::TooLarge) => {
            write_response(stream, Response::text("413 Payload Too Large", "the take is too large\n"), None);
            return Ok(());
        }
        Err(ReadError::Bad(e)) => {
            write_response(stream, Response::text("400 Bad Request", format!("{e}\n")), None);
            return Ok(());
        }
        Err(ReadError::Io(e)) => return Err(e),
    };
    let cors = req.origin.as_deref().filter(|o| opts.origin_allowed(o)).map(str::to_string);
    if req.origin.is_some() && cors.is_none() && req.method != "GET" {
        write_response(stream, Response::text("403 Forbidden", "this origin may not use the studio\n"), None);
        return Ok(());
    }
    let resp = match (req.method.as_str(), req.path.as_str()) {
        ("OPTIONS", _) => Response { code: "204 No Content", content_type: "text/plain", body: vec![], extra: vec![] },
        ("GET" | "HEAD", "/healthz") => Response::text("200 OK", "ok\n"),
        ("GET", "/v1/info") => Response { code: "200 OK", content_type: "application/json", body: info_json(opts).into_bytes(), extra: vec![] },
        ("GET", "/") => Response::text(
            "200 OK",
            "farwire cloud studio\n\nGET  /healthz\nGET  /v1/info\nPOST /v1/autotune?key=C&scale=major&amount=1&speed=20&transpose=0&reverb=0&room=0.6\n     body: a WAV file, or multipart/form-data with `audio` (WAV) and,\n     with follow=midi, `notes` (one `start end note` line per note)\n",
        ),
        ("POST", "/v1/autotune") => autotune_route(&req, opts, busy),
        _ => Response::text("404 Not Found", "try GET /\n"),
    };
    write_response(stream, resp, cors.as_deref());
    Ok(())
}

fn autotune_route<'a>(req: &HttpRequest, opts: &Options, busy: &AtomicUsize) -> Response<'a> {
    let parsed = match Request::parse_query(&req.query) {
        Ok(p) => p,
        Err(e) => return Response::text("400 Bad Request", format!("{e}\n")),
    };
    let (audio, notes) = if req.content_type.to_ascii_lowercase().starts_with("multipart/form-data") {
        let parts = match parse_multipart(&req.content_type, &req.body) {
            Ok(p) => p,
            Err(e) => return Response::text("400 Bad Request", format!("{e}\n")),
        };
        let audio = parts.iter().find(|(n, _)| n == "audio").map(|(_, b)| b.clone());
        let notes = match parts.iter().find(|(n, _)| n == "notes").map(|(_, b)| parse_notes(&String::from_utf8_lossy(b))) {
            Some(Ok(n)) => Some(n),
            Some(Err(e)) => return Response::text("400 Bad Request", format!("{e}\n")),
            None => None,
        };
        match audio {
            Some(a) => (a, notes),
            None => return Response::text("400 Bad Request", "the form has no `audio` file\n"),
        }
    } else {
        (req.body.clone(), None)
    };
    let take = match decode_wav(&audio, opts.max_seconds) {
        Ok(t) => t,
        Err(e) => return Response::text("400 Bad Request", format!("{e}\n")),
    };
    // Admission: a bounded number of renders at once.
    if busy.fetch_add(1, Ordering::SeqCst) >= opts.jobs.max(1) {
        busy.fetch_sub(1, Ordering::SeqCst);
        let mut r = Response::text("503 Service Unavailable", "the studio is busy; try again in a few seconds\n");
        r.extra.push(("Retry-After".into(), "5".into()));
        return r;
    }
    let result = render(&take, &parsed, notes);
    busy.fetch_sub(1, Ordering::SeqCst);
    match result {
        Ok(done) => {
            if opts.log {
                println!(
                    "autotune {:.1}s at {} Hz ({} {}, follow {}) in {:.2}s: voiced {:.0}%, mean error {:.0} cents",
                    done.seconds,
                    take.rate,
                    parsed.key,
                    parsed.scale,
                    if parsed.follow_midi { "midi" } else { "scale" },
                    done.took.as_secs_f32(),
                    done.report.voiced * 100.0,
                    done.report.mean_error_cents
                );
            }
            let report = format!(
                "voiced={:.3}; error_cents={:.1}; shift_cents={:.1}; seconds={:.2}; took={:.2}; pitch_step={:.3}",
                done.report.voiced,
                done.report.mean_error_cents,
                done.report.mean_shift_cents,
                done.seconds,
                done.took.as_secs_f32(),
                pitch_step(&done.report)
            );
            Response {
                code: "200 OK",
                content_type: "audio/wav",
                extra: vec![("X-Studio-Report".into(), report), ("X-Studio-Pitch".into(), pitch_header(&done.report))],
                body: done.wav,
            }
        }
        Err(e) => Response::text("400 Bad Request", format!("{e}\n")),
    }
}

/// Serves the studio on `listener` until the process exits. One thread per connection.
pub fn serve(listener: TcpListener, opts: Options) {
    let opts = Arc::new(opts);
    let busy = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming().flatten() {
        let (opts, busy) = (opts.clone(), busy.clone());
        thread::spawn(move || {
            // Uploads from slow connections take a while; renders happen after the body is in.
            let _ = conn.set_read_timeout(Some(Duration::from_secs(60)));
            let _ = conn.set_write_timeout(Some(Duration::from_secs(60)));
            let mut conn = conn;
            let _ = handle(&mut conn, &opts, &busy);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let o = Options::default();
        assert!(o.origin_allowed("https://mike-boodoo.github.io"));
        assert!(o.origin_allowed("http://localhost:8080"));
        assert!(o.origin_allowed("http://localhost"));
        assert!(o.origin_allowed("http://127.0.0.1:5500"));
        assert!(!o.origin_allowed("https://evil.example"));
        assert!(!o.origin_allowed("http://localhost.evil.example"));
        assert!(!o.origin_allowed("http://localhost:80x"));
        assert!(!o.origin_allowed("https://mike-boodoo.github.io.evil.example"));
        let any = Options { allow_origins: vec!["*".into()], ..Options::default() };
        assert!(any.origin_allowed("https://anything.example"));
    }

    #[test]
    fn query() {
        let r = Request::parse_query("key=F%23&scale=minor&amount=0.5&speed=0&follow=midi&reverb=0.3").unwrap();
        assert_eq!((r.key.as_str(), r.scale.as_str(), r.amount, r.speed_ms, r.follow_midi, r.reverb), ("F#", "minor", 0.5, 0.0, true, 0.3));
        assert!(Request::parse_query("amount=2").is_err());
        assert!(Request::parse_query("scale=nope").is_err());
        assert!(Request::parse_query("key=H").is_err());
        assert!(Request::parse_query("speed=NaN").is_err());
        assert_eq!(Request::parse_query("").unwrap(), Request::default());
    }

    #[test]
    fn notes() {
        let n = parse_notes("0 0.5 60\n0.5, 1.0, 62 # D\n\n").unwrap();
        assert_eq!(n.len(), 2);
        assert_eq!(n[1], NoteSpan { start: 0.5, end: 1.0, note: 62 });
        assert!(parse_notes("1 0.5 60").is_err());
        assert!(parse_notes("0 1 200").is_err());
        assert!(parse_notes("0 1").is_err());
    }

    #[test]
    fn multipart() {
        let ct = "multipart/form-data; boundary=----X1";
        let body = b"------X1\r\nContent-Disposition: form-data; name=\"notes\"\r\n\r\n0 1 60\r\n------X1\r\nContent-Disposition: form-data; name=\"audio\"; filename=\"take.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF\r\n\x00\x01\r\n------X1--\r\n";
        let parts = parse_multipart(ct, body).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], ("notes".to_string(), b"0 1 60".to_vec()));
        assert_eq!(parts[1], ("audio".to_string(), b"RIFF\r\n\x00\x01".to_vec()));
        assert!(parse_multipart("multipart/form-data", body).is_err());
    }

    #[test]
    fn wav_round_trip() {
        let x: Vec<f32> = (0..4800).map(|i| (i as f32 * 0.05).sin() * 0.5).collect();
        let wav = encode_wav(&x, 1, 48_000);
        let take = decode_wav(&wav, 10.0).unwrap();
        assert_eq!(take.rate, 48_000);
        assert_eq!(take.samples.len(), x.len());
        assert!(take.samples.iter().zip(&x).all(|(a, b)| (a - b).abs() < 1e-3));
        // Stereo is mixed down.
        let st: Vec<f32> = x.iter().flat_map(|&s| [s, s]).collect();
        assert_eq!(decode_wav(&encode_wav(&st, 2, 44_100), 10.0).unwrap().samples.len(), x.len());
        assert!(decode_wav(&wav, 0.05).is_err(), "longer than allowed");
        assert!(decode_wav(b"nope", 10.0).is_err());
    }
}
