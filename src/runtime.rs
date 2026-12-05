//! Where servers and clients meet: `$XDG_RUNTIME_DIR/feet/`, which only the user may enter. Each running session
//! has a socket there and a lock file that its server holds and that names the server's process.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::pty;

/// The longest path a Unix socket can have.
const MAX_SOCKET_PATH: usize = 107;

fn refuse(text: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, text)
}

/// The directory, made if need be. It is refused when it is not a real directory of this user.
pub fn dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute());
    let base = base.ok_or_else(|| {
        let text = "XDG_RUNTIME_DIR is not set to a directory, so there is nowhere safe for the socket";
        io::Error::new(io::ErrorKind::NotFound, text)
    })?;
    let dir = base.join("feet");
    match DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let info = fs::symlink_metadata(&dir)?;
    if !info.is_dir() || info.uid() != pty::uid() {
        return Err(refuse(format!("{} is not a directory of yours; not used", dir.display())));
    }
    if info.mode() & 0o777 != 0o700 {
        fs::set_permissions(&dir, Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// The socket of a session, whose name must be a valid one.
pub fn socket_path(dir: &Path, name: &str) -> io::Result<PathBuf> {
    let path = dir.join(format!("{name}.sock"));
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        let text = format!("{} is too long for a socket; use a shorter session name", path.display());
        return Err(io::Error::new(io::ErrorKind::InvalidInput, text));
    }
    Ok(path)
}

fn open_lock(dir: &Path, name: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false).mode(0o600);
    options.open(dir.join(format!("{name}.lock")))
}

/// Takes the lock of a session for its server, or `None` when a server has it. The lock lasts as long as the
/// file is open.
pub fn lock(dir: &Path, name: &str) -> io::Result<Option<File>> {
    let mut file = open_lock(dir, name)?;
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(e)) => return Err(e),
        Ok(()) => {}
    }
    file.set_len(0)?;
    writeln!(file, "{}", std::process::id())?;
    Ok(Some(file))
}

fn window_lock_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.window"))
}

/// Takes the lock that says a window shows a session, or `None` when one does.
pub fn window_lock(dir: &Path, name: &str) -> io::Result<Option<File>> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false).mode(0o600);
    let file = options.open(window_lock_path(dir, name))?;
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
        Ok(()) => Ok(Some(file)),
    }
}

/// The window lock of `name` when standard input is it: a window that starts itself again hands it over that way,
/// so that the session stays taken in between.
pub fn handed_window_lock(dir: &Path, name: &str) -> Option<File> {
    let input = File::from(io::stdin().as_fd().try_clone_to_owned().ok()?);
    let (here, there) = (input.metadata().ok()?, fs::metadata(window_lock_path(dir, name)).ok()?);
    // Locking what is locked through this very open file succeeds; through any other it does not.
    let same = (here.dev(), here.ino()) == (there.dev(), there.ino());
    (same && input.try_lock().is_ok()).then_some(input)
}

/// The process of the server that holds the lock, if one does.
pub fn server(dir: &Path, name: &str) -> io::Result<Option<u32>> {
    let mut file = open_lock(dir, name)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
        Err(TryLockError::WouldBlock) => {
            let mut text = String::new();
            (&mut file).take(20).read_to_string(&mut text)?;
            Ok(Some(text.trim().parse().unwrap_or(0)))
        }
    }
}

/// Waits until no server holds the lock of a session.
pub fn wait_until_gone(dir: &Path, name: &str, limit: Duration) -> io::Result<()> {
    let end = Instant::now() + limit;
    while let Some(pid) = server(dir, name)? {
        if Instant::now() >= end {
            let text = format!("the server of session {name:?} (process {pid}) did not end");
            return Err(io::Error::new(io::ErrorKind::TimedOut, text));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Connects to the server of a session. `None` when none listens. A server of another user is refused.
pub fn connect(dir: &Path, name: &str) -> io::Result<Option<UnixStream>> {
    let stream = match UnixStream::connect(socket_path(dir, name)?) {
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            return Ok(None)
        }
        stream => stream?,
    };
    let owner = pty::peer_uid(&stream)?;
    if owner != pty::uid() {
        return Err(refuse(format!("the socket of session {name:?} belongs to user {owner}; not used")));
    }
    Ok(Some(stream))
}
