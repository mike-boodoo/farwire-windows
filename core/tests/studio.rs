//! The cloud studio over real HTTP: a browser-style multipart upload, CORS, and limits.
use farwire::autotune::{hz_to_midi, midi_to_hz};
use farwire::studio::{self, Options};
use std::f32::consts::PI;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

fn start(opts: Options) -> String {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    std::thread::spawn(move || studio::serve(l, opts));
    addr
}

fn voice(rate: u32, secs: f32, hz: f32) -> Vec<f32> {
    (0..(rate as f32 * secs) as usize)
        .map(|i| {
            let p = 2.0 * PI * hz * i as f32 / rate as f32;
            (1..=5).map(|h| (p * h as f32).sin() * 0.3 / h as f32).sum()
        })
        .collect()
}

/// (status line, headers, body)
fn call(addr: &str, req: &[u8]) -> (String, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let split = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..split]).into_owned();
    let (status, headers) = head.split_once("\r\n").unwrap_or((&head, ""));
    (status.to_string(), headers.to_string(), out[split + 4..].to_vec())
}

fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()))
}

fn post(addr: &str, path: &str, origin: &str, content_type: &str, body: &[u8]) -> (String, String, Vec<u8>) {
    let mut req = format!("POST {path} HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    req.extend_from_slice(body);
    call(addr, &req)
}

fn form(parts: &[(&str, &[u8])]) -> (String, Vec<u8>) {
    let b = "----farwireTestBoundary7MA4YWxk";
    let mut body = Vec::new();
    for (name, data) in parts {
        body.extend_from_slice(format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes());
        if *name == "audio" {
            body.extend_from_slice(b"; filename=\"take.wav\"\r\nContent-Type: audio/wav");
        }
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{b}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={b}"), body)
}

fn pitch_of(wav: &[u8]) -> f32 {
    let take = studio::decode_wav(wav, 600.0).unwrap();
    // Zero-crossing-free estimate: autocorrelation peak over the middle of the take.
    let x = &take.samples[take.samples.len() / 4..take.samples.len() * 3 / 4];
    let (lo, hi) = ((take.rate / 1000) as usize, (take.rate / 70) as usize);
    let best = (lo..hi).max_by(|&a, &b| {
        let ac = |t: usize| x.iter().zip(&x[t..]).map(|(p, q)| p * q).sum::<f32>();
        ac(a).total_cmp(&ac(b))
    });
    take.rate as f32 / best.unwrap() as f32
}

#[test]
fn health_info_and_cors() {
    let addr = start(Options::default());
    let (status, _, body) = call(&addr, b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(status.contains("200"), "{status}");
    assert_eq!(body, b"ok\n");
    let (status, headers, body) = call(&addr, b"GET /v1/info HTTP/1.1\r\nHost: x\r\nOrigin: https://mike-boodoo.github.io\r\n\r\n");
    assert!(status.contains("200"));
    assert_eq!(header(&headers, "access-control-allow-origin"), Some("https://mike-boodoo.github.io"));
    assert!(String::from_utf8_lossy(&body).contains("\"chromatic\""));
    // Preflight.
    let (status, headers, _) = call(&addr, b"OPTIONS /v1/autotune HTTP/1.1\r\nHost: x\r\nOrigin: http://localhost:5173\r\nAccess-Control-Request-Method: POST\r\n\r\n");
    assert!(status.contains("204"));
    assert_eq!(header(&headers, "access-control-allow-origin"), Some("http://localhost:5173"));
    // Another site can't post takes.
    let wav = studio::encode_wav(&voice(48_000, 0.3, 220.0), 1, 48_000);
    let (status, headers, _) = post(&addr, "/v1/autotune", "https://other.example", "audio/wav", &wav);
    assert!(status.contains("403"), "{status}");
    assert_eq!(header(&headers, "access-control-allow-origin"), None);
}

/// A take sung 45 cents sharp of A3 comes back on A3, from a browser-style form.
#[test]
fn tunes_a_take_from_a_form() {
    let addr = start(Options::default());
    let rate = 48_000;
    let sung = 220.0 * 2f32.powf(45.0 / 1200.0);
    let wav = studio::encode_wav(&voice(rate, 1.5, sung), 1, rate);
    let (ct, body) = form(&[("audio", &wav)]);
    let (status, headers, out) = post(&addr, "/v1/autotune?key=A&scale=minor&speed=0", "https://mike-boodoo.github.io", &ct, &body);
    assert!(status.contains("200"), "{status}: {}", String::from_utf8_lossy(&out));
    assert_eq!(header(&headers, "content-type"), Some("audio/wav"));
    let report = header(&headers, "x-studio-report").unwrap();
    assert!(report.contains("voiced=0.9") || report.contains("voiced=1.0"), "{report}");
    assert!(header(&headers, "x-studio-pitch").is_some_and(|p| p.contains(':')));
    let before = pitch_of(&wav);
    let after = pitch_of(&out);
    assert!((hz_to_midi(before) - 57.45).abs() < 0.15, "input {before}");
    assert!((hz_to_midi(after) - 57.0).abs() < 0.12, "output {after} Hz is {} semitones", hz_to_midi(after));
    assert_eq!(studio::decode_wav(&out, 600.0).unwrap().samples.len(), (rate as f32 * 1.5) as usize);
}

/// follow=midi: the voice goes to the MIDI track's notes; reverb makes it stereo with a tail.
#[test]
fn follows_midi_notes_with_reverb() {
    let addr = start(Options::default());
    let rate = 44_100;
    let wav = studio::encode_wav(&voice(rate, 1.0, midi_to_hz(55.2)), 1, rate);
    let (ct, body) = form(&[("notes", b"0 1 52\n"), ("audio", &wav)]);
    let (status, _, out) = post(&addr, "/v1/autotune?follow=midi&speed=0&reverb=0.4&room=0.5", "http://127.0.0.1:8000", &ct, &body);
    assert!(status.contains("200"), "{status}: {}", String::from_utf8_lossy(&out));
    let reader = hound::WavReader::new(std::io::Cursor::new(&out)).unwrap();
    assert_eq!(reader.spec().channels, 2);
    assert!(reader.duration() > rate, "reverb tail kept");
    // Mid-take pitch (the dry voice dominates): E3 (52) is nearest the voice's octave.
    let take = studio::decode_wav(&out, 600.0).unwrap();
    let mid = studio::encode_wav(&take.samples[..rate as usize], 1, rate);
    assert!((hz_to_midi(pitch_of(&mid)) - 52.0).abs() < 0.2, "{}", hz_to_midi(pitch_of(&mid)));
    // Without notes, follow=midi is refused.
    let (ct, body) = form(&[("audio", &wav)]);
    let (status, _, _) = post(&addr, "/v1/autotune?follow=midi", "http://127.0.0.1:8000", &ct, &body);
    assert!(status.contains("400"));
}

#[test]
fn limits() {
    let addr = start(Options { max_seconds: 1.0, max_body: 200_000, ..Options::default() });
    let long = studio::encode_wav(&voice(16_000, 2.0, 220.0), 1, 16_000);
    let (status, _, body) = post(&addr, "/v1/autotune", "http://localhost:3000", "audio/wav", &long);
    assert!(status.contains("400") && String::from_utf8_lossy(&body).contains("longer"), "{status}");
    let big = vec![0u8; 300_000];
    let (status, _, _) = post(&addr, "/v1/autotune", "http://localhost:3000", "audio/wav", &big);
    assert!(status.contains("413"), "{status}");
    let (status, _, _) = post(&addr, "/v1/autotune", "http://localhost:3000", "audio/wav", b"not a wav");
    assert!(status.contains("400"));
    let (status, _, _) = post(&addr, "/v1/autotune?scale=nope", "http://localhost:3000", "audio/wav", &long);
    assert!(status.contains("400"));
    // Chunked upload, as some proxies forward it.
    let wav = studio::encode_wav(&voice(16_000, 0.5, 220.0), 1, 16_000);
    let mut req = b"POST /v1/autotune HTTP/1.1\r\nHost: x\r\nContent-Type: audio/wav\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for c in wav.chunks(1000) {
        req.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
        req.extend_from_slice(c);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"0\r\n\r\n");
    let (status, _, out) = call(&addr, &req);
    assert!(status.contains("200"), "{status}");
    assert_eq!(studio::decode_wav(&out, 10.0).unwrap().samples.len(), 8_000);
}
