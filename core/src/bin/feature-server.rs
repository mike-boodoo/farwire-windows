//! farwire feature server: picks which preloaded effect every connected plugin runs.
//!
//!     feature-server [ADDR] [--file PATH] [--start none|reverb]
//!     feature-server push ADDR key=value...
//!
//! Serve it from a development environment, point the plugin's "Feature server"
//! box (or FARWIRE_FEATURE_SERVER) at it, then swap features with
//! `feature-server push`, curl, or by editing the `--file`.
use farwire::feature::{self, FeatureKind, FeatureSpec, FeatureState, DEFAULT_PORT};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "usage:
  feature-server [ADDR] [--file PATH] [--start none|reverb]
      ADDR    listen address (default 0.0.0.0:7450)
      --file  apply this file whenever it changes (lines like `feature = reverb`, `mix = 0.4`)
      --start the feature served at startup (default reverb, the preloaded effect)
  feature-server push ADDR key=value...
      swap the feature on a running server, e.g.
      feature-server push 127.0.0.1:7450 feature=none
      feature-server push 127.0.0.1:7450 feature=reverb mix=0.5 room=0.9";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("push") {
        let Some(addr) = args.get(1) else {
            eprintln!("{USAGE}");
            std::process::exit(2);
        };
        match feature::push(addr, &args[2..].join(" "), Duration::from_secs(5)) {
            Ok(spec) => println!("now serving: {}", spec.summary()),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let mut addr = format!("0.0.0.0:{DEFAULT_PORT}");
    let mut file = None;
    let mut start = FeatureSpec::preloaded_reverb();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--file" => file = it.next().map(PathBuf::from),
            "--start" => {
                let k = it.next().unwrap_or_default();
                start.kind = FeatureKind::parse(&k).unwrap_or_else(|| {
                    eprintln!("unknown feature `{k}`");
                    std::process::exit(2)
                });
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            other => addr = other.to_string(),
        }
    }
    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| {
        eprintln!("can't listen on {addr}: {e}");
        std::process::exit(1)
    });
    let state = FeatureState::new(start);
    println!("farwire feature server on http://{addr}/feature, serving: {}", state.get().summary());
    if let Some(path) = file {
        println!("watching {} for changes", path.display());
        feature::watch_file(path, state.clone(), true);
    }
    feature::serve(listener, state, true);
}
