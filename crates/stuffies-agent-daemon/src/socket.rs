//! unix socket binding, permissions and liveness.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// creates the runtime directory at mode 0700.
pub fn prepare_runtime_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// binds the daemon socket at mode 0600.
///
/// a socket left behind by a dead daemon is replaced; a socket held by a live one is not.
pub fn bind(path: &Path) -> io::Result<tokio::net::UnixListener> {
    // the socket's own directory is secured even when the managed config points it elsewhere.
    if let Some(parent) = path.parent() {
        prepare_runtime_dir(parent)?;
    }
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("another daemon is listening on {}", path.display()),
            ));
        }
        std::fs::remove_file(path)?;
    }

    let listener = std::os::unix::net::UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(listener)
}
