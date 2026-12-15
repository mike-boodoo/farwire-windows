//! Updating farwire from a release: a local server stands in for GitHub (redirects
//! included), and the "installed" plug-ins live in a temporary folder.

use farwire_plugin::update::{self, State, PLATFORM, VERSION};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    let mut z = zip::ZipWriter::new(&mut out);
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in files {
        z.start_file(*name, opts).unwrap();
        z.write_all(data).unwrap();
    }
    z.finish().unwrap();
    out.into_inner()
}

/// Serves `latest.txt` behind a redirect, as GitHub's `releases/latest/download/…` does,
/// and the zip behind another. Returns the `latest.txt` address.
fn serve(manifest: impl Fn(&str) -> String + Send + Sync + 'static, zip: Vec<u8>) -> String {
    let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    let b = base.clone();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            let redirect = |to: String| tiny_http::Response::empty(302).with_header(tiny_http::Header::from_bytes("Location", to).unwrap());
            let _ = match req.url() {
                "/releases/latest/download/latest.txt" => req.respond(redirect(format!("{b}/download/v999999.0.0/latest.txt"))),
                "/download/v999999.0.0/latest.txt" => req.respond(tiny_http::Response::from_string(manifest(&b))),
                // A relative redirect, then the file.
                "/download/v999999.0.0/farwire.zip" => req.respond(redirect("/objects/farwire.zip".into())),
                "/objects/farwire.zip" => req.respond(tiny_http::Response::from_data(zip.clone())),
                _ => req.respond(tiny_http::Response::empty(404)),
            };
        }
    });
    format!("{base}/releases/latest/download/latest.txt")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("farwire-update-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, data: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[test]
fn a_release_replaces_both_installed_formats() {
    let zip = zip_of(&[
        ("farwire.vst3/Contents/x86_64-win/farwire.vst3", b"new vst3"),
        ("farwire.vst3/Contents/Resources/moduleinfo.json", b"{}"),
        ("farwire.clap", b"new clap"),
        ("INSTALL.md", b"how to install"),
    ]);
    let sha = farwire::update::sha256_hex(&zip);
    let url = serve(move |base| format!("version 999999.0.0\nnotes Faster joins\n{PLATFORM} {sha} {base}/download/v999999.0.0/farwire.zip\n"), zip);

    // What's out, and what the window says about it.
    let release = farwire::update::fetch_release(&url, std::time::Duration::from_secs(10)).unwrap();
    assert_eq!(release.version, "999999.0.0");
    assert_eq!(release.notes, "Faster joins");
    update::check(&url);
    match update::state() {
        State::Available(r) => assert!(farwire::update::parse_version(VERSION).is_some(), "only a release is offered updates ({r:?})"),
        State::UpToDate { latest } => {
            assert!(farwire::update::parse_version(VERSION).is_none(), "a release build should be offered 999999.0.0");
            assert_eq!(latest, "999999.0.0");
        }
        other => panic!("unexpected {other:?}"),
    }

    // Installed copies, one in each format's folder, the binary in use.
    let root = scratch("ok");
    let vst3 = root.join("VST3").join("farwire.vst3");
    let clap = root.join("CLAP").join("farwire.clap");
    let binary = vst3.join("Contents/x86_64-win/farwire.vst3");
    write(&binary, "old vst3");
    write(&vst3.join("Contents/Resources/notes.txt"), "mine");
    write(&clap, "old clap");
    assert_eq!(update::other_format(&vst3).unwrap(), clap);

    update::install_release(&release, &[vst3.clone(), clap.clone()]).unwrap();
    assert_eq!(read(&binary), "new vst3");
    assert_eq!(read(&vst3.join("Contents/Resources/moduleinfo.json")), "{}");
    assert_eq!(read(&clap), "new clap");
    assert_eq!(read(&vst3.join("Contents/Resources/notes.txt")), "mine", "files the release doesn't have are left alone");
    assert!(!root.join("VST3/INSTALL.md").exists(), "only the plug-ins are installed");
    // The old binaries were moved aside, not overwritten (Windows can't overwrite one in use)…
    let aside = names_in(binary.parent().unwrap());
    assert_eq!(aside.len(), 2, "{aside:?}");
    assert!(aside.iter().any(|n| n.starts_with("farwire.vst3.old-farwire-")));
    assert!(names_in(&root.join("CLAP")).iter().any(|n| n.starts_with("farwire.clap.old-farwire-")));
    // …and are cleared the next time farwire starts.
    update::clean_old(&[vst3.clone(), clap.clone()]);
    assert_eq!(names_in(binary.parent().unwrap()), vec!["farwire.vst3"]);
    assert_eq!(names_in(&root.join("CLAP")), vec!["farwire.clap"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_download_that_doesnt_match_its_checksum_changes_nothing() {
    let zip = zip_of(&[("farwire.clap", b"tampered")]);
    let wrong = "0".repeat(64);
    let url = serve(move |base| format!("version 999999.0.0\n{PLATFORM} {wrong} {base}/download/v999999.0.0/farwire.zip\n"), zip);
    let release = farwire::update::fetch_release(&url, std::time::Duration::from_secs(10)).unwrap();
    let root = scratch("bad");
    let clap = root.join("CLAP").join("farwire.clap");
    write(&clap, "old clap");
    let err = update::install_release(&release, &[clap.clone()]).unwrap_err();
    assert!(err.contains("checksum"), "{err}");
    assert_eq!(read(&clap), "old clap");
    assert_eq!(names_in(&root.join("CLAP")), vec!["farwire.clap"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_release_without_this_format_changes_nothing() {
    let unpacked = scratch("unpacked");
    write(&unpacked.join("farwire.clap"), "new clap");
    let root = scratch("missing");
    let vst3 = root.join("VST3").join("farwire.vst3");
    let clap = root.join("CLAP").join("farwire.clap");
    write(&vst3.join("Contents/x86_64-win/farwire.vst3"), "old vst3");
    write(&clap, "old clap");
    let err = update::install_into(&unpacked, &[clap.clone(), vst3.clone()]).unwrap_err();
    assert!(err.contains("farwire.vst3"), "{err}");
    assert_eq!(read(&clap), "old clap", "nothing is replaced unless everything can be");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&unpacked);
}
