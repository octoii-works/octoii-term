use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::holder::{self, SpawnPty};
use crate::process::{self, PtyProcess};
#[cfg(unix)]
use crate::{BOOTSTRAP_ACK, HolderAuthToken};
use crate::{TermError, TermSpawnSpec};

#[cfg(windows)]
#[path = "holder_main/windows.rs"]
mod windows;

pub(crate) const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(60);

pub struct HolderLaunchConfig {
    socket: PathBuf,
    holder_gen: u64,
    idle_grace: Duration,
    spawn: Arc<SpawnPty>,
}

impl HolderLaunchConfig {
    pub fn new(socket: PathBuf, holder_gen: u64) -> Self {
        Self {
            socket,
            holder_gen,
            idle_grace: DEFAULT_IDLE_GRACE,
            spawn: Arc::new(PtyProcess::spawn),
        }
    }

    /// Parses a dedicated holder entry point's arguments after its name.
    pub fn from_args(args: impl IntoIterator<Item = OsString>) -> Result<Self, TermError> {
        let usage = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: holder --socket PATH --generation N [--idle-grace-ms N]",
            )
        };
        let mut args = args.into_iter();
        if args.next().as_deref() != Some(OsStr::new("--socket")) {
            return Err(usage().into());
        }
        let socket = args.next().ok_or_else(usage)?.into();
        if args.next().as_deref() != Some(OsStr::new("--generation")) {
            return Err(usage().into());
        }
        let holder_gen = parse_number(args.next()).ok_or_else(usage)?;
        let config = Self::new(socket, holder_gen);
        match args.next().as_deref() {
            None => Ok(config),
            Some(flag) if flag == OsStr::new("--idle-grace-ms") => {
                let millis = parse_number(args.next()).ok_or_else(usage)?;
                if args.next().is_some() {
                    return Err(usage().into());
                }
                Ok(config.with_idle_grace(Duration::from_millis(millis)))
            }
            Some(_) => Err(usage().into()),
        }
    }

    pub fn with_idle_grace(mut self, idle_grace: Duration) -> Self {
        self.idle_grace = idle_grace;
        self
    }

    /// Overrides the trusted launch policy of this holder executable.
    pub fn with_spawn(
        mut self,
        spawn: impl Fn(&TermSpawnSpec) -> process::Result<PtyProcess> + Send + Sync + 'static,
    ) -> Self {
        self.spawn = Arc::new(spawn);
        self
    }
}

fn parse_number(arg: Option<OsString>) -> Option<u64> {
    arg?.to_str()?.parse().ok()
}

/// Enters the dedicated holder child process. Call this before starting the host runtime.
/// The launcher supplies bootstrap pipes on stdin and stdout. The holder takes ownership
/// of the process session, signal dispositions, and standard streams.
pub fn run_holder_main(config: HolderLaunchConfig) -> Result<(), TermError> {
    if config.holder_gen == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero holder generation").into());
    }
    if config.idle_grace.is_zero() {
        return Err(TermError::InvalidDuration);
    }
    #[cfg(unix)]
    {
        detach_session()?;
        set_signal(libc::SIGHUP, libc::SIG_IGN)?;
        set_signal(libc::SIGPIPE, libc::SIG_IGN)?;
        set_signal(libc::SIGCHLD, libc::SIG_DFL)?;
    }
    #[cfg(windows)]
    let provision = windows::Bootstrap::take()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    // Restrict the socket at bind, then restore the launcher's mask before spawning PTYs.
    #[cfg(unix)]
    let mask = PrivateUmask::new();
    runtime.block_on(holder::run(
        config.socket,
        config.holder_gen,
        config.idle_grace,
        #[cfg(unix)]
        move |token| {
            drop(mask);
            bootstrap(token)
        },
        #[cfg(windows)]
        move |token| provision.acknowledge(token),
        config.spawn,
    ))?;
    Ok(())
}

#[cfg(unix)]
fn detach_session() -> io::Result<()> {
    // SAFETY: these calls refer to this dedicated process before runtime activity.
    if unsafe { libc::getsid(0) == libc::getpid() || libc::setsid() >= 0 } {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(unix)]
fn set_signal(signal: libc::c_int, action: libc::sighandler_t) -> io::Result<()> {
    // SAFETY: the caller supplies SIG_IGN or SIG_DFL for a valid POSIX signal.
    if unsafe { libc::signal(signal, action) } == libc::SIG_ERR {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
struct PrivateUmask(libc::mode_t);

#[cfg(unix)]
impl PrivateUmask {
    fn new() -> Self {
        // SAFETY: mask changes are confined to the dedicated holder before serving requests.
        Self(unsafe { libc::umask(0o077) })
    }
}

#[cfg(unix)]
impl Drop for PrivateUmask {
    fn drop(&mut self) {
        // SAFETY: restore the exact process mask returned by umask during startup.
        unsafe { libc::umask(self.0) };
    }
}

#[cfg(unix)]
fn bootstrap(token: &HolderAuthToken) -> io::Result<()> {
    let null = null_above_stdio()?;
    let null_fd = null.as_raw_fd();
    {
        let mut stdout = io::stdout().lock();
        stdout.write_all(token.as_bytes())?;
        stdout.flush()?;
        replace_fd(null_fd, libc::STDOUT_FILENO)?;
    }
    let mut acknowledgment = [0; 1];
    io::stdin().lock().read_exact(&mut acknowledgment)?;
    if acknowledgment != [BOOTSTRAP_ACK] {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "holder credential custody was not confirmed",
        ));
    }
    replace_fd(null_fd, libc::STDIN_FILENO)?;
    replace_fd(null_fd, libc::STDERR_FILENO)
}

#[cfg(unix)]
fn null_above_stdio() -> io::Result<File> {
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    if null.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(null);
    }
    // SAFETY: null owns this open fd. F_DUPFD_CLOEXEC returns a distinct fd on success.
    let fd = unsafe {
        libc::fcntl(
            null.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            libc::STDERR_FILENO + 1,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this call takes ownership of the newly duplicated fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) }.into())
}

#[cfg(unix)]
fn replace_fd(source: RawFd, destination: RawFd) -> io::Result<()> {
    // SAFETY: the source is owned and remains open while dup2 redirects standard I/O.
    if unsafe { libc::dup2(source, destination) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
