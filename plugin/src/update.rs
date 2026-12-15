//! The plugin's version, and updating it to the newest release.
//!
//! CI builds every push to `main` as version `<major>.<minor>.<build>` (it sets
//! `FARWIRE_VERSION`) and publishes it as a GitHub release with a `latest.txt` (see
//! `farwire::update`). The plugin window shows this build's version, checks
//! `latest.txt` when it opens and every few hours, and offers a newer release. Updating
//! downloads this platform's zip, checks its SHA-256, and puts the new `farwire.vst3`
//! and `farwire.clap` where this copy was loaded from. The DAW keeps running the copy it
//! loaded; the new one runs the next time the DAW loads farwire. Files that were in use
//! are moved aside (`….old-farwire-<time>`) rather than overwritten, and cleared the
//! next time farwire starts. If the plug-in folder needs administrator rights (Program
//! Files on Windows), Windows asks for them once.
//!
//! `FARWIRE_UPDATE_URL` (at build time, or in the DAW's environment) points at another
//! `latest.txt`; set empty, there are no update checks.

use farwire::update::{fetch_release, is_newer, Release};
use parking_lot::Mutex;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// This build's version: `0.1.57` from CI, `0.1.1-dev` from a local build.
pub const VERSION: &str = match option_env!("FARWIRE_VERSION") {
    Some(v) => v,
    None => concat!(env!("CARGO_PKG_VERSION"), "-dev"),
};

/// Which zip in a release is this platform's.
pub const PLATFORM: &str = if cfg!(windows) {
    "windows-x86_64"
} else if cfg!(target_os = "macos") {
    "macos-universal"
} else {
    "linux-x86_64"
};

/// Where releases are announced, unless `FARWIRE_UPDATE_URL` says otherwise.
pub const BUILT_IN_UPDATE_URL: &str = match option_env!("FARWIRE_UPDATE_URL") {
    Some(u) => u,
    None => "https://github.com/mike-boodoo/farwire-windows/releases/latest/download/latest.txt",
};

/// How often a running plugin looks for a new release.
const EVERY: Duration = Duration::from_secs(6 * 3600);

/// The `latest.txt` to check; `None` turns checks off.
pub fn update_url() -> Option<String> {
    let url = std::env::var("FARWIRE_UPDATE_URL").unwrap_or_else(|_| BUILT_IN_UPDATE_URL.to_string());
    let url = url.trim().to_string();
    (!url.is_empty()).then_some(url)
}

/// The page people can download a release from by hand.
pub fn releases_page() -> Option<String> {
    let url = update_url()?;
    Some(url.strip_suffix("/download/latest.txt").map(str::to_string).unwrap_or(url))
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// No check yet (or checks are off).
    Unknown,
    Checking,
    /// This is the newest release (or newer: a dev build).
    UpToDate { latest: String },
    Available(Release),
    Installing(Release),
    /// Installed; the DAW runs it the next time it loads farwire.
    Installed { version: String },
    Failed { why: String, release: Option<Release> },
}

static STATE: Mutex<State> = Mutex::new(State::Unknown);
static CHECK_NOW: AtomicBool = AtomicBool::new(false);

pub fn state() -> State {
    STATE.lock().clone()
}

/// Starts the background checks, once per process (every instance shares them).
pub fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new().name("farwire-update".into()).spawn(|| {
            if let Ok(targets) = installed_bundles() {
                clean_old(&targets);
            }
            loop {
                if let Some(url) = update_url() {
                    check(&url);
                }
                let next = Instant::now() + EVERY;
                while Instant::now() < next && !CHECK_NOW.swap(false, Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        });
    });
}

/// Looks again now (the window's "Check again").
pub fn check_now() {
    CHECK_NOW.store(true, Ordering::Relaxed);
}

/// Checks `url` and records what it says, unless an update is in progress or done.
pub fn check(url: &str) {
    {
        let mut s = STATE.lock();
        if matches!(*s, State::Installing(_) | State::Installed { .. }) {
            return;
        }
        *s = State::Checking;
    }
    let next = match fetch_release(url, Duration::from_secs(20)) {
        Ok(r) if is_newer(&r.version, VERSION) && r.asset(PLATFORM).is_some() => State::Available(r),
        Ok(r) => State::UpToDate { latest: r.version },
        Err(why) => State::Failed { why: format!("couldn't check for updates: {why}"), release: None },
    };
    let mut s = STATE.lock();
    if matches!(*s, State::Checking) {
        *s = next;
    }
}

