//! Unix PTY launch, job control, and wait ownership.
//!
//! The PTY owner must keep SIGCHLD waitable and have sole responsibility for
//! reaping its child. Direct writes are nonblocking.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[cfg_attr(target_os = "linux", path = "process/linux.rs")]
#[cfg_attr(target_os = "macos", path = "process/macos.rs")]
mod platform;
#[path = "process/unix.rs"]
mod unix;

pub use unix::{PtyProcess, reap_orphan};

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid process input: {0}")]
    Invalid(&'static str),
    #[error("unsupported process operation: {0}")]
    Unsupported(&'static str),
    #[error("process identity is no longer current")]
    ProcessChanged,
    #[error("process identity counter overflow")]
    Overflow,
}

pub type Result<T> = std::result::Result<T, ProcessError>;

/// A directory pinned by its file descriptor for use in the child launch.
#[derive(Debug)]
pub struct VerifiedDirectory(File);

impl VerifiedDirectory {
    /// Open the final path component without following symlinks. Hosts that
    /// authorize a confined path walk should pass their already-verified file.
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        Self::from_file(file)
    }

    pub fn from_file(file: File) -> Result<Self> {
        if !file.metadata()?.is_dir() {
            return Err(ProcessError::Invalid(
                "working directory descriptor is not a directory",
            ));
        }
        Ok(Self(unix::above_stdio(file)?))
    }
}

/// Host-defined isolation to apply in the final child before exec.
pub struct PreExecHook(Box<dyn Fn() -> io::Result<()> + Send + Sync>);

impl PreExecHook {
    /// # Safety
    ///
    /// The function must be async-signal-safe after a fork, including all error
    /// paths. It runs after changing into the verified working directory,
    /// creating the session, binding the terminal, and setting CLOEXEC on
    /// inherited descriptors. It must preserve those invariants.
    pub unsafe fn new(apply: impl Fn() -> io::Result<()> + Send + Sync + 'static) -> Self {
        Self(Box::new(apply))
    }

    fn apply(&self) -> io::Result<()> {
        (self.0)()
    }
}
