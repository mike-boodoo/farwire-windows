//! Signed WebAssembly modules: signing, checking, and running them.

use farwire::module::*;
use farwire::reverb::{Reverb, ReverbParams};
use std::time::{Duration, Instant};

/// An ABI-1 module whose `fx_process` runs `body` over every sample, which is
/// on the stack as an f32 and must be left there. Buffers are at 1024 and 66560.
fn wat_module(body: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module
          (memory (export "memory") 3)
          (func (export "fx_abi_version") (result i32) i32.const 1)
          (func (export "fx_init") (param f32 i32) (result i32)
            (if (result i32) (i32.gt_u (local.get 1) (i32.const 16384)) (then i32.const 1) (else i32.const 0)))
          (func (export "fx_buffer") (param i32) (result i32)
            (i32.add (i32.const 1024) (i32.mul (local.get 0) (i32.const 65536))))
          (func (export "fx_set_param") (param i32 f32))
          (func $fx (param f32) (result f32) local.get 0 {body})
          (func (export "fx_process") (param $n i32) (local $i i32) (local $a i32)
            (loop $l
              (if (i32.lt_u (local.get $i) (local.get $n)) (then
                (local.set $a (i32.add (i32.const 1024) (i32.shl (local.get $i) (i32.const 2))))
                (f32.store (local.get $a) (call $fx (f32.load (local.get $a))))
                (local.set $a (i32.add (local.get $a) (i32.const 65536)))
                (f32.store (local.get $a) (call $fx (f32.load (local.get $a))))
                (local.set $i (i32.add (local.get $i) (i32.const 1)))
                (br $l))))))"#
    ))
    .unwrap()
}

fn gain(g: f32) -> Vec<u8> {
    wat_module(&format!("f32.const {g} f32.mul"))
}

fn keys() -> ([u8; 32], [u8; 32]) {
    generate_signing_key()
}

fn run(m: &mut ModuleInstance, input: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let (mut l, mut r) = (input.to_vec(), input.iter().map(|x| -x).collect::<Vec<_>>());
    m.process(&mut l, &mut r).unwrap();
    (l, r)
}

#[test]
fn a_signed_bundle_round_trips_and_verifies() {
    let (secret, public) = keys();
    assert_eq!(public_key_of(&secret), public);
    let b = ModuleBundle::sign(&secret, "gain", 7, gain(0.5)).unwrap();
    let back = ModuleBundle::decode(&b.encode()).unwrap();
    assert_eq!(back, b);
    back.verify(&public).unwrap();
    let info = ModuleInfo::parse(&b.info_text()).unwrap();
    assert_eq!((info.name.as_str(), info.version, info.size), ("gain", 7, b.wasm.len()));
    assert_eq!(info.hash, b.hash_hex());
    assert_eq!(key_from_hex(&key_to_hex(&public)).unwrap(), public);
}

#[test]
fn tampering_or_the_wrong_key_fails_verification() {
    let (secret, public) = keys();
    let (_, other) = keys();
    let b = ModuleBundle::sign(&secret, "gain", 3, gain(0.5)).unwrap();
    assert!(b.verify(&other).is_err(), "someone else's key");

    let mut code = b.clone();
    code.wasm = gain(4.0);
    assert!(code.verify(&public).is_err(), "swapped code");

    let mut version = b.clone();
    version.version = 99;
    assert!(version.verify(&public).is_err(), "a replayed module can't claim a new version");

    let mut name = b.clone();
    name.name = "other".into();
    assert!(name.verify(&public).is_err(), "renamed");

    let mut bytes = b.encode();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let flipped = ModuleBundle::decode(&bytes).unwrap();
    assert!(flipped.verify(&public).is_err(), "one flipped bit");
}

