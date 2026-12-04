use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::{
    DescendantStatus, ProcessExit, ProcessIdentity, ProcessSignal, PtySize, TermSpawnSpec,
    TerminationReceipt,
};

use super::{PreExecHook, ProcessError, Result, VerifiedDirectory, platform};

#[path = "capture.rs"]
mod capture;
#[path = "pty.rs"]
mod pty;

const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Owns a controlling terminal and the wait status of its session leader.
/// A descendant that establishes a different process group can outlive it.
#[derive(Debug)]
pub struct PtyProcess {
    child: Child,
    identity: ProcessIdentity,
    master: File,
    exit: Option<ProcessExit>,
    #[cfg(target_os = "macos")]
    forced_exit: ForcedExit,
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
enum ForcedExit {
    #[default]
    None,
    Pending,
    OutputMayBeDiscarded,
}

impl PtyProcess {
    pub fn spawn(spec: &TermSpawnSpec) -> Result<Self> {
        let cwd = spec
            .cwd
            .as_deref()
            .map(VerifiedDirectory::open)
            .transpose()?;
        Self::launch(spec, cwd, None)
    }

    /// Apply the hook in the same pre-exec sequence as the directory and PTY
    /// setup. The supplied directory descriptor is authoritative. If the spec
    /// names a directory, this entry point requires a verified descriptor.
    pub fn spawn_with_pre_exec(
        spec: &TermSpawnSpec,
        directory: Option<VerifiedDirectory>,
        hook: PreExecHook,
    ) -> Result<Self> {
        if spec.cwd.is_some() && directory.is_none() {
            return Err(ProcessError::Invalid(
                "the launch hook requires a verified directory",
            ));
        }
        Self::launch(spec, directory, Some(hook))
    }

    fn launch(
        spec: &TermSpawnSpec,
        directory: Option<VerifiedDirectory>,
        hook: Option<PreExecHook>,
    ) -> Result<Self> {
        require_waitable_children()?;
        #[cfg(target_os = "linux")]
        platform::require_pid_namespace()?;
        let (master, slave) = pty::open_pty(spec.size)?;
        let mut command = Command::new(&spec.program);
        command
            .args(&spec.args)
            .env_clear()
            .envs(&spec.env)
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        configure_child(&mut command, directory, hook);

        let mut child = command.spawn()?;
        // Drop parent-owned slave handles before observing or releasing exit.
        drop(command);
        let pid = child.id() as libc::pid_t;
        let identity = observe_exit(pid, libc::WNOHANG)
            .and_then(|_| snapshot_for_child(pid))
            .map(|snapshot| snapshot.identity);
        match identity {
            Ok(identity) => Ok(Self {
                child,
                identity,
                master,
                exit: None,
                #[cfg(target_os = "macos")]
                forced_exit: ForcedExit::None,
            }),
            Err(error) => {
                clean_up_failed_launch(&mut child, &master);
                Err(error)
            }
        }
    }

    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// The open, nonblocking terminal master. Use `write_input` when a write
    /// also needs an immediate check of the child state.
    pub fn master(&self) -> &File {
        &self.master
    }

    pub fn is_alive(&self) -> Result<bool> {
        if self.exit.is_some() {
            return Ok(false);
        }
        Ok(!observe_exit(self.identity.pgid, libc::WNOHANG)?)
    }

    pub fn write_input(&self, bytes: &[u8]) -> Result<usize> {
        self.require_live()?;
        Ok(pty::write_input(&self.master, bytes)?)
    }

    /// A drained/disconnected terminal returns zero on both platforms.
    pub fn read_output(&self, bytes: &mut [u8]) -> io::Result<usize> {
        capture::read_output(&self.master, bytes)
    }

    pub fn pending_output_len(&self) -> io::Result<usize> {
        capture::pending_output_len(&self.master)
    }

    pub fn resize(&self, size: PtySize) -> Result<()> {
        self.require_live()?;
        pty::resize(&self.master, size)
    }

    pub fn foreground_pgid(&self) -> Result<i32> {
        pty::foreground_pgid(&self.master)
    }

    pub fn echo_enabled(&self) -> Result<bool> {
        pty::echo_enabled(&self.master)
    }

    fn require_live(&self) -> Result<()> {
        if !self.is_alive()? {
            return Err(ProcessError::ProcessChanged);
        }
        Ok(())
    }

