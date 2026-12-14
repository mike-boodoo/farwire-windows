//! farwire dev server: virtual DAWs in a browser window.
//!
//!     cargo dev                  two DAWs in one session, the window opens
//!     cargo dev --daws 4         four
//!     cargo dev --help
//!
//! Each virtual DAW stands in for one producer's computer running farwire in a
//! real DAW: see `daw.rs`. They all reach each other through a relay, started here
//! unless `--relay` names one. The window (`ui.html`) is a mixer per DAW; add DAWs,
//! tracks and farwire instances to it while it runs.

mod api;
mod daw;
mod synth;

use api::App;
use serde_json::{json, Value};
use std::io::Read;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

const UI: &str = include_str!("ui.html");

const HELP: &str = "farwire dev server: virtual DAWs running farwire, in a browser window

usage: cargo dev [options]

  --daws N          start with N virtual DAWs (default 2; 0 for none). The first gets a
                    track sending a tone, the others a track receiving it.
  --no-session      don't put the starting DAWs in a session together
  --rate HZ         sample rate for new DAWs (default 48000)
  --block N         block size for new DAWs (default 256)
  --port N          serve the window on 127.0.0.1:N (default 7460, or the next free port)
  --relay ADDR      use this relay instead of starting one
  --relay-bind ADDR where the built-in relay listens (default 127.0.0.1:0, a free port);
                    0.0.0.0:7447 lets real DAWs on other machines join the same sessions
  --no-open         don't open a window; just print the address
";

struct Opts {
    daws: usize,
    session: bool,
    rate: u32,
    block: usize,
    port: u16,
    relay: Option<String>,
    relay_bind: String,
    open: bool,
}

fn parse_args() -> Result<Opts, String> {
    let mut o = Opts { daws: 2, session: true, rate: 48_000, block: 256, port: 7460, relay: None, relay_bind: "127.0.0.1:0".into(), open: true };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match a.as_str() {
            "--daws" => o.daws = val("--daws")?.parse().map_err(|_| "--daws: a number")?,
            "--no-session" => o.session = false,
            "--rate" => o.rate = val("--rate")?.parse().map_err(|_| "--rate: a number")?,
            "--block" => o.block = val("--block")?.parse().map_err(|_| "--block: a number")?,
            "--port" => o.port = val("--port")?.parse().map_err(|_| "--port: a number")?,
            "--relay" => o.relay = Some(val("--relay")?),
            "--relay-bind" => o.relay_bind = val("--relay-bind")?,
            "--no-open" => o.open = false,
            "-h" | "--help" => {
                print!("{HELP}");
                std::process::exit(0);
            }
            other => return Err(format!("unknown option {other} (see --help)")),
        }
    }
    Ok(o)
}

fn main() {
    let o = match parse_args() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("farwire-dev: {e}");
            std::process::exit(2);
        }
    };

    let relay = match o.relay.clone() {
        Some(r) => r,
        None => {
            let listener = TcpListener::bind(&o.relay_bind).unwrap_or_else(|e| {
                eprintln!("farwire-dev: can't start the relay on {}: {e}", o.relay_bind);
                std::process::exit(1);
            });
            let addr = listener.local_addr().expect("relay address");
            std::thread::Builder::new().name("relay".into()).spawn(move || farwire::net::run_relay(listener, None)).expect("relay thread");
            // Instances dial this; a wildcard bind is reached through loopback.
            if addr.ip().is_unspecified() {
                format!("127.0.0.1:{}", addr.port())
            } else {
                addr.to_string()
            }
        }
    };

    let (server, port) = (o.port..o.port.saturating_add(20))
        .find_map(|p| tiny_http::Server::http(("127.0.0.1", p)).ok().map(|s| (s, p)))
        .unwrap_or_else(|| {
            eprintln!("farwire-dev: no free port from {}", o.port);
            std::process::exit(1);
        });
    let url = format!("http://127.0.0.1:{port}/");

    let app = App::new(relay.clone(), o.rate, o.block);
    for _ in 0..o.daws {
        app.add_starter_daw();
    }
    if o.session && o.daws > 0 {
        let a = app.clone();
        std::thread::spawn(move || {
            if let Err(e) = a.session_for_all(None, "dev session") {
                eprintln!("farwire-dev: session: {e}");
            }
        });
    }
    {
        let a = app.clone();
        std::thread::Builder::new()
            .name("follow".into())
            .spawn(move || loop {
                a.follow_channels();
                std::thread::sleep(Duration::from_millis(250));
            })
            .expect("follow thread");
    }

    println!("farwire dev server: {url}");
    println!("  relay {relay}; {} virtual DAW(s) at {} Hz, {} samples a block", o.daws, o.rate, o.block);
    println!("  Ctrl+C stops it.");
    if o.open {
        open_window(&url);
    }

    let server = Arc::new(server);
    for req in server.incoming_requests() {
        let app = app.clone();
        std::thread::spawn(move || handle(&app, req, port));
    }
}

