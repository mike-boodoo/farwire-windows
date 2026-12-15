//! The dev environment's virtual mixer: virtual DAWs running farwire, served to a
//! browser on this machine. `cargo dev` runs it on its own; the plugin starts one
//! inside the DAW (see `devenv.rs`) so a real DAW and a virtual one share a session.

pub mod api;
pub mod daw;
pub mod synth;

use api::App;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::Arc;

const UI: &str = include_str!("ui.html");

/// Serves `app` on 127.0.0.1, on the first free port from `port`. Returns the port;
/// the server runs on its own threads until the process ends.
pub fn serve(app: Arc<App>, port: u16) -> Result<u16, String> {
    let (server, port) = (port..port.saturating_add(20))
        .find_map(|p| tiny_http::Server::http(("127.0.0.1", p)).ok().map(|s| (s, p)))
        .ok_or_else(|| format!("no free port from {port}"))?;
    std::thread::Builder::new()
        .name("farwire-dev-http".into())
        .spawn(move || {
            for req in server.incoming_requests() {
                let app = app.clone();
                let _ = std::thread::Builder::new().name("farwire-dev-req".into()).spawn(move || handle(&app, req, port));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(port)
}

/// Picks channels for receive instances a few times a second, as a producer would.
pub fn follow_forever(app: Arc<App>) {
    let _ = std::thread::Builder::new().name("farwire-dev-follow".into()).spawn(move || loop {
        app.follow_channels();
        std::thread::sleep(std::time::Duration::from_millis(250));
    });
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

/// Opens `url` as an app window (no tabs or address bar) in Edge or Chrome when one
/// is there, otherwise in the default browser. False if nothing opened.
pub fn open_window(url: &str) -> bool {
    use std::process::{Command, Stdio};
    let quiet = |c: &mut Command| c.stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
    let app = format!("--app={url}");
    if cfg!(target_os = "windows") {
        // Edge comes with Windows 10 and 11.
        quiet(Command::new("cmd").args(["/C", "start", "", "msedge", &app])) || open_browser(url)
    } else if cfg!(target_os = "macos") {
        quiet(Command::new("open").args(["-na", "Google Chrome", "--args", &app])) || open_browser(url)
    } else {
        ["google-chrome", "chromium", "chromium-browser", "microsoft-edge"].iter().any(|b| Command::new(b).arg(&app).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok())
            || open_browser(url)
    }
}

/// Opens `url` in the default browser. False if nothing opened.
pub fn open_browser(url: &str) -> bool {
    use std::process::{Command, Stdio};
    let mut c = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", "start", "", url]);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(url);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    c.stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}