/// Installs the release on offer, in the background.
pub fn install() {
    let release = {
        let mut s = STATE.lock();
        let r = match &*s {
            State::Available(r) | State::Failed { release: Some(r), .. } => r.clone(),
            _ => return,
        };
        *s = State::Installing(r.clone());
        r
    };
    let _ = std::thread::Builder::new().name("farwire-install".into()).spawn(move || {
        let done = installed_bundles().and_then(|targets| install_release(&release, &targets));
        *STATE.lock() = match done {
            Ok(_) => State::Installed { version: release.version.clone() },
            Err(why) => State::Failed { why, release: Some(release) },
        };
    });
}

/// Downloads `release` for this platform and puts it in place of `targets`.
pub fn install_release(release: &Release, targets: &[PathBuf]) -> Result<(), String> {
    let asset = release.asset(PLATFORM).ok_or_else(|| format!("release {} has no build for {PLATFORM}", release.version))?;
    let zip = farwire::update::download(asset, Duration::from_secs(60))?;
    let dir = std::env::temp_dir().join(format!("farwire-update-{}-{}", release.version, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    extract(&zip, &dir)?;
    let done = install_into(&dir, targets);
    let _ = std::fs::remove_dir_all(&dir);
    done
}

/// Unpacks a zip into `dir`.
pub fn extract(zip: &[u8], dir: &Path) -> Result<(), String> {
    let mut archive = zip::ZipArchive::new(io::Cursor::new(zip)).map_err(|e| format!("the download isn't a zip: {e}"))?;
    std::fs::create_dir_all(dir).map_err(|e| format!("can't write {}: {e}", dir.display()))?;
    archive.extract(dir).map_err(|e| format!("can't unpack the download: {e}"))
}

// ---------------------------------------------------------------- where farwire is

/// The file this code was loaded from: the plug-in's binary inside its bundle.
#[cfg(windows)]
pub fn own_module() -> Option<PathBuf> {
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
        fn GetModuleFileNameW(module: *mut c_void, buf: *mut u16, size: u32) -> u32;
    }
    const FROM_ADDRESS: u32 = 0x4;
    const UNCHANGED_REFCOUNT: u32 = 0x2;
    let mut module = std::ptr::null_mut();
    // SAFETY: with FROM_ADDRESS, `name` is any address inside the module: this function's.
    let ok = unsafe { GetModuleHandleExW(FROM_ADDRESS | UNCHANGED_REFCOUNT, own_module as *const () as *const u16, &mut module) };
    if ok == 0 {
        return None;
    }
    let mut buf = vec![0u16; 32_768];
    // SAFETY: `buf` holds `buf.len()` u16s; the call writes at most that many.
    let n = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(OsString::from_wide(&buf[..n])))
}

/// The file this code was loaded from: the plug-in's binary inside its bundle.
#[cfg(unix)]
pub fn own_module() -> Option<PathBuf> {
    use std::ffi::{c_char, c_int, c_void, CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    #[repr(C)]
    struct DlInfo {
        fname: *const c_char,
        fbase: *mut c_void,
        sname: *const c_char,
        saddr: *mut c_void,
    }
    extern "C" {
        fn dladdr(addr: *const c_void, info: *mut DlInfo) -> c_int;
    }
    let mut info = DlInfo { fname: std::ptr::null(), fbase: std::ptr::null_mut(), sname: std::ptr::null(), saddr: std::ptr::null_mut() };
    // SAFETY: dladdr fills `info` for an address inside a loaded object: this function's.
    if unsafe { dladdr(own_module as *const c_void, &mut info) } == 0 || info.fname.is_null() {
        return None;
    }
    // SAFETY: dladdr gives a NUL-terminated path that lives as long as the object.
    let path = PathBuf::from(OsStr::from_bytes(unsafe { CStr::from_ptr(info.fname) }.to_bytes()));
    Some(std::fs::canonicalize(&path).unwrap_or(path))
}

fn is_bundle(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("vst3") || e.eq_ignore_ascii_case("clap"))
}

/// The installed plug-in a binary belongs to: the outermost `….vst3` or `….clap` around
/// it (on Windows the binary inside `farwire.vst3` is itself called `farwire.vst3`).
pub fn bundle_root(module: &Path) -> Option<PathBuf> {
    module.ancestors().filter(|p| is_bundle(p)).last().map(Path::to_path_buf)
}

