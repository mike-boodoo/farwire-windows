//! farwire feature server: picks which preloaded effect every connected plugin runs.
//!
//!     feature-server [ADDR] [--file PATH] [--start none|reverb]
//!     feature-server push ADDR key=value...
//!     feature-server say ADDR [MESSAGE...]
//!
//! Serve it from a development environment, point the plugin's "Feature server"
//! box (or FARWIRE_FEATURE_SERVER) at it, then swap features with
//! `feature-server push`, curl, or by editing the `--file`. `say` sets the messages
//! the plugin scrolls across the top of its window (a CI/CD step can call it).
use farwire::feature::{self, FeatureKind, FeatureSpec, FeatureState, DEFAULT_PORT};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "usage:
  feature-server [ADDR] [--file PATH] [--messages PATH] [--start none|reverb]
      ADDR        listen address (default 0.0.0.0:7450)
      --file      apply this file whenever it changes (lines like `feature = reverb`, `mix = 0.4`)
      --messages  serve this file's lines as the plugin's banner messages, re-read when it changes
      --start     the feature served at startup (default reverb, the preloaded effect)
  feature-server push ADDR key=value...
      swap the feature on a running server, e.g.
      feature-server push 127.0.0.1:7450 feature=none
      feature-server push 127.0.0.1:7450 feature=reverb mix=0.5 room=0.9
  feature-server say ADDR [MESSAGE...]
      replace the banner messages scrolling across the plugin window (none: clear them), e.g.
      feature-server say 127.0.0.1:7450 \"Build 142 deployed\" \"Session at 8pm\"";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("say") {
        let Some(addr) = args.get(1) else {
            eprintln!("{USAGE}");
            std::process::exit(2);
        };
        match feature::push_messages(addr, &args[2..], Duration::from_secs(5)) {
            Ok(list) if list.is_empty() => println!("banner cleared"),
            Ok(list) => println!("banner now shows {} message(s): {}", list.len(), list.join(" | ")),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }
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
    let mut messages = None;
    let mut start = FeatureSpec::preloaded_reverb();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--file" => file = it.next().map(PathBuf::from),
            "--messages" => messages = it.next().map(PathBuf::from),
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
    if let Some(path) = messages {
        println!("serving banner messages from {}", path.display());
        feature::watch_messages_file(path, state.clone(), true);
    }
    feature::serve(listener, state, true);
}
