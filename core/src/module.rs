//! Modules: plugin code that changes in place.
//!
//! A module is WebAssembly the plugin downloads from its feature server and runs
//! on the audio thread, so new DSP code reaches every running plugin without a
//! download or a DAW restart. It is sandboxed: it imports nothing, so it can only
//! compute on the audio the host hands it, and it is metered, so a module that
//! loops forever is stopped instead of freezing the audio.
//!
//! Every module is signed. CI signs it with a private key; plugins trust only the
//! matching public key, built into them. The feature server merely stores and
//! serves the signed bundle, so whoever controls the server still can't make
//! plugins run code that wasn't signed.
//!
//! # Module ABI 1
//!
//! The module exports `memory` and:
//!
//! | export | what it does |
//! |---|---|
//! | `fx_abi_version() -> i32` | 1 |
//! | `fx_init(sample_rate: f32, max_block: i32) -> i32` | allocate everything; 0 on success |
//! | `fx_buffer(channel: i32) -> i32` | address of channel 0 or 1's buffer, `max_block` f32s |
//! | `fx_set_param(id: i32, value: f32)` | 0 mix, 1 room, 2 damp, 3 width, all 0..1 |
//! | `fx_process(frames: i32)` | process both buffers in place |
//!
//! See `modules/reverb` for one.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use wasmi::{CompilationMode, Config, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc};

pub const ABI_VERSION: i32 = 1;
/// Number of parameters a module receives (mix, room, damp, width).
pub const PARAMS: usize = 4;
/// Largest module accepted, in bytes.
pub const MAX_WASM_BYTES: usize = 8 * 1024 * 1024;
/// Most linear memory a module may use.
pub const MAX_MEMORY_BYTES: usize = 64 * 1024 * 1024;
/// Fuel (roughly, WebAssembly instructions) a module may spend per frame of audio.
/// The reverb needs about 1,600; past this budget the call is stopped.
pub const FUEL_PER_FRAME: u64 = 20_000;
/// Fuel for `fx_init` and anything else not tied to a number of frames.
pub const FUEL_FIXED: u64 = 50_000_000;

const MAGIC: &[u8; 4] = b"FWM1";
const SIGNING_CONTEXT: &[u8] = b"farwire-module\0";

/// A signed module, as published and served.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleBundle {
    pub name: String,
    /// Increases with every release; plugins never go back to a lower one.
    pub version: u64,
    pub wasm: Vec<u8>,
    pub signature: [u8; 64],
}

fn signed_message(name: &str, version: u64, wasm: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(96 + name.len());
    m.extend_from_slice(SIGNING_CONTEXT);
    m.extend_from_slice(&(ABI_VERSION as u32).to_le_bytes());
    m.extend_from_slice(&version.to_le_bytes());
    m.extend_from_slice(&(name.len() as u32).to_le_bytes());
    m.extend_from_slice(name.as_bytes());
    m.extend_from_slice(blake3::hash(wasm).as_bytes());
    m
}

/// 32 bytes as 64 hex characters.
pub fn key_to_hex(key: &[u8; 32]) -> String {
    data_encoding::HEXLOWER.encode(key)
}

pub fn key_from_hex(text: &str) -> Result<[u8; 32], String> {
    let bytes = data_encoding::HEXLOWER_PERMISSIVE.decode(text.trim().as_bytes()).map_err(|_| "a key is 64 hex characters".to_string())?;
    bytes.try_into().map_err(|_| "a key is 64 hex characters (32 bytes)".to_string())
}

/// A new signing key pair: (secret, public).
pub fn generate_signing_key() -> ([u8; 32], [u8; 32]) {
    let key = SigningKey::generate(&mut rand::rngs::OsRng);
    (key.to_bytes(), key.verifying_key().to_bytes())
}

pub fn public_key_of(secret: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(secret).verifying_key().to_bytes()
}

impl ModuleBundle {
    /// Checks the module and signs it.
    pub fn sign(secret: &[u8; 32], name: &str, version: u64, wasm: Vec<u8>) -> Result<Self, String> {
        check_name(name)?;
        check_wasm(&wasm)?;
        let signature = SigningKey::from_bytes(secret).sign(&signed_message(name, version, &wasm)).to_bytes();
        Ok(Self { name: name.to_string(), version, wasm, signature })
    }

    /// Is this signed by `trusted` (a public key)?
    pub fn verify(&self, trusted: &[u8; 32]) -> Result<(), String> {
        let key = VerifyingKey::from_bytes(trusted).map_err(|_| "the trusted key is not a valid public key")?;
        key.verify(&signed_message(&self.name, self.version, &self.wasm), &Signature::from_bytes(&self.signature))
            .map_err(|_| "signature does not match the trusted key".to_string())
    }