/// The same plug-in in the other format, where installers put it: `…/VST3/farwire.vst3`
/// goes with `…/CLAP/farwire.clap` (`~/.vst3` with `~/.clap` on Linux).
pub fn other_format(bundle: &Path) -> Option<PathBuf> {
    let folder = bundle.parent()?;
    let name = folder.file_name()?.to_str()?;
    let other_folder = match name.to_ascii_lowercase().as_str() {
        "vst3" | ".vst3" => name.replace("VST3", "CLAP").replace("vst3", "clap"),
        "clap" | ".clap" => name.replace("CLAP", "VST3").replace("clap", "vst3"),
        _ => return None,
    };
    let ext = if bundle.extension()?.eq_ignore_ascii_case("vst3") { "clap" } else { "vst3" };
    Some(folder.parent()?.join(other_folder).join(bundle.with_extension(ext).file_name()?))
}

/// The installed copies of farwire to update: the one running, and the other format
/// next to it if it's there.
pub fn installed_bundles() -> Result<Vec<PathBuf>, String> {
    let module = own_module().ok_or("can't tell where farwire was loaded from")?;
    let root = bundle_root(&module).ok_or_else(|| format!("{} isn't an installed plug-in, so there's nothing to update", module.display()))?;
    let mut out = vec![root.clone()];
    out.extend(other_format(&root).filter(|p| p.exists()));
    Ok(out)
}

// ---------------------------------------------------------------- replacing files

fn stamp() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

const OLD: &str = ".old-farwire-";

fn aside(dst: &Path, stamp: u64) -> PathBuf {
    let mut name = dst.file_name().unwrap_or_default().to_os_string();
    name.push(format!("{OLD}{stamp}"));
    dst.with_file_name(name)
}

/// Every file under `src` (or `src` itself), with where it goes under `dst`.
fn plan(src: &Path, dst: &Path, out: &mut Vec<(PathBuf, PathBuf)>) -> io::Result<()> {
    if src.is_dir() {
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            plan(&entry.path(), &dst.join(entry.file_name()), out)?;
        }
    } else {
        out.push((src.to_path_buf(), dst.to_path_buf()));
    }
    Ok(())
}

/// Copies each file over its destination, moving the old one aside first (a binary the
/// DAW has loaded can be renamed, but not overwritten, on Windows). On a failure, puts
/// everything back as it was.
fn apply(pairs: &[(PathBuf, PathBuf)], stamp: u64) -> io::Result<()> {
    let mut done: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    let result = (|| {
        for (src, dst) in pairs {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let old = if dst.exists() {
                let old = aside(dst, stamp);
                std::fs::rename(dst, &old)?;
                Some(old)
            } else {
                None
            };
            done.push((dst.clone(), old));
            std::fs::copy(src, dst)?;
        }
        Ok(())
    })();
    if result.is_err() {
        for (dst, old) in done.into_iter().rev() {
            let _ = std::fs::remove_file(&dst);
            if let Some(old) = old {
                let _ = std::fs::rename(&old, &dst);
            }
        }
    }
    result
}

/// Puts the bundles unpacked in `unpacked` in place of `targets` (each matched by name:
/// `farwire.vst3`, `farwire.clap`).
pub fn install_into(unpacked: &Path, targets: &[PathBuf]) -> Result<(), String> {
    if targets.is_empty() {
        return Err("no installed copy of farwire to update".into());
    }
    let mut pairs = Vec::new();
    for target in targets {
        let name = target.file_name().ok_or("bad plug-in path")?;
        let src = unpacked.join(name);
        if !src.exists() {
            return Err(format!("the release has no {}", name.to_string_lossy()));
        }
        plan(&src, target, &mut pairs).map_err(|e| format!("can't read the release: {e}"))?;
    }
    let stamp = stamp();
    match apply(&pairs, stamp) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => apply_as_admin(&pairs, stamp, &e),
        Err(e) => Err(format!("couldn't replace farwire: {e}")),
    }
}

