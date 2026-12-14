//! farwire feature server: picks which preloaded effect every connected plugin runs,
//! and the banner messages scrolling across its window.
//!
//!     feature-server [ADDR] [--token T] [--read-token T] [--cert PEM --key PEM | --self-signed OUT]
//!     feature-server push ADDR key=value...
//!     feature-server say ADDR [MESSAGE...]
//!     feature-server keygen [--out FILE]
//!     feature-server publish ADDR FILE.wasm --name NAME --version N [--key-file FILE]
//!
//! Serve it from a development environment, point the plugin's "Feature server"
//! box (or FARWIRE_FEATURE_SERVER) at it, then swap features with
//! `feature-server push`, curl, or by editing the `--file`. `say` sets the messages
//! the plugin scrolls across the top of its window (a CI/CD step can call it).
//! Changes need the write token. `publish` signs a WebAssembly module and
//! publishes it; plugins that trust the signing key run it (`feature=module`).
use farwire::feature::{self, Endpoint, FeatureKind, FeatureSpec, FeatureState, ServerOptions, DEFAULT_PORT};
use farwire::module::{self, ModuleBundle};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "usage:
  feature-server [ADDR] [options]
      ADDR              listen address (default 0.0.0.0:7450)
      --token T         the write token, needed to change anything (default: $FARWIRE_FEATURE_TOKEN,
                        else a random one, printed at startup)
      --read-token T    also require this (or the write token) to read the feature and messages
                        (default: $FARWIRE_FEATURE_READ_TOKEN; unset: anyone can read)
      --cert PEM --key PEM
                        serve https with this certificate chain and private key
      --self-signed OUT serve https with a new self-signed certificate, written to OUT for
                        clients to trust (FARWIRE_FEATURE_CA, or --ca); valid for localhost,
                        127.0.0.1 and every --name
      --name HOST       another host name or IP for --self-signed (repeatable)
      --file PATH       apply this file whenever it changes (lines like `feature = reverb`, `mix = 0.4`)
      --messages PATH   serve this file's lines as the plugin's banner messages, re-read when it changes
      --start KIND      the feature served at startup: none, reverb or module (default reverb)
      --module-file PATH keep the published module here, so it survives restarts
      --module-key HEX  only accept modules signed by this public key
                        (default: $FARWIRE_MODULE_PUBLIC_KEY; plugins check signatures either way)

  feature-server push ADDR [--token T] [--ca PEM] key=value...
      swap the feature on a running server, e.g.
      feature-server push https://dev.example.com:7450 feature=none
      feature-server push 127.0.0.1:7450 feature=reverb mix=0.5 room=0.9

  feature-server say ADDR [--token T] [--ca PEM] [MESSAGE...]
      replace the banner messages scrolling across the plugin window (none: clear them), e.g.
      feature-server say 127.0.0.1:7450 \"Build 142 deployed\" \"Session at 8pm\"

  feature-server keygen [--out FILE]
      make a module signing key pair: the secret key goes to FILE (default
      farwire-module.key, never overwritten), the public key is printed. Build
      plugins with FARWIRE_MODULE_PUBLIC_KEY=<public key> so they trust it.

  feature-server publish ADDR FILE.wasm --name NAME --version N [--key-file FILE] [--token T] [--ca PEM]
      check, sign and publish a WebAssembly module; every plugin that trusts the key
      and plays `feature=module` swaps to it within a second. The secret key comes
      from --key-file or $FARWIRE_MODULE_SIGNING_KEY (hex). N must grow every time.

  push, say and publish read the token from $FARWIRE_FEATURE_TOKEN and extra trusted
  certificates from $FARWIRE_FEATURE_CA when --token and --ca are not given.";

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// `push`/`say`: ADDR, then --token/--ca anywhere, the rest are words.
fn client_args(args: &[String]) -> (Endpoint, Vec<String>) {
    let mut it = args.iter();
    let Some(addr) = it.next() else {
        eprintln!("{USAGE}");
        std::process::exit(2)
    };
    let mut ep = Endpoint::new(addr.clone());
    ep.token = env("FARWIRE_FEATURE_TOKEN").unwrap_or_default();
    ep.ca_file = env("FARWIRE_FEATURE_CA").map(PathBuf::from);
    let mut rest = Vec::new();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--token" => ep.token = it.next().cloned().unwrap_or_else(|| fail("--token needs a value")),
            "--ca" => ep.ca_file = Some(it.next().map(PathBuf::from).unwrap_or_else(|| fail("--ca needs a file"))),
            _ => rest.push(a.clone()),
        }
    }
    (ep, rest)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let timeout = Duration::from_secs(5);
    match args.first().map(String::as_str) {
        Some("push") => {
            let (ep, words) = client_args(&args[1..]);
            match feature::push(&ep, &words.join(" "), timeout) {
                Ok(spec) => println!("now serving: {}", spec.summary()),
                Err(e) => fail(e),
            }
            return;
        }
        Some("say") => {
            let (ep, messages) = client_args(&args[1..]);
            match feature::push_messages(&ep, &messages, timeout) {
                Ok(list) if list.is_empty() => println!("banner cleared"),
                Ok(list) => println!("banner now shows {} message(s): {}", list.len(), list.join(" | ")),
                Err(e) => fail(e),
            }
            return;
        }
        Some("keygen") => {
            let mut out = PathBuf::from("farwire-module.key");
            let mut it = args[1..].iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--out" => out = it.next().map(PathBuf::from).unwrap_or_else(|| fail("--out needs a file")),
                    other => fail(format!("unknown option {other}\n\n{USAGE}")),
                }
            }
            let (secret, public) = module::generate_signing_key();
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&out)
                .unwrap_or_else(|e| fail(format!("can't create {}: {e} (it is never overwritten)", out.display())));
            use std::io::Write;
            writeln!(f, "{}", module::key_to_hex(&secret)).unwrap_or_else(|e| fail(e));
            println!("secret signing key written to {} (keep it secret: whoever has it can ship code to every plugin)", out.display());
            println!("public key: {}", module::key_to_hex(&public));
            println!("  build plugins with FARWIRE_MODULE_PUBLIC_KEY={} so they trust it", module::key_to_hex(&public));
            return;
        }
        Some("publish") => {
            let (ep, words) = client_args(&args[1..]);
            let (mut file, mut name, mut version, mut key_file) = (None, None, None, None);
            let mut it = words.into_iter();
            while let Some(a) = it.next() {
                let mut value = || it.next().unwrap_or_else(|| fail(format!("{a} needs a value")));
                match a.as_str() {
                    "--name" => name = Some(value()),
                    "--version" => version = Some(value().parse::<u64>().unwrap_or_else(|_| fail("--version must be a whole number"))),
                    "--key-file" => key_file = Some(value()),
                    other if other.starts_with("--") => fail(format!("unknown option {other}\n\n{USAGE}")),
                    other => file = Some(PathBuf::from(other)),
                }
            }
            let file = file.unwrap_or_else(|| fail("publish needs the .wasm file"));
            let name = name.unwrap_or_else(|| fail("publish needs --name"));
            let version = version.unwrap_or_else(|| fail("publish needs --version"));
            let key_hex = match key_file {
                Some(f) => std::fs::read_to_string(&f).unwrap_or_else(|e| fail(format!("can't read {f}: {e}"))),
                None => env("FARWIRE_MODULE_SIGNING_KEY").unwrap_or_else(|| fail("publish needs --key-file or FARWIRE_MODULE_SIGNING_KEY")),
            };
            let secret = module::key_from_hex(&key_hex).unwrap_or_else(|e| fail(format!("signing key: {e}")));
            let wasm = std::fs::read(&file).unwrap_or_else(|e| fail(format!("can't read {}: {e}", file.display())));
            let bundle = ModuleBundle::sign(&secret, &name, version, wasm).unwrap_or_else(|e| fail(format!("{}: {e}", file.display())));
            // Run it once here, so a module that can't start is caught before plugins download it.
            module::ModuleInstance::load(&bundle, 48_000, 1024).unwrap_or_else(|e| fail(format!("{}: {e}", file.display())));
            match feature::publish_module(&ep, &bundle, Duration::from_secs(30)) {
                Ok(info) => println!(
                    "published {} v{} ({} bytes, blake3 {}), signed by {}",
                    info.name,
                    info.version,
                    info.size,
                    &info.hash[..16.min(info.hash.len())],
                    module::key_to_hex(&module::public_key_of(&secret))
                ),
                Err(e) => fail(e),
            }
            return;
        }
        _ => {}
    }

    let mut addr = format!("0.0.0.0:{DEFAULT_PORT}");
    let mut file = None;
    let mut messages = None;
    let mut start = FeatureSpec::preloaded_reverb();
    let mut token = env("FARWIRE_FEATURE_TOKEN");
    let mut read_token = env("FARWIRE_FEATURE_READ_TOKEN");
    let (mut cert, mut key, mut self_signed) = (None, None, None);
    let mut module_file = None;
    let mut module_key = env("FARWIRE_MODULE_PUBLIC_KEY");
    let mut names = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    let mut it = args.into_iter();
    let value = |it: &mut std::vec::IntoIter<String>, flag: &str| it.next().unwrap_or_else(|| fail(format!("{flag} needs a value")));
    while let Some(a) = it.next() {
        match a.as_str() {
            "--file" => file = Some(PathBuf::from(value(&mut it, &a))),
            "--messages" => messages = Some(PathBuf::from(value(&mut it, &a))),
            "--token" => token = Some(value(&mut it, &a)),
            "--read-token" => read_token = Some(value(&mut it, &a)),
            "--cert" => cert = Some(PathBuf::from(value(&mut it, &a))),
            "--key" => key = Some(PathBuf::from(value(&mut it, &a))),
            "--self-signed" => self_signed = Some(PathBuf::from(value(&mut it, &a))),
            "--name" => names.push(value(&mut it, &a)),
            "--module-file" => module_file = Some(PathBuf::from(value(&mut it, &a))),
            "--module-key" => module_key = Some(value(&mut it, &a)),
            "--start" => {
                let k = value(&mut it, &a);
                start.kind = FeatureKind::parse(&k).unwrap_or_else(|| fail(format!("unknown feature `{k}`")));
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            other if other.starts_with("--") => fail(format!("unknown option {other}\n\n{USAGE}")),
            other => addr = other.to_string(),
        }
    }

    let tls = match (cert, key, self_signed) {
        (Some(c), Some(k), None) => Some(feature::tls_from_pem_files(&c, &k).unwrap_or_else(|e| fail(e))),
        (None, None, Some(out)) => {
            let (cfg, pem) = feature::tls_self_signed(&names).unwrap_or_else(|e| fail(e));
            std::fs::write(&out, pem).unwrap_or_else(|e| fail(format!("can't write {}: {e}", out.display())));
            println!("self-signed certificate for {} written to {}", names.join(", "), out.display());
            println!("  plugins and push/say must trust it: FARWIRE_FEATURE_CA={}", out.display());
            Some(cfg)
        }
        (None, None, None) => None,
        _ => fail("use either --cert with --key, or --self-signed"),
    };

    let generated = token.is_none();
    let token = token.unwrap_or_else(feature::generate_token);
    let listener = TcpListener::bind(&addr).unwrap_or_else(|e| fail(format!("can't listen on {addr}: {e}")));
    let scheme = if tls.is_some() { "https" } else { "http" };
    let module_key = module_key.map(|k| module::key_from_hex(&k).unwrap_or_else(|e| fail(format!("--module-key: {e}"))));
    let mut state = FeatureState::new(start);
    if let Some(path) = module_file {
        state = state.with_module_file(path).unwrap_or_else(|e| fail(e));
    }
    println!("farwire feature server on {scheme}://{addr}/feature, serving: {}", state.get().summary());
    if generated {
        println!("write token (needed to change the feature or messages): {token}");
        println!("  e.g. FARWIRE_FEATURE_TOKEN={token} feature-server push ...");
    } else {
        println!("write token: set");
    }
    println!("reading: {}", if read_token.is_some() { "needs the read token" } else { "open to anyone who can reach the server" });
    let loopback = addr.parse::<SocketAddr>().map(|a| a.ip().is_loopback()).unwrap_or(false);
    if tls.is_none() && !loopback {
        println!("warning: plain http on a non-local address sends tokens in the clear; use --cert/--key or --self-signed, or a tunnel");
    }
    match state.module() {
        Some(m) => println!("module: {} v{}", m.name, m.version),
        None => println!("module: none yet (publish one with `feature-server publish`)"),
    }
    if let Some(k) = &module_key {
        println!("modules must be signed by {}", module::key_to_hex(k));
    }
    if let Some(path) = file {
        println!("watching {} for changes", path.display());
        feature::watch_file(path, state.clone(), true);
    }
    if let Some(path) = messages {
        println!("serving banner messages from {}", path.display());
        feature::watch_messages_file(path, state.clone(), true);
    }
    feature::serve(listener, state, ServerOptions { write_token: token, read_token, tls, module_key, log: true });
}