    /// blake3 of the WebAssembly, hex.
    pub fn hash_hex(&self) -> String {
        blake3::hash(&self.wasm).to_hex().to_string()
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.wasm.len() + 96 + self.name.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&self.signature);
        out.extend_from_slice(&(self.name.len() as u16).to_le_bytes());
        out.extend_from_slice(self.name.as_bytes());
        out.extend_from_slice(&(self.wasm.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.wasm);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut r = bytes;
        let mut take = |n: usize| -> Result<&[u8], String> {
            if r.len() < n {
                return Err("module bundle is truncated".into());
            }
            let (a, b) = r.split_at(n);
            r = b;
            Ok(a)
        };
        if take(4)? != MAGIC {
            return Err("not a farwire module bundle".into());
        }
        let version = u64::from_le_bytes(take(8)?.try_into().unwrap());
        let signature: [u8; 64] = take(64)?.try_into().unwrap();
        let name_len = u16::from_le_bytes(take(2)?.try_into().unwrap()) as usize;
        let name = String::from_utf8(take(name_len)?.to_vec()).map_err(|_| "module name is not UTF-8")?;
        let wasm_len = u32::from_le_bytes(take(4)?.try_into().unwrap()) as usize;
        if wasm_len > MAX_WASM_BYTES {
            return Err(format!("module is {wasm_len} bytes; the limit is {MAX_WASM_BYTES}"));
        }
        let wasm = take(wasm_len)?.to_vec();
        if !r.is_empty() {
            return Err("module bundle has trailing bytes".into());
        }
        check_name(&name)?;
        Ok(Self { name, version, wasm, signature })
    }

    /// `name = ...`, `version = ...`, `hash = ...`, `size = ...` lines.
    pub fn info_text(&self) -> String {
        format!("name = {}\nversion = {}\nhash = {}\nsize = {}\n", self.name, self.version, self.hash_hex(), self.wasm.len())
    }
}

/// What `GET /module/info` says, without downloading the module.
#[derive(Clone, Debug, PartialEq)]
pub struct ModuleInfo {
    pub name: String,
    pub version: u64,
    pub hash: String,
    pub size: usize,
}

impl ModuleInfo {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut info = ModuleInfo { name: String::new(), version: 0, hash: String::new(), size: 0 };
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "name" => info.name = v.to_string(),
                "version" => info.version = v.parse().map_err(|_| format!("bad module version `{v}`"))?,
                "hash" => info.hash = v.to_string(),
                "size" => info.size = v.parse().map_err(|_| format!("bad module size `{v}`"))?,
                _ => {}
            }
        }
        if info.name.is_empty() {
            return Err("module info has no name".into());
        }
        Ok(info)
    }
}

fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("module name `{name}` must be 1-64 letters, digits, - or _"));
    }
    Ok(())
}

fn engine() -> Engine {
    let mut cfg = Config::default();
    cfg.consume_fuel(true);
    // Compile everything up front: lazy compilation would allocate on the audio
    // thread the first time a function runs there, and make fuel use uneven.
    cfg.compilation_mode(CompilationMode::Eager);
    Engine::new(&cfg)
}

/// Checks that `wasm` is a module this host can run: valid, importing nothing,
/// exporting the ABI. Does not run it.
pub fn check_wasm(wasm: &[u8]) -> Result<(), String> {
    if wasm.len() > MAX_WASM_BYTES {
        return Err(format!("module is {} bytes; the limit is {MAX_WASM_BYTES}", wasm.len()));
    }
    let module = Module::new(&engine(), wasm).map_err(|e| format!("not valid WebAssembly: {e}"))?;
    if let Some(import) = module.imports().next() {
        return Err(format!("module imports `{}::{}`; modules may import nothing", import.module(), import.name()));
    }
    let exports: Vec<&str> = module.exports().map(|e| e.name()).collect();
    for want in ["memory", "fx_abi_version", "fx_init", "fx_buffer", "fx_set_param", "fx_process"] {
        if !exports.contains(&want) {
            return Err(format!("module does not export `{want}`"));
        }
    }
    Ok(())
}

/// Why a module stopped on the audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleFault {
    /// It trapped, ran out of fuel (took too long), or misused its memory.
    Trapped,
    /// Its buffers no longer fit in its memory.
    BadBuffers,
}

/// A running module, ready for the audio thread.
///
/// `load` does everything that allocates (compiling, instantiating, `fx_init`, a
/// warm-up call), so call it off the audio thread. After that, `process` and
/// `set_params` don't allocate unless the module traps.
pub struct ModuleInstance {
    store: Store<StoreLimits>,
    memory: Memory,
    set_param: TypedFunc<(i32, f32), ()>,
    process: TypedFunc<i32, ()>,
    buffers: [usize; 2],
    max_block: usize,
    sent: [f32; PARAMS],
    pub name: String,
    pub version: u64,
}

fn trap(e: wasmi::Error) -> String {
    format!("module trapped: {e}")
}

impl std::fmt::Debug for ModuleInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ModuleInstance({} v{})", self.name, self.version)
    }
}