#[test]
fn malformed_bundles_are_refused() {
    let (secret, _) = keys();
    let good = ModuleBundle::sign(&secret, "gain", 1, gain(0.5)).unwrap().encode();
    assert!(ModuleBundle::decode(b"nope").is_err());
    assert!(ModuleBundle::decode(&good[..good.len() - 3]).is_err(), "truncated");
    let mut long = good.clone();
    long.push(0);
    assert!(ModuleBundle::decode(&long).is_err(), "trailing bytes");
    let mut huge = good.clone();
    let at = 4 + 8 + 64 + 2 + 4; // the wasm length
    huge[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(ModuleBundle::decode(&huge).is_err(), "a huge length must not allocate");
}

#[test]
fn modules_that_break_the_rules_are_refused_before_running() {
    let (secret, _) = keys();
    let importing = wat::parse_str(r#"(module (import "env" "open" (func)) (memory (export "memory") 1))"#).unwrap();
    let err = ModuleBundle::sign(&secret, "evil", 1, importing).unwrap_err();
    assert!(err.contains("imports"), "{err}");

    let missing = wat::parse_str(r#"(module (memory (export "memory") 1))"#).unwrap();
    assert!(ModuleBundle::sign(&secret, "empty", 1, missing).unwrap_err().contains("fx_"));

    assert!(ModuleBundle::sign(&secret, "junk", 1, b"\0asm junk".to_vec()).is_err());
    assert!(ModuleBundle::sign(&secret, "../etc", 1, gain(1.0)).is_err(), "bad name");
}

#[test]
fn a_new_version_changes_the_code_that_runs() {
    let (secret, _) = keys();
    let input: Vec<f32> = (0..256).map(|i| (i as f32 * 0.05).sin()).collect();

    let v1 = ModuleBundle::sign(&secret, "fx", 1, gain(0.5)).unwrap();
    let mut m1 = ModuleInstance::load(&v1, 48_000, 256).unwrap();
    let (l, r) = run(&mut m1, &input);
    for i in 0..input.len() {
        assert_eq!(l[i], input[i] * 0.5);
        assert_eq!(r[i], -input[i] * 0.5);
    }

    // v2 is different code, not a different setting: it folds the signal.
    let v2 = ModuleBundle::sign(&secret, "fx", 2, wat_module("f32.abs f32.const -1 f32.mul")).unwrap();
    let mut m2 = ModuleInstance::load(&v2, 48_000, 256).unwrap();
    let (l, r) = run(&mut m2, &input);
    for i in 0..input.len() {
        assert_eq!(l[i], -input[i].abs());
        assert_eq!(r[i], -input[i].abs());
    }
    assert_eq!((m1.version, m2.version), (1, 2));
}

#[test]
fn a_module_that_never_returns_is_stopped() {
    let (secret, _) = keys();
    let spin = wat_module("(loop $forever (br $forever))");
    let b = ModuleBundle::sign(&secret, "spin", 1, spin).unwrap();
    let t = Instant::now();
    let err = ModuleInstance::load(&b, 48_000, 256).err().expect("must not load");
    assert!(err.contains("first run"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
}

#[test]
fn a_module_that_traps_later_reports_a_fault() {
    let (secret, _) = keys();
    // Fine on silence (the warm-up), traps on anything louder.
    let b = ModuleBundle::sign(&secret, "flaky", 1, wat_module("(if (f32.gt (local.get 0) (f32.const 0.5)) (then unreachable))")).unwrap();
    let mut m = ModuleInstance::load(&b, 48_000, 64).unwrap();
    let (mut l, mut r) = (vec![0.9; 64], vec![0.0; 64]);
    assert_eq!(m.process(&mut l, &mut r), Err(ModuleFault::Trapped));
}

#[test]
fn a_module_whose_init_fails_or_asks_for_too_much_is_refused() {
    let (secret, _) = keys();
    let b = ModuleBundle::sign(&secret, "small", 1, gain(1.0)).unwrap();
    assert!(ModuleInstance::load(&b, 48_000, 100_000).unwrap_err().contains("fx_init"));

    let greedy = wat::parse_str(
        r#"(module (memory (export "memory") 1)
            (func (export "fx_abi_version") (result i32) i32.const 1)
            (func (export "fx_init") (param f32 i32) (result i32)
              (drop (memory.grow (i32.const 20000))) i32.const 0)
            (func (export "fx_buffer") (param i32) (result i32) (i32.const 1024))
            (func (export "fx_set_param") (param i32 f32))
            (func (export "fx_process") (param i32)))"#,
    )
    .unwrap();
    let b = ModuleBundle::sign(&secret, "greedy", 1, greedy).unwrap();
    // memory.grow past the cap fails (returns -1) instead of taking 1.3 GB.
    let m = ModuleInstance::load(&b, 48_000, 64).unwrap();
    drop(m);
}

/// The real reverb module from `modules/reverb`, if it has been built
/// (`cargo build --release --target wasm32-unknown-unknown` there), or the file
/// `FARWIRE_REVERB_WASM` names. CI always builds it.
fn real_reverb() -> Option<Vec<u8>> {
    let path = std::env::var("FARWIRE_REVERB_WASM").ok().unwrap_or_else(|| {
        concat!(env!("CARGO_MANIFEST_DIR"), "/../modules/reverb/target/wasm32-unknown-unknown/release/farwire_module_reverb.wasm").to_string()
    });
    match std::fs::read(&path) {
        Ok(b) => Some(b),
        Err(_) if std::env::var("FARWIRE_REVERB_WASM").is_ok() => panic!("FARWIRE_REVERB_WASM={path} can't be read"),
        Err(_) => {
            eprintln!("skipping: {path} not built");
            None
        }
    }
}

#[test]
fn the_reverb_module_sounds_like_the_builtin_reverb() {
    let Some(wasm) = real_reverb() else { return };
    let (secret, public) = keys();
    let b = ModuleBundle::sign(&secret, "reverb", 1, wasm).unwrap();
    b.verify(&public).unwrap();
    let mut m = ModuleInstance::load(&b, 48_000, 256).unwrap();
    let (mix, p) = (0.4, ReverbParams { room: 0.9, damp: 0.3, width: 0.8 });
    m.set_params([mix, p.room, p.damp, p.width]).unwrap();

    let mut native = Reverb::new(48_000);
    native.set_params(p);
    let mut worst = 0f32;
    for block in 0..200 {
        let l: Vec<f32> = (0..256).map(|i| (((block * 256 + i) as f32) * 0.031).sin() * 0.5).collect();
        let r: Vec<f32> = (0..256).map(|i| (((block * 256 + i) as f32) * 0.017).cos() * 0.5).collect();
        let (mut ml, mut mr) = (l.clone(), r.clone());
        m.process(&mut ml, &mut mr).unwrap();
        for i in 0..256 {
            let (wl, wr) = native.tick(l[i], r[i]);
            worst = worst.max((ml[i] - (l[i] + wl * mix * 3.0)).abs()).max((mr[i] - (r[i] + wr * mix * 3.0)).abs());
        }
    }
    assert!(worst < 1e-5, "module and builtin reverb differ by {worst}");
}

#[test]
fn the_server_publishes_only_newer_modules_with_the_write_token() {
    use farwire::feature::{self, Endpoint, FeatureSpec, FeatureState, ServerOptions};
    let (secret, public) = keys();
    let (stranger, _) = keys();
    let file = std::env::temp_dir().join(format!("farwire-module-test-{}.fwm", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let start = |key: Option<[u8; 32]>| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let state = FeatureState::new(FeatureSpec::default()).with_module_file(file.clone()).unwrap();
        let opts = ServerOptions { module_key: key, ..ServerOptions::new("w") };
        std::thread::spawn(move || feature::serve(listener, state, opts));
        addr
    };
    let t = Duration::from_secs(5);
    let addr = start(Some(public));
    let (anyone, ci) = (Endpoint::new(addr.clone()), Endpoint::new(addr).with_token("w"));
    let v = |n, key: &[u8; 32]| ModuleBundle::sign(key, "fx", n, gain(n as f32)).unwrap();

    assert_eq!(feature::fetch_module_info(&anyone, t).unwrap(), None, "nothing published yet");
    assert!(feature::publish_module(&anyone, &v(1, &secret), t).unwrap_err().contains("401"), "needs the write token");
    assert!(feature::publish_module(&ci, &v(1, &stranger), t).unwrap_err().contains("403"), "this server only takes our key");

    let info = feature::publish_module(&ci, &v(2, &secret), t).unwrap();
    assert_eq!((info.name.as_str(), info.version), ("fx", 2));
    assert!(feature::publish_module(&ci, &v(2, &secret), t).unwrap_err().contains("409"), "same version");
    assert!(feature::publish_module(&ci, &v(1, &secret), t).unwrap_err().contains("409"), "rollback");

    let got = feature::fetch_module(&anyone, t).unwrap();
    assert_eq!(got, v(2, &secret));
    got.verify(&public).unwrap();
    assert_eq!(feature::fetch_module_info(&anyone, t).unwrap().unwrap().hash, got.hash_hex());

    // A restarted server still has it.
    let again = Endpoint::new(start(None));
    assert_eq!(feature::fetch_module_info(&again, t).unwrap().unwrap().version, 2);
    let _ = std::fs::remove_file(&file);
}