    /// Interrupt and quit target the foreground job. Other signals target the
    /// owned launch group and attempt the separate foreground group if the
    /// platform can prove its identity.
    pub fn signal(&mut self, signal: ProcessSignal) -> Result<()> {
        if self.exit.is_some() {
            return Err(ProcessError::ProcessChanged);
        }
        let pgid = self.identity.pgid;
        let exited = observe_exit(pgid, libc::WNOHANG)?;
        verify_identity(self.identity, &snapshot_for_child(pgid)?)?;
        let raw_signal = match signal {
            ProcessSignal::Interrupt | ProcessSignal::Quit => {
                if exited {
                    return Err(ProcessError::ProcessChanged);
                }
                let raw_signal = if signal == ProcessSignal::Interrupt {
                    libc::SIGINT
                } else {
                    libc::SIGQUIT
                };
                return platform::signal_terminal(&self.master, raw_signal);
            }
            ProcessSignal::Hangup => libc::SIGHUP,
            ProcessSignal::Terminate => libc::SIGTERM,
            ProcessSignal::Kill => libc::SIGKILL,
            ProcessSignal::Stop => libc::SIGSTOP,
            ProcessSignal::Continue => libc::SIGCONT,
        };
        // A separate foreground group is attempted while the startup leader
        // still pins this PTY session. Fallibility here cannot prevent cleanup
        // of the owned group or XNU's mandatory hard-exit drain release.
        self.signal_separate_foreground(raw_signal);
        if let Err(error) = signal_group(pgid, raw_signal) {
            // XNU can report EPERM when the live leader becomes a zombie during delivery.
            if error.kind() != io::ErrorKind::PermissionDenied
                || !observe_exit(pgid, libc::WNOHANG)?
            {
                return Err(error.into());
            }
        }
        #[cfg(target_os = "macos")]
        if signal == ProcessSignal::Kill && matches!(self.forced_exit, ForcedExit::None) {
            self.forced_exit = ForcedExit::Pending;
        }
        Ok(())
    }

    fn signal_separate_foreground(&self, signal: libc::c_int) {
        if let Ok(foreground) = self.foreground_pgid()
            && foreground != self.identity.pgid
        {
            let _ = platform::signal_foreground(&self.master, self.identity, foreground, signal);
        }
    }

    /// Reap without blocking on unread PTY output. A requested hard kill
    /// releases a pending XNU terminal drain a step at a time.
    pub fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        if let Some(exit) = self.exit {
            return Ok(Some(exit));
        }
        let pgid = self.identity.pgid;
        if !observe_exit(pgid, libc::WNOHANG)? {
            #[cfg(target_os = "macos")]
            if !matches!(self.forced_exit, ForcedExit::None)
                && platform::discard_queued_output(&self.master)?
            {
                self.forced_exit = ForcedExit::OutputMayBeDiscarded;
            }
            return Ok(None);
        }

        // The observed exit proves the owned child can be reaped. Group cleanup requires a
        // matching identity; the termination receipt leaves descendants unconfirmed.
        if let Ok(snapshot) = snapshot_for_child(pgid)
            && verify_identity(self.identity, &snapshot).is_ok()
            && let Err(error) = signal_group(pgid, libc::SIGKILL)
            && error.kind() != io::ErrorKind::PermissionDenied
        {
            return Err(error.into());
        }
        let status = self.child.wait()?;
        Ok(Some(self.record_exit(status)))
    }

    /// Reap the leader after a graceful interval and a revalidated escalation.
    /// On macOS, releasing a blocked hard exit can discard queued PTY output.
    pub fn terminate(&mut self, grace: Duration) -> Result<TerminationReceipt> {
        if let Some(exit) = self.try_wait()? {
            return Ok(termination_receipt(exit));
        }
        if !grace.is_zero() {
            self.signal(ProcessSignal::Terminate)?;
            let start = Instant::now();
            while start.elapsed() < grace {
                if let Some(exit) = self.try_wait()? {
                    return Ok(termination_receipt(exit));
                }
                std::thread::sleep(EXIT_POLL_INTERVAL.min(grace.saturating_sub(start.elapsed())));
            }
        }

        self.signal(ProcessSignal::Kill)?;
        #[cfg(target_os = "macos")]
        if platform::release_pty_exit(&self.master, self.identity.pgid)? {
            self.forced_exit = ForcedExit::OutputMayBeDiscarded;
        }
        loop {
            if let Some(exit) = self.try_wait()? {
                return Ok(termination_receipt(exit));
            }
            std::thread::sleep(EXIT_POLL_INTERVAL);
        }
    }

