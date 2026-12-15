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

use farwire_plugin::devserver::{self, api::App};
use std::net::TcpListener;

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
    devserver::follow_forever(app.clone());
    let port = devserver::serve(app.clone(), o.port).unwrap_or_else(|e| {
        eprintln!("farwire-dev: {e}");
        std::process::exit(1);
    });
    let url = format!("http://127.0.0.1:{port}/");

    println!("farwire dev server: {url}");
    println!("  relay {relay}; {} virtual DAW(s) at {} Hz, {} samples a block", o.daws, o.rate, o.block);
    println!("  Ctrl+C stops it.");
    if o.open && !devserver::open_window(&url) {
        println!("  Couldn't open a window; open {url} in a browser.");
    }
    loop {
        std::thread::park();
    }
}
