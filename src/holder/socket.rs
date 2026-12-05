use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::time;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

pub(crate) type ClientStream = UnixStream;
pub(super) type ServerStream = UnixStream;

pub(crate) async fn connect_socket(path: &Path) -> io::Result<ClientStream> {
    UnixStream::connect(path).await
}

pub(super) struct Listener(UnixListener);

impl Listener {
    pub(super) async fn accept(&mut self) -> io::Result<ServerStream> {
        self.0.accept().await.map(|(stream, _)| stream)
    }
}

pub(super) struct SocketGuard {
    path: PathBuf,
    metadata: Metadata,
    _lock: File,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = remove_matching_socket(&self.path, &self.metadata);
    }
}

pub(super) async fn bind_socket(path: PathBuf) -> io::Result<(Listener, SocketGuard)> {
    let in_use = || io::Error::new(io::ErrorKind::AddrInUse, "holder socket is already in use");
    let lock = try_socket_lock(&path)?.ok_or_else(in_use)?;
    if !remove_dead_socket(&path).await? {
        return Err(in_use());
    }
    let listener = UnixListener::bind(&path)?;
    let guard = SocketGuard {
        metadata: fs::symlink_metadata(&path)?,
        path,
        _lock: lock,
    };
    fs::set_permissions(&guard.path, Permissions::from_mode(0o600))?;
    Ok((Listener(listener), guard))
}

/// Only removes a socket after locking its inode namespace and proving that it is dead.
/// False means another process owns the lock or a connection could be established.
pub(crate) async fn clean_stale_socket(path: &Path) -> io::Result<bool> {
    match try_socket_lock(path) {
        Ok(Some(_lock)) => remove_dead_socket(path).await,
        Ok(None) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn try_socket_lock(path: &Path) -> io::Result<Option<File>> {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    // The lock file is never unlinked. All holders and probes contend on the same inode.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(lock_path)?;
    let metadata = lock.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != effective_uid()
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "holder socket lock must be a private file",
        ));
    }
    loop {
        // SAFETY: lock owns the fd for the entire operation and retains it on success.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(lock));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}

async fn remove_dead_socket(path: &Path) -> io::Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_socket() || metadata.uid() != effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "expected a holder-owned socket at the holder path",
        ));
    }
    match time::timeout(PROBE_TIMEOUT, UnixStream::connect(path)).await {
        Ok(Ok(_)) | Err(_) => Ok(false),
        Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
            remove_matching_socket(path, &metadata)
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            remove_matching_socket(path, &metadata)
        }
        Ok(Err(error)) => Err(error),
    }
}

fn remove_matching_socket(path: &Path, original: &Metadata) -> io::Result<bool> {
    let current = match fs::symlink_metadata(path) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    if !current.file_type().is_socket()
        || current.dev() != original.dev()
        || current.ino() != original.ino()
        || current.uid() != original.uid()
    {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid takes no arguments and has no side effects.
    unsafe { libc::geteuid() }
}