    fn record_exit(&mut self, status: ExitStatus) -> ProcessExit {
        let exit = ProcessExit {
            code: status.code(),
            signal: status.signal(),
            #[cfg(target_os = "macos")]
            output_discarded: matches!(self.forced_exit, ForcedExit::OutputMayBeDiscarded),
            #[cfg(target_os = "linux")]
            output_discarded: false,
        };
        self.exit = Some(exit);
        exit
    }
}

impl Drop for PtyProcess {
    fn drop(&mut self) {
        if self.exit.is_none()
            && self.terminate(Duration::ZERO).is_err()
            && matches!(observe_exit(self.identity.pgid, libc::WNOHANG), Ok(true))
        {
            let _ = self.child.wait();
        }
    }
}

fn termination_receipt(exit: ProcessExit) -> TerminationReceipt {
    TerminationReceipt {
        exit,
        // A separate or detached group may survive. Signalling the startup
        // and verified foreground groups cannot prove an empty process tree.
        descendants: DescendantStatus::Unconfirmed,
    }
}

fn configure_child(
    command: &mut Command,
    directory: Option<VerifiedDirectory>,
    hook: Option<PreExecHook>,
) {
    // SAFETY: the closure owns its resources and only calls async-signal-safe
    // operations on the child side. Constructing the hook requires that contract.
    unsafe {
        command.pre_exec(move || {
            if let Some(VerifiedDirectory(dir)) = &directory {
                check(libc::fchdir(dir.as_raw_fd()))?;
            }
            check(libc::setsid())?;
            check(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0))?;
            for signal in [libc::SIGHUP, libc::SIGPIPE] {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            platform::mark_close_on_exec()?;
            if let Some(hook) = &hook {
                hook.apply()?;
            }
            Ok(())
        });
    }
}

fn clean_up_failed_launch(child: &mut Child, master: &File) {
    let pid = child.id() as libc::pid_t;
    // The successful exec established the group in configure_child. Wait
    // ownership pins its ID even though the identity snapshot failed.
    if let Ok(exited) = observe_exit(pid, libc::WNOHANG)
        && (signal_group(pid, libc::SIGKILL).is_ok() || exited)
    {
        #[cfg(target_os = "macos")]
        let _ = platform::release_pty_exit(master, pid);
        #[cfg(target_os = "linux")]
        let _ = master;
        let _ = child.wait();
    }
}

pub(super) fn above_stdio(file: File) -> io::Result<File> {
    if file.as_raw_fd() > libc::STDERR_FILENO {
        return Ok(file);
    }
    // SAFETY: file owns the descriptor through duplication.
    let duplicate = unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_DUPFD_CLOEXEC,
            libc::STDERR_FILENO + 1,
        )
    };
    owned_file(duplicate)
}

pub(super) fn owned_file(fd: RawFd) -> io::Result<File> {
    check(fd)?;
    // SAFETY: callers pass a newly opened descriptor or the failure sentinel.
    Ok(unsafe { File::from_raw_fd(fd) })
}

pub(super) fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn require_waitable_children() -> Result<()> {
    let mut action = MaybeUninit::<libc::sigaction>::uninit();
    // SAFETY: a null action only queries the disposition. Success initializes
    // the supplied output.
    check(unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), action.as_mut_ptr()) })?;
    let action = unsafe { action.assume_init() };
    if action.sa_sigaction == libc::SIG_IGN || action.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(ProcessError::Unsupported("SIGCHLD discards child status"));
    }
    Ok(())
}

pub(super) struct ProcessSnapshot {
    pub(super) identity: ProcessIdentity,
    pub(super) parent: libc::pid_t,
    #[cfg(target_os = "linux")]
    pub(super) session: libc::pid_t,
}

