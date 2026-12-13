//! The signing key that makes your takes and effects attributable to you.
//! One per user account, stored next to other app settings, shared by every
//! farwire instance on the machine.

use farwire::crdt::Identity;
use std::path::PathBuf;

pub fn key_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("farwire").join("identity.key"))
}

/// Loads the stored identity, creating and saving one the first time.
/// If the key cannot be stored, the identity lasts only for this session.
pub fn load_or_create() -> Identity {
    let Some(path) = key_path() else { return Identity::generate() };
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(secret) = <[u8; 32]>::try_from(bytes.as_slice()) {
            return Identity::from_secret(&secret);
        }
    }
    let id = Identity::generate();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::write(&path, id.secret()).is_ok() {
        restrict(&path);
    }
    id
}

#[cfg(unix)]
fn restrict(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict(_path: &std::path::Path) {}
