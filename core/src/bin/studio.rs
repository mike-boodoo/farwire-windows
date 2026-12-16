//! farwire cloud studio: the effects rack of a virtual DAW, as a web service.
//! The Nanofax website's Studio page sends recorded takes here for pitch correction.
//!
//! ```text
//! studio [ADDR] [--allow-origin ORIGIN]... [--max-seconds S] [--jobs N] [--quiet]
//! ```
//!
//! ADDR defaults to 0.0.0.0:$PORT when PORT is set (Render and similar hosts), else
//! 0.0.0.0:7470. See `farwire::studio` for the HTTP API.
use farwire::studio::{self, Options, DEFAULT_PORT};
use std::net::TcpListener;

const USAGE: &str = "usage: studio [ADDR] [options]
      ADDR                 listen address (default 0.0.0.0:$PORT, or 0.0.0.0:7470)
      --allow-origin O     a web origin allowed to call it from a browser (repeatable;
                           `*` for any, `http://localhost:*` for any port). Default:
                           $FARWIRE_STUDIO_ORIGINS (comma separated), else
                           https://mike-boodoo.github.io and localhost
      --max-seconds S      longest take accepted (default 300)
      --jobs N             takes processed at once (default 2)
      --quiet              don't log each take";

fn main() {
    let mut opts = Options { log: true, ..Options::default() };
    if let Ok(list) = std::env::var("FARWIRE_STUDIO_ORIGINS") {
        let list: Vec<String> = list.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if !list.is_empty() {
            opts.allow_origins = list;
        }
    }
    let mut addr = None;
    let mut origins = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut value = |name: &str| args.next().unwrap_or_else(|| fail(&format!("{name} needs a value")));
        match a.as_str() {
            "--allow-origin" => origins.push(value("--allow-origin")),
            "--max-seconds" => opts.max_seconds = value("--max-seconds").parse().unwrap_or_else(|_| fail("--max-seconds: not a number")),
            "--jobs" => opts.jobs = value("--jobs").parse().unwrap_or_else(|_| fail("--jobs: not a number")),
            "--quiet" => opts.log = false,
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            s if s.starts_with('-') => fail(&format!("unknown option {s}\n{USAGE}")),
            s => addr = Some(s.to_string()),
        }
    }
    if !origins.is_empty() {
        opts.allow_origins = origins;
    }
    let addr = addr.unwrap_or_else(|| match std::env::var("PORT") {
        Ok(p) if !p.trim().is_empty() => format!("0.0.0.0:{}", p.trim()),
        _ => format!("0.0.0.0:{DEFAULT_PORT}"),
    });
    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| fail(&format!("can't listen on {addr}: {e}")));
    println!("farwire cloud studio on http://{} (origins: {})", listener.local_addr().map(|a| a.to_string()).unwrap_or(addr), opts.allow_origins.join(", "));
    studio::serve(listener, opts);
}

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(2)
}