pub(super) fn observe_exit(pid: libc::pid_t, flags: libc::c_int) -> Result<bool> {
    loop {
        // Darwin leaves siginfo untouched when WNOHANG finds no exit.
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: WNOWAIT makes the wait status observable without releasing
        // the child PID or the identity of its process group.
        let result = check(unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT | flags,
            )
        });
        match result {
            Ok(()) => return Ok(unsafe { (*info.as_ptr()).si_pid() } == pid),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                return Err(ProcessError::ProcessChanged);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn snapshot_for_child(pid: libc::pid_t) -> Result<ProcessSnapshot> {
    let snapshot = platform::snapshot(pid)?;
    // SAFETY: getpid has no memory or ownership requirements.
    if snapshot.parent != unsafe { libc::getpid() }
        || snapshot.identity.pid != pid as u32
        || snapshot.identity.pgid != pid
    {
        return Err(ProcessError::ProcessChanged);
    }
    Ok(snapshot)
}

pub(super) fn verify_identity(expected: ProcessIdentity, current: &ProcessSnapshot) -> Result<()> {
    if current.identity != expected {
        return Err(ProcessError::ProcessChanged);
    }
    Ok(())
}

fn signal_group(pgid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    if pgid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid process group",
        ));
    }
    // SAFETY: callers supply the group of an unreaped, verified child.
    let result = check(unsafe { libc::kill(-pgid, signal) });
    match result {
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        #[cfg(target_os = "macos")]
        Err(error)
            if error.raw_os_error() == Some(libc::EPERM) && platform::group_has_exited(pgid) =>
        {
            Ok(())
        }
        result => result,
    }
}