fn handle(app: &Arc<App>, mut req: tiny_http::Request, port: u16) {
    fn header(r: &tiny_http::Request, name: &'static str) -> Option<String> {
        r.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str().to_string())
    }
    // Only this machine's browser: a page from elsewhere can't name this host
    // (DNS rebinding), and can't send the custom header without a CORS preflight,
    // which this server never answers.
    let host = header(&req, "Host").unwrap_or_default();
    let host_ok = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].contains(&host);
    let method = req.method().as_str().to_uppercase();
    if !host_ok || (method != "GET" && header(&req, "X-Farwire-Dev").is_none()) {
        let _ = req.respond(tiny_http::Response::from_string("forbidden").with_status_code(403));
        return;
    }

    let url = req.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let content_type = |v: &str| tiny_http::Header::from_bytes("Content-Type", v).unwrap();

    match segs.as_slice() {
        [] if method == "GET" => {
            let _ = req.respond(tiny_http::Response::from_string(UI).with_header(content_type("text/html; charset=utf-8")));
        }
        ["api", "daws", d, "listen"] if method == "GET" => {
            let from = query.split('&').find_map(|kv| kv.strip_prefix("from=")).and_then(|v| v.parse().ok()).unwrap_or(0);
            match d.parse().ok().and_then(|d| app.daw(d)) {
                Some(daw) => {
                    let (pcm, next) = daw.listen(from);
                    let resp = tiny_http::Response::from_data(pcm)
                        .with_header(content_type("application/octet-stream"))
                        .with_header(tiny_http::Header::from_bytes("x-next", next.to_string()).unwrap())
                        .with_header(tiny_http::Header::from_bytes("x-rate", daw.rate.to_string()).unwrap());
                    let _ = req.respond(resp);
                }
                None => {
                    let _ = req.respond(tiny_http::Response::from_string("no such DAW").with_status_code(404));
                }
            }
        }
        ["api", rest @ ..] => {
            let mut text = String::new();
            let _ = req.as_reader().take(1 << 20).read_to_string(&mut text);
            let body: Value = if text.trim().is_empty() { json!({}) } else { serde_json::from_str(&text).unwrap_or(Value::Null) };
            let (code, out) = if body.is_null() {
                (400, json!({ "error": "the body isn't JSON" }))
            } else {
                match app.route(&method, rest, &body) {
                    Ok(v) => (200, v),
                    Err((code, msg)) => (code, json!({ "error": msg })),
                }
            };
            let resp = tiny_http::Response::from_string(out.to_string()).with_status_code(code).with_header(content_type("application/json"));
            let _ = req.respond(resp);
        }
        _ => {
            let _ = req.respond(tiny_http::Response::from_string("not found").with_status_code(404));
        }
    }
}

/// Opens the window: an app window (no tabs or address bar) in Edge or Chrome when
/// one is there, otherwise a tab in the default browser.
fn open_window(url: &str) {
    use std::process::{Command, Stdio};
    let quiet = |c: &mut Command| c.stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
    let app = format!("--app={url}");
    let opened = if cfg!(target_os = "windows") {
        // Edge comes with Windows 10 and 11.
        quiet(Command::new("cmd").args(["/C", "start", "", "msedge", &app])) || quiet(Command::new("cmd").args(["/C", "start", "", url]))
    } else if cfg!(target_os = "macos") {
        quiet(Command::new("open").args(["-na", "Google Chrome", "--args", &app])) || quiet(Command::new("open").arg(url))
    } else {
        ["google-chrome", "chromium", "chromium-browser", "microsoft-edge"].iter().any(|b| Command::new(b).arg(&app).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok())
            || quiet(Command::new("xdg-open").arg(url))
    };
    if !opened {
        println!("  Couldn't open a window; open {url} in a browser.");
    }
}