impl ModuleInstance {
    /// Instantiates a bundle whose signature was already checked.
    pub fn load(bundle: &ModuleBundle, sample_rate: u32, max_block: usize) -> Result<Self, String> {
        check_wasm(&bundle.wasm)?;
        let engine = engine();
        let module = Module::new(&engine, &bundle.wasm).map_err(|e| e.to_string())?;
        let limits = StoreLimitsBuilder::new().memory_size(MAX_MEMORY_BYTES).instances(1).memories(1).tables(1).build();
        let mut store = Store::new(&engine, limits);
        store.limiter(|l| l);
        store.set_fuel(FUEL_FIXED).map_err(|e| e.to_string())?;
        let inst = Linker::<StoreLimits>::new(&engine).instantiate_and_start(&mut store, &module).map_err(trap)?;
        let func = |name: &str| format!("export `{name}` has the wrong type");
        let abi = inst.get_typed_func::<(), i32>(&store, "fx_abi_version").map_err(|_| func("fx_abi_version"))?;
        let init = inst.get_typed_func::<(f32, i32), i32>(&store, "fx_init").map_err(|_| func("fx_init"))?;
        let buffer = inst.get_typed_func::<i32, i32>(&store, "fx_buffer").map_err(|_| func("fx_buffer"))?;
        let set_param = inst.get_typed_func::<(i32, f32), ()>(&store, "fx_set_param").map_err(|_| func("fx_set_param"))?;
        let process = inst.get_typed_func::<i32, ()>(&store, "fx_process").map_err(|_| func("fx_process"))?;
        let memory = inst.get_memory(&store, "memory").ok_or("module exports no memory")?;

        let got = abi.call(&mut store, ()).map_err(trap)?;
        if got != ABI_VERSION {
            return Err(format!("module speaks ABI {got}; this plugin speaks {ABI_VERSION}"));
        }
        let max_block = max_block.max(1);
        let code = init.call(&mut store, (sample_rate.max(1) as f32, max_block as i32)).map_err(trap)?;
        if code != 0 {
            return Err(format!("module's fx_init failed with {code}"));
        }
        let mut buffers = [0usize; 2];
        for (ch, b) in buffers.iter_mut().enumerate() {
            let addr = buffer.call(&mut store, ch as i32).map_err(trap)? as u32 as usize;
            if addr == 0 || addr % 4 != 0 || addr + 4 * max_block > memory.data(&store).len() {
                return Err(format!("module's buffer {ch} is not inside its memory"));
            }
            *b = addr;
        }
        let mut this = Self { store, memory, set_param, process, buffers, max_block, sent: [f32::NAN; PARAMS], name: bundle.name.clone(), version: bundle.version };
        // The interpreter sets up its stacks on the first calls; do that here, not on the audio thread.
        let (mut l, mut r) = (vec![0.0; max_block], vec![0.0; max_block]);
        this.set_params([0.3, 0.75, 0.5, 1.0]).map_err(|f| format!("module failed its first run: {f:?}"))?;
        this.process(&mut l, &mut r).map_err(|f| format!("module failed its first run: {f:?}"))?;
        this.sent = [f32::NAN; PARAMS];
        Ok(this)
    }

    /// Sends parameters that changed since last time.
    pub fn set_params(&mut self, params: [f32; PARAMS]) -> Result<(), ModuleFault> {
        for (id, (&want, sent)) in params.iter().zip(self.sent.iter_mut()).enumerate() {
            if want.to_bits() != sent.to_bits() {
                self.store.set_fuel(FUEL_FIXED.min(1_000_000)).map_err(|_| ModuleFault::Trapped)?;
                self.set_param.call(&mut self.store, (id as i32, want)).map_err(|_| ModuleFault::Trapped)?;
                *sent = want;
            }
        }
        Ok(())
    }

    /// Runs the module over `left` and `right` in place (equal lengths, at most `max_block`).
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<(), ModuleFault> {
        let n = left.len().min(right.len()).min(self.max_block);
        {
            let mem = self.memory.data_mut(&mut self.store);
            for (ch, src) in [&*left, &*right].into_iter().enumerate() {
                let at = self.buffers[ch];
                let dst = mem.get_mut(at..at + 4 * n).ok_or(ModuleFault::BadBuffers)?;
                for (d, s) in dst.chunks_exact_mut(4).zip(src) {
                    d.copy_from_slice(&s.to_le_bytes());
                }
            }
        }
        self.store.set_fuel(FUEL_PER_FRAME * n as u64 + 100_000).map_err(|_| ModuleFault::Trapped)?;
        self.process.call(&mut self.store, n as i32).map_err(|_| ModuleFault::Trapped)?;
        let mem = self.memory.data(&self.store);
        for (ch, dst) in [left, right].into_iter().enumerate() {
            let at = self.buffers[ch];
            let src = mem.get(at..at + 4 * n).ok_or(ModuleFault::BadBuffers)?;
            for (d, s) in dst.iter_mut().zip(src.chunks_exact(4)) {
                let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                *d = if v.is_finite() { v } else { 0.0 };
            }
        }
        Ok(())
    }
}