/// Clean up a session leader recorded before the holder was lost. Use only
/// for identities without another active wait owner. For nonchildren, Linux
/// signals through pidfd while the OS-selected parent owns the wait status.
pub fn reap_orphan(identity: ProcessIdentity) -> Result<()> {
    let pid = libc::pid_t::try_from(identity.pid)
        .ok()
        .filter(|pid| *pid > 1 && *pid == identity.pgid)
        .ok_or(ProcessError::Invalid("invalid process group leader"))?;
    #[cfg(target_os = "linux")]
    platform::require_pid_namespace()?;
    match observe_exit(pid, libc::WNOHANG) {
        Ok(_) => {
            verify_identity(identity, &snapshot_for_child(pid)?)?;
            signal_group(pid, libc::SIGKILL)?;
            loop {
                // SAFETY: the verified group leader is a child of this process.
                let result = check(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) });
                match result {
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    result => return Ok(result?),
                }
            }
        }
        Err(ProcessError::ProcessChanged) => platform::signal_orphan(pid, identity),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::Path;
    use std::thread;

    use super::*;

    const DEADLINE: Duration = Duration::from_secs(5);
    const FLOOD_TEST: &str = "force_exit_releases_a_full_pty";
    const FLOOD_STAGE: &str = "OCTOII_TERM_TEST_FLOOD_STAGE";
    const FLOOD_MARKER: &str = "OCTOII_TERM_TEST_FLOOD_MARKER";
    const FLOOD_PEER: &str = "OCTOII_TERM_TEST_FLOOD_PEER";

    fn shell(script: &str) -> TermSpawnSpec {
        let mut spec = TermSpawnSpec::new("/bin/sh");
        spec.args = vec!["-c".into(), script.into()];
        spec
    }

    fn expect_bytes(process: &PtyProcess, expected: &[u8]) -> Result<()> {
        let until = Instant::now() + DEADLINE;
        let mut bytes = vec![0; expected.len()];
        let mut offset = 0;
        while offset < bytes.len() {
            match process.read_output(&mut bytes[offset..]) {
                Ok(0) => panic!("PTY ended before delivering {expected:?}"),
                Ok(count) => offset += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "timed out waiting for PTY output");
                    thread::sleep(EXIT_POLL_INTERVAL);
                }
                Err(error) => return Err(error.into()),
            }
        }
        assert_eq!(bytes, expected);
        Ok(())
    }

    fn wait_for_exit(process: &mut PtyProcess) -> Result<ProcessExit> {
        let until = Instant::now() + DEADLINE;
        loop {
            if let Some(exit) = process.try_wait()? {
                return Ok(exit);
            }
            assert!(Instant::now() < until, "terminal process did not exit");
            thread::sleep(EXIT_POLL_INTERVAL);
        }
    }

    #[test]
    fn exchanges_input_and_resizes_then_preserves_the_exit_tail() -> Result<()> {
        let mut process = PtyProcess::spawn(&shell(
            "set -e; test -t 0; test -t 1; test -t 2; /bin/stty -echo;              printf 'ready\n'; IFS= read -r input; /bin/stty size;              printf '%s\n' \"$input\" >&2; exit 7",
        ))?;
        expect_bytes(&process, b"ready\r\n")?;
        assert!(process.is_alive()?);
        assert_eq!(
            process.read_output(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!process.echo_enabled()?);
        assert_eq!(process.foreground_pgid()?, process.identity().pgid);
        process.resize(PtySize { cols: 97, rows: 31 })?;
        assert_eq!(process.write_input(b"terminal input\n")?, 15);
        expect_bytes(&process, b"31 97\r\nterminal input\r\n")?;
        let expected = ProcessExit {
            code: Some(7),
            signal: None,
            output_discarded: false,
        };
        assert_eq!(wait_for_exit(&mut process)?, expected);
        assert_eq!(process.try_wait()?, Some(expected));
        assert!(matches!(
            process.write_input(b"late"),
            Err(ProcessError::ProcessChanged)
        ));
        assert!(matches!(
            observe_exit(process.identity().pgid, libc::WNOHANG),
            Err(ProcessError::ProcessChanged)
        ));
        Ok(())
    }

    #[test]
    fn pre_exec_uses_the_pinned_directory_and_marks_sparse_inherited_fds() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cwd = root.path().join("cwd");
        fs::create_dir(&cwd)?;
        fs::write(cwd.join("marker"), "verified\n")?;
        let directory = VerifiedDirectory::open(&cwd)?;
        let mut stat = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the verified directory and output buffer are live.
        check(unsafe { libc::fstat(directory.0.as_raw_fd(), stat.as_mut_ptr()) })?;
        let stat = unsafe { stat.assume_init() };
        let (device, inode) = (stat.st_dev, stat.st_ino);
        fs::rename(&cwd, root.path().join("moved"))?;
        fs::create_dir(&cwd)?;
        fs::write(cwd.join("marker"), "replacement\n")?;

        let file = File::open(cwd.join("marker"))?;
        // SAFETY: file is open and F_DUPFD returns a new owned descriptor.
        let sparse_fd = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD, 200) };
        let inherited = owned_file(sparse_fd)?;
        let mut spec = shell("read value < marker; printf '%s\n' \"$value\"");
        spec.cwd = Some(cwd);
        // SAFETY: the hook uses preallocated stack data and only makes syscalls.
        let hook = unsafe {
            PreExecHook::new(move || {
                let mut stat = MaybeUninit::<libc::stat>::uninit();
                check(libc::stat(c".".as_ptr(), stat.as_mut_ptr()))?;
                let stat = stat.assume_init();
                let flags = libc::fcntl(inherited.as_raw_fd(), libc::F_GETFD);
                check(flags)?;
                let pid = libc::getpid();
                if stat.st_ino != inode
                    || stat.st_dev != device
                    || libc::getsid(0) != pid
                    || libc::tcgetpgrp(libc::STDIN_FILENO) != pid
                    || flags & libc::FD_CLOEXEC == 0
                {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                Ok(())
            })
        };

        let mut process = PtyProcess::spawn_with_pre_exec(&spec, Some(directory), hook)?;
        expect_bytes(&process, b"verified\r\n")?;
        assert_eq!(wait_for_exit(&mut process)?.code, Some(0));
        Ok(())
    }

    #[test]
    fn interrupts_the_current_terminal_job() -> Result<()> {
        let mut process = PtyProcess::spawn(&shell(
            "trap 'exit 23' INT; printf 'ready\n'; while :; do /bin/sleep 1; done",
        ))?;
        expect_bytes(&process, b"ready\r\n")?;
        process.signal(ProcessSignal::Interrupt)?;
        assert_eq!(wait_for_exit(&mut process)?.code, Some(23));
        Ok(())
    }

    #[test]
    fn rejects_a_stale_process_identity_without_signaling() -> Result<()> {
        let mut process = PtyProcess::spawn(&shell("exec /bin/sleep 30"))?;
        let mut stale = process.identity();
        stale.start_time += 1;
        assert!(matches!(
            reap_orphan(stale),
            Err(ProcessError::ProcessChanged)
        ));
        assert!(process.is_alive()?);
        process.signal(ProcessSignal::Kill)?;
        assert_eq!(wait_for_exit(&mut process)?.signal, Some(libc::SIGKILL));
        Ok(())
    }

    #[test]
    fn force_exit_releases_a_full_pty() -> Result<()> {
        if let Some(socket) = std::env::var_os(FLOOD_PEER) {
            return hold_group_peer(Path::new(&socket));
        }
        if let Some(marker) = std::env::var_os(FLOOD_MARKER) {
            return fill_terminal(Path::new(&marker));
        }
        if std::env::var_os(FLOOD_STAGE).is_some() {
            return exercise_forced_exit();
        }
        // Isolate the XNU wait in another process so a regression has a real
        // deadline even if the kernel stops the worker in the exit path.
        let mut worker = Command::new(std::env::current_exe()?)
            .args(flood_test_args())
            .env(FLOOD_STAGE, "1")
            .spawn()?;
        let until = Instant::now() + DEADLINE * 2;
        loop {
            if let Some(status) = worker.try_wait()? {
                assert!(status.success(), "forced PTY exit test failed: {status}");
                return Ok(());
            }
            if Instant::now() >= until {
                let _ = worker.kill();
                panic!("forced PTY exit did not release the worker");
            }
            thread::sleep(EXIT_POLL_INTERVAL);
        }
    }

    fn flood_test_args() -> [String; 3] {
        let (_, module) = module_path!().split_once("::").unwrap();
        [
            "--exact".into(),
            format!("{module}::{FLOOD_TEST}"),
            "--nocapture".into(),
        ]
    }

    fn exercise_forced_exit() -> Result<()> {
        let root = tempfile::tempdir_in("/tmp")?;
        let marker = root.path().join("full");
        let listener = UnixListener::bind(root.path().join("peer"))?;
        listener.set_nonblocking(true)?;
        let mut spec = TermSpawnSpec::new(std::env::current_exe()?);
        spec.args = flood_test_args().map(Into::into).into();
        spec.env.insert(FLOOD_MARKER.into(), marker.clone().into());
        let mut process = PtyProcess::spawn(&spec)?;
        // Keep a slave open independently of the child so a slave-side close
        // cannot mask a missing XNU drain release.
        #[cfg(target_os = "macos")]
        let _slave = platform::open_pty_slave(process.master().as_raw_fd())?;
        let until = Instant::now() + DEADLINE;
        while !marker.try_exists()? {
            assert!(Instant::now() < until, "child did not fill its terminal");
            thread::sleep(EXIT_POLL_INTERVAL);
        }
        let before = process.pending_output_len().expect("pending before");
        assert!(before > 0);
        let mut peer = loop {
            match listener.accept() {
                Ok((peer, _)) => break peer,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "group peer failed to connect");
                    thread::sleep(EXIT_POLL_INTERVAL);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let receipt = process
            .terminate(Duration::ZERO)
            .expect("terminate full PTY");
        assert_eq!(receipt.exit.signal, Some(libc::SIGKILL));
        assert_eq!(receipt.descendants, DescendantStatus::Unconfirmed);
        peer.set_nonblocking(true)?;
        let until = Instant::now() + DEADLINE;
        loop {
            match peer.read(&mut [0]) {
                Ok(count) => {
                    assert_eq!(count, 0, "unexpected data from startup-group peer");
                    break;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < until, "startup-group descendant survived");
                    thread::sleep(EXIT_POLL_INTERVAL);
                }
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(target_os = "macos")]
        if process.pending_output_len().expect("pending after") < before {
            assert!(receipt.exit.output_discarded);
        }
        #[cfg(target_os = "linux")]
        assert!(!receipt.exit.output_discarded);
        Ok(())
    }

    fn fill_terminal(marker: &Path) -> Result<()> {
        let mut peer = Command::new(std::env::current_exe()?)
            .args(flood_test_args())
            .env_remove(FLOOD_MARKER)
            .env(FLOOD_PEER, marker.with_file_name("peer"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let fd = libc::STDOUT_FILENO;
        // SAFETY: fd is the test child's inherited terminal output.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        check(flags)?;
        check(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
        let bytes = [b'x'; 256];
        loop {
            // SAFETY: bytes is initialized and remains live through write.
            let count = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
            if count == -1 {
                let error = io::Error::last_os_error();
                match error.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => break,
                    _ => return Err(error.into()),
                }
            }
        }
        File::create(marker)?;
        let until = Instant::now() + DEADLINE * 3;
        while Instant::now() < until {
            assert_eq!(peer.try_wait()?, None);
            thread::sleep(Duration::from_millis(5));
        }
        panic!("terminal process survived a forced exit")
    }

    fn hold_group_peer(socket: &Path) -> Result<()> {
        // Ignore the session leader's hangup so socket EOF proves group death.
        // SAFETY: this disposition change is limited to the dedicated peer.
        assert_ne!(
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) },
            libc::SIG_ERR
        );
        let _peer = UnixStream::connect(socket)?;
        thread::sleep(DEADLINE * 3);
        panic!("startup-group peer survived a forced exit")
    }
}
