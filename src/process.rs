//! PTY launch, process containment, and wait ownership.
//!
//! On Unix the PTY owner keeps SIGCHLD waitable and reaps its child. On Windows
//! it owns a ConPTY and a kernel Job for the child's lifetime.

#[cfg(unix)]
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::path::Path;

#[cfg(unix)]
#[cfg_attr(target_os = "linux", path = "process/linux.rs")]
#[cfg_attr(target_os = "macos", path = "process/macos.rs")]
mod platform;
#[cfg(unix)]
#[path = "process/unix.rs"]
mod unix;
#[cfg(windows)]
#[path = "process/windows.rs"]
mod windows;

#[cfg(unix)]
pub use unix::{PtyProcess, reap_orphan};
#[cfg(windows)]
pub(crate) use windows::{AttributeList, command_line};
#[cfg(windows)]
pub use windows::{PtyProcess, reap_orphan};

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
#[cfg(unix)]
#[derive(Debug)]
pub struct VerifiedDirectory(File);

#[cfg(unix)]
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
#[cfg(unix)]
pub struct PreExecHook(Box<dyn Fn() -> io::Result<()> + Send + Sync>);

#[cfg(unix)]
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
