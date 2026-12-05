use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::Stdio;

use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub(super) type Lock = File;

pub(super) fn launch(
    executable: &Path,
    arguments: Vec<OsString>,
) -> io::Result<(Child, ChildStdin, ChildStdout)> {
    let mut child = Command::new(executable)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let input = child.stdin.take().expect("holder bootstrap input is piped");
    let output = child
        .stdout
        .take()
        .expect("holder bootstrap output is piped");
    Ok((child, input, output))
}

pub(super) fn release_child(mut child: Child) {
    // Reap a drained holder even if this engine remains alive for another generation.
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
}

pub(super) fn clear_drain(directory: &Path) -> io::Result<()> {
    fs::remove_file(directory.join("draining"))?;
    File::open(directory)?.sync_all()
}

pub(super) fn acquire_lock(directory: &Path) -> io::Result<File> {
    let mut dir = fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    match dir.create(directory) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(directory)?;
    // SAFETY: geteuid has no memory or process-state preconditions.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "holder launch directory is not private to the current UID",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(directory.join("takeover.lock"))?;
    loop {
        // SAFETY: the File reserves this live FD for the duration of flock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(super) fn write_generation(directory: &Path, name: &str, generation: u64) -> io::Result<()> {
    let temp = directory.join(format!(".{name}.new"));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temp)?;
    writeln!(file, "{generation}")?;
    file.sync_all()?;
    fs::rename(temp, directory.join(name))?;
    File::open(directory)?.sync_all()
}