#[cfg(windows)]
fn apply_as_admin(pairs: &[(PathBuf, PathBuf)], stamp: u64, _first: &io::Error) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "''"));
    let mut script = String::from("$ErrorActionPreference = 'Stop'\n$pairs = @(\n");
    for (src, dst) in pairs {
        script.push_str(&format!("  ,@({}, {})\n", q(src), q(dst)));
    }
    script.push_str(&format!(
        ")\nforeach ($p in $pairs) {{\n  $s = $p[0]; $d = $p[1]\n  New-Item -ItemType Directory -Force -Path (Split-Path -LiteralPath $d) | Out-Null\n  if (Test-Path -LiteralPath $d) {{ Move-Item -Force -LiteralPath $d -Destination ($d + '{OLD}{stamp}') }}\n  Copy-Item -Force -LiteralPath $s -Destination $d\n}}\n"
    ));
    let file = std::env::temp_dir().join(format!("farwire-update-{stamp}.ps1"));
    std::fs::write(&file, script).map_err(|e| format!("can't write {}: {e}", file.display()))?;
    // Runs the script elevated: Windows asks once.
    let outer = format!(
        "$p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File','\"{}\"'); exit $p.ExitCode",
        file.display().to_string().replace('\'', "''")
    );
    let encoded: Vec<u8> = outer.encode_utf16().flat_map(u16::to_le_bytes).collect();
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &data_encoding::BASE64.encode(&encoded)])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = std::fs::remove_file(&file);
    let all_there = pairs.iter().all(|(s, d)| std::fs::metadata(s).ok().map(|m| m.len()) == std::fs::metadata(d).ok().map(|m| m.len()));
    match status {
        Ok(s) if s.success() && all_there => Ok(()),
        _ => Err("updating farwire's folder needs administrator permission, which wasn't given".into()),
    }
}

#[cfg(not(windows))]
fn apply_as_admin(pairs: &[(PathBuf, PathBuf)], _stamp: u64, first: &io::Error) -> Result<(), String> {
    let folder = pairs.first().and_then(|(_, d)| d.parent()).map(|p| p.display().to_string()).unwrap_or_default();
    Err(format!("no permission to write {folder} ({first}); install the new version from its zip"))
}

/// Deletes what earlier updates moved aside, where it's no longer in use.
pub fn clean_old(targets: &[PathBuf]) {
    fn walk(p: &Path) {
        let Ok(entries) = std::fs::read_dir(p) else { return };
        for e in entries.flatten() {
            let path = e.path();
            if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.contains(OLD)) {
                let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
            } else if path.is_dir() {
                walk(&path);
            }
        }
    }
    for t in targets {
        walk(t);
        if let Some(parent) = t.parent() {
            // A single-file plug-in (farwire.clap on Windows and Linux) is moved aside next to itself.
            if let Ok(entries) = std::fs::read_dir(parent) {
                let prefix = format!("{}{OLD}", t.file_name().unwrap_or_default().to_string_lossy());
                for e in entries.flatten() {
                    if e.file_name().to_string_lossy().starts_with(&prefix) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_bundle_around_the_binary() {
        let win = Path::new("/c/Common Files/VST3/farwire.vst3/Contents/x86_64-win/farwire.vst3");
        assert_eq!(bundle_root(win).unwrap(), Path::new("/c/Common Files/VST3/farwire.vst3"));
        let mac = Path::new("/Users/a/Library/Audio/Plug-Ins/CLAP/farwire.clap/Contents/MacOS/farwire");
        assert_eq!(bundle_root(mac).unwrap(), Path::new("/Users/a/Library/Audio/Plug-Ins/CLAP/farwire.clap"));
        assert_eq!(bundle_root(Path::new("/x/CLAP/farwire.clap")).unwrap(), Path::new("/x/CLAP/farwire.clap"));
        assert!(bundle_root(Path::new("/home/a/target/release/deps/farwire_plugin-123")).is_none());

        assert_eq!(other_format(Path::new("/c/Common Files/VST3/farwire.vst3")).unwrap(), Path::new("/c/Common Files/CLAP/farwire.clap"));
        assert_eq!(other_format(Path::new("/home/a/.clap/farwire.clap")).unwrap(), Path::new("/home/a/.vst3/farwire.vst3"));
        assert!(other_format(Path::new("/somewhere/farwire.vst3")).is_none());
    }

    #[test]
    fn knows_where_it_was_loaded_from() {
        let me = own_module().expect("own module");
        assert!(me.exists(), "{}", me.display());
    }

    #[test]
    fn this_build_has_a_version() {
        // A release from CI, or a local build that says it's one.
        assert!(farwire::update::parse_version(VERSION).is_some() || VERSION == concat!(env!("CARGO_PKG_VERSION"), "-dev"), "{VERSION}");
    }
}
