//! farwire relay. Run one where every DAW can reach it (a small server, or a computer
//! on your network) and they can meet there from anywhere.
//!
//! ```text
//! relay [ADDR] [--data DIR] [--tls ADDR (--cert FILE --key FILE | --self-signed NAME)]
//!       [--ws ADDR [--trust-forwarded]] [--no-plain] [--max-per-ip N] [--block ID]...
//! relay --check RELAY
//! ```
use farwire::net::{Client, Relay};
use farwire::tls::ServerTls;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;

const USAGE: &str = "\
usage: relay [ADDR] [options]
       relay --check RELAY

  ADDR                 plain listen address (default 0.0.0.0:7447)
  --data DIR           keep sessions here so they survive restarts
  --tls ADDR           also listen with TLS here, e.g. 0.0.0.0:443
  --cert FILE          the TLS certificate chain (PEM), e.g. Let's Encrypt's fullchain.pem
  --key FILE           its private key (PEM), e.g. privkey.pem
                       (both are read again when they change, so renewals need no restart)
  --self-signed NAME   make a certificate for NAME instead (a host name or IP address);
                       it's kept as relay-cert.pem in the data directory, and DAWs trust it
                       with FARWIRE_RELAY_CA=relay-cert.pem
  --ws ADDR            also take WebSocket connections on plain HTTP here, for a web host
                       that puts its own HTTPS in front (Render, Fly, a reverse proxy);
                       DAWs connect as wss://host. Web browsers get the public directory:
                       /browse lists public sessions and people (also /api/browse as JSON)
  --trust-forwarded    behind such a proxy: limit connections by the address in
                       X-Forwarded-For, not the proxy's
  --no-plain           no plain TCP listener (TLS and/or WebSocket only)
  --max-per-ip N       at most N connections at once from one address (default 64; 0: no limit)
  --block ID           hide a public session (its room id) or a person (their id), in hex,
                       from the public directory; repeat for more. Also read, every minute,
                       from blocked.txt in the data directory (one per line) and from
                       FARWIRE_RELAY_BLOCK (separated by commas)
  --check RELAY        see whether a relay answers, e.g. --check tls://relay.example.com

DAWs reach a plain relay as host:7447, a TLS relay as tls://host (port 443) or
tls://host:port, and a WebSocket relay behind HTTPS as wss://host.

