use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;

use crate::ProcessIdentity;

use super::unix::{ProcessSnapshot, check, owned_file, verify_identity};
use super::{ProcessError, Result};

pub(super) fn mark_close_on_exec() -> io::Result<()> {
    // SAFETY: CLOEXEC preserves the exec error pipe until exec succeeds.
    check(unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        ) as libc::c_int
    })
}

pub(super) fn open_pty_slave(master: RawFd) -> io::Result<File> {
    // SAFETY: the ioctl opens a new descriptor for the peer of this live master.
    owned_file(unsafe {
        libc::ioctl(
            master,
            libc::TIOCGPTPEER,
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    })
}

pub(super) fn snapshot(pid: libc::pid_t) -> Result<ProcessSnapshot> {
    let stat = fs::read(format!("/proc/{pid}/stat")).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            ProcessError::ProcessChanged
        } else {
            error.into()
        }
    })?;
    parse_stat(&stat)
}

fn parse_stat(stat: &[u8]) -> Result<ProcessSnapshot> {
    // The executable name can include parentheses, spaces, and non-UTF-8.
    // The fields outside the enclosing parentheses are ASCII.
    let (Some(start), Some(end)) = (
        stat.iter().position(|byte| *byte == b'('),
        stat.iter().rposition(|byte| *byte == b')'),
    ) else {
        return Err(ProcessError::Invalid("malformed Linux process stat"));
    };
    if start >= end {
        return Err(ProcessError::Invalid("malformed Linux process stat"));
    }
    let pid = parse_field(std::str::from_utf8(&stat[..start]).ok().map(str::trim))?;
    let suffix = std::str::from_utf8(&stat[end + 1..])
        .map_err(|_| ProcessError::Invalid("malformed Linux process stat"))?;
    let mut fields = suffix.split_ascii_whitespace().skip(1);
    let parent = parse_field(fields.next())?;
    let pgid = parse_field(fields.next())?;
    let session = parse_field(fields.next())?;
    let start_time = parse_field(fields.nth(15))?;
    Ok(ProcessSnapshot {
        identity: ProcessIdentity {
            pid,
            start_time,
            pgid,
        },
        parent,
        session,
    })
}

fn parse_field<T: std::str::FromStr>(field: Option<&str>) -> Result<T> {
    field
        .and_then(|value| value.parse().ok())
        .ok_or(ProcessError::Invalid("malformed Linux process stat"))
}

pub(super) fn require_pid_namespace() -> Result<()> {
    let own_stat = parse_stat(&fs::read("/proc/self/stat")?)?;
    // SAFETY: getpid has no pointer, memory, or ownership requirements.
    if own_stat.identity.pid != unsafe { libc::getpid() } as u32 {
        return Err(ProcessError::Unsupported("procfs PID namespace mismatch"));
    }
    Ok(())
}

pub(super) fn signal_terminal(master: &File, signal: libc::c_int) -> Result<()> {
    // The kernel derives the foreground group from this PTY, including when
    // the original group leader has already exited.
    // SAFETY: the master remains live through the ioctl.
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSIG as _, signal) })?;
    Ok(())
}

pub(super) fn signal_foreground(
    master: &File,
    session: ProcessIdentity,
    pgid: libc::pid_t,
    signal: libc::c_int,
) -> Result<()> {
    let before = snapshot(pgid)?;
    if before.session != session.pgid || before.identity.pgid != pgid {
        return Err(ProcessError::ProcessChanged);
    }
    let fd = open_pidfd(pgid)?;
    let current = snapshot(pgid)?;
    verify_identity(before.identity, &current)?;
    // SAFETY: tcgetpgrp reads the live PTY's foreground process group.
    let foreground = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
    if current.session != session.pgid || foreground != pgid {
        return Err(ProcessError::ProcessChanged);
    }
    signal_pidfd_group(&fd, signal)
}

pub(super) fn signal_orphan(pid: libc::pid_t, identity: ProcessIdentity) -> Result<()> {
    let fd = open_pidfd(pid)?;
    verify_identity(identity, &snapshot(pid)?)?;
    signal_pidfd_group(&fd, libc::SIGKILL)
}

fn open_pidfd(pid: libc::pid_t) -> Result<File> {
    // SAFETY: pidfd_open returns a new owned reference to the current PID.
    owned_file(unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) as libc::c_int })
        .map_err(pidfd_error)
}

fn signal_pidfd_group(fd: &File, signal: libc::c_int) -> Result<()> {
    // PIDFD_SIGNAL_PROCESS_GROUP requires Linux 6.9 or later.
    // SAFETY: the kernel resolves the group through the owned PID reference.
    // A null siginfo uses ordinary signal semantics.
    check(unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            signal,
            ptr::null::<libc::siginfo_t>(),
            libc::PIDFD_SIGNAL_PROCESS_GROUP,
        ) as libc::c_int
    })
    .map_err(pidfd_error)
}

fn pidfd_error(error: io::Error) -> ProcessError {
    match error.raw_os_error() {
        Some(libc::ESRCH) => ProcessError::ProcessChanged,
        Some(libc::ENOSYS | libc::EINVAL) => {
            ProcessError::Unsupported("Linux process-group pidfd signaling")
        }
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_process_stat_with_binary_name_and_parentheses() -> Result<()> {
        let mut stat = b"498 (test ) \xff() R 32 498 32".to_vec();
        for _ in 0..15 {
            stat.extend_from_slice(b" 0");
        }
        stat.extend_from_slice(b" 1234567 0 0");
        let snapshot = parse_stat(&stat)?;
        assert_eq!(
            snapshot.identity,
            ProcessIdentity {
                pid: 498,
                start_time: 1234567,
                pgid: 498
            },
        );
        assert_eq!(snapshot.parent, 32);
        assert_eq!(snapshot.session, 32);
        Ok(())
    }
}