ADDR, --tls and --ws addresses may say $PORT, which is replaced by the PORT environment
variable (10000 when it isn't set), as web hosts expect: --ws 0.0.0.0:$PORT";

fn main() {
    let mut plain = Some("0.0.0.0:7447".to_string());
    let mut no_plain = false;
    let mut tls_addr = None;
    let (mut cert, mut key, mut self_signed) = (None, None, None);
    let mut data = None;
    let mut max_per_ip = 64usize;
    let mut ws_addr = None;
    let mut trust_forwarded = false;
    let mut blocked = Vec::new();
    let mut args = std::env::args().skip(1);
    let need = |v: Option<String>, flag: &str| v.unwrap_or_else(|| fail(&format!("{flag} needs a value")));
    while let Some(a) = args.next() {
        match a.as_str() {
            "--data" => data = Some(PathBuf::from(need(args.next(), "--data"))),
            "--tls" => tls_addr = Some(need(args.next(), "--tls")),
            "--cert" => cert = Some(PathBuf::from(need(args.next(), "--cert"))),
            "--key" => key = Some(PathBuf::from(need(args.next(), "--key"))),
            "--self-signed" => self_signed = Some(need(args.next(), "--self-signed")),
            "--no-plain" => no_plain = true,
            "--ws" => ws_addr = Some(need(args.next(), "--ws")),
            "--trust-forwarded" => trust_forwarded = true,
            "--max-per-ip" => max_per_ip = need(args.next(), "--max-per-ip").parse().unwrap_or_else(|_| fail("--max-per-ip needs a number")),
            "--block" => {
                let id = need(args.next(), "--block");
                blocked.push(farwire::room::parse_room_hex(id.trim()).unwrap_or_else(|| fail("--block needs a 64-character hex id")));
            }
            "--check" => return check(&need(args.next(), "--check")),
            "-h" | "--help" => return println!("{USAGE}"),
            other if other.starts_with('-') => fail(&format!("unknown option {other}")),
            other => plain = Some(other.to_string()),
        }
    }
    if no_plain {
        plain = None;
    }
    let port = std::env::var("PORT").ok().filter(|p| p.parse::<u16>().is_ok()).unwrap_or_else(|| "10000".into());
    let expand = |a: String| a.replace("$PORT", &port);
    let (plain, tls_addr, ws_addr) = (plain.map(expand), tls_addr.map(expand), ws_addr.map(expand));

    let tls = match (&tls_addr, cert, key, self_signed) {
        (None, None, None, None) => None,
        (None, ..) => fail("--cert, --key and --self-signed go with --tls ADDR"),
        (Some(_), Some(c), Some(k), None) => Some(ServerTls::from_pem_files(&c, &k).unwrap_or_else(|e| fail(&e))),
        (Some(_), None, None, Some(name)) => {
            // Kept in the data directory and reused, so DAWs that trust it keep working.
            let dir = data.clone().unwrap_or_else(|| PathBuf::from("."));
            let _ = std::fs::create_dir_all(&dir);
            let (cert, key) = (dir.join("relay-cert.pem"), dir.join("relay-key.pem"));
            if !cert.exists() || !key.exists() {
                let ck = rcgen::generate_simple_self_signed(vec![name.clone()]).unwrap_or_else(|e| fail(&format!("can't make a certificate: {e}")));
                std::fs::write(&key, ck.key_pair.serialize_pem()).unwrap_or_else(|e| fail(&format!("can't save {}: {e}", key.display())));
                std::fs::write(&cert, ck.cert.pem()).unwrap_or_else(|e| fail(&format!("can't save {}: {e}", cert.display())));
                println!("made a self-signed certificate for {name}");
            }
            println!("self-signed certificate: {}", cert.display());
            println!("  DAWs connect with FARWIRE_RELAY_CA set to a copy of that file");
            Some(ServerTls::from_pem_files(&cert, &key).unwrap_or_else(|e| fail(&e)))
        }
        (Some(_), ..) => fail("--tls needs either --cert and --key, or --self-signed NAME"),
    };
    if plain.is_none() && tls.is_none() && ws_addr.is_none() {
        fail("--no-plain leaves nothing to listen on; add --tls or --ws");
    }

    let relay = Relay::new(data.clone());
    relay.set_max_connections_per_ip(max_per_ip);
    relay.block(blocked);
    match &data {
        Some(d) => println!("storing sessions in {}", d.display()),
        None => println!("sessions are kept in memory only (add --data DIR to keep them)"),
    }
    let mut threads = Vec::new();
    if let (Some(addr), Some(tls)) = (tls_addr, tls) {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| fail(&format!("can't listen on {addr}: {e}")));
        println!("farwire relay listening with TLS on {addr}");
        let relay = relay.clone();
        threads.push(std::thread::spawn(move || relay.serve(listener, Some(tls))));
    }
    if let Some(addr) = ws_addr {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| fail(&format!("can't listen on {addr}: {e}")));
        println!("farwire relay taking WebSocket connections on {addr}{}", if trust_forwarded { " (behind a proxy)" } else { "" });
        let relay = relay.clone();
        threads.push(std::thread::spawn(move || relay.serve_ws(listener, trust_forwarded)));
    }
    if let Some(addr) = plain {
        let listener = TcpListener::bind(&addr).unwrap_or_else(|e| fail(&format!("can't listen on {addr}: {e}")));
        println!("farwire relay listening on {addr}");
        let relay: Arc<Relay> = relay.clone();
        threads.push(std::thread::spawn(move || relay.serve(listener, None)));
    }
    for t in threads {
        let _ = t.join();
    }
}

fn check(addr: &str) {
    match Client::ping(addr) {
        Ok(t) => println!("{addr} answers: a farwire relay, {} ms round trip", t.as_millis()),
        Err(e) => {
            eprintln!("{addr} doesn't answer as a farwire relay: {e}");
            std::process::exit(1);
        }
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("relay: {msg}\n\n{USAGE}");
    std::process::exit(2);
}
