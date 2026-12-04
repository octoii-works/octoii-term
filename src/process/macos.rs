use std::fs::File;
use std::io;
use std::mem::{MaybeUninit, size_of};
use std::os::fd::{AsRawFd, RawFd};
use std::ptr;
use std::thread;
use std::time::Duration;

use crate::ProcessIdentity;

use super::unix::{ProcessSnapshot, check, observe_exit, owned_file, verify_identity};
use super::{ProcessError, Result};

pub(super) fn mark_close_on_exec() -> io::Result<()> {
    // XNU's size query returns the descriptor-table capacity plus headroom.
    // Query in the forked child so concurrent opens in the parent are excluded.
    // SAFETY: this is a size-only proc_info request with no output pointer.
    let bytes =
        unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in (libc::STDERR_FILENO + 1)..bytes / size_of::<libc::proc_fdinfo>() as i32 {
        // SAFETY: fcntl sets a flag on an existing descriptor or fails with
        // EBADF for a vacant slot. CLOEXEC preserves std's exec error pipe.
        if let Err(error) = check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })
            && error.raw_os_error() != Some(libc::EBADF)
        {
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn open_pty_slave(master: RawFd) -> io::Result<File> {
    // TIOCPTYGNAME supplies a caller-owned buffer for the live master's peer.
    let mut name = [0 as libc::c_char; 128];
    // SAFETY: the buffer is the size required by the ioctl.
    check(unsafe { libc::ioctl(master, libc::TIOCPTYGNAME as _, name.as_mut_ptr()) })?;
    if !name.contains(&0) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    // SAFETY: name has a NUL terminator in the caller-owned buffer.
    owned_file(unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    })
}

pub(super) fn release_pty_exit(master: &File, pid: libc::pid_t) -> Result<bool> {
    // XNU can wait for the controlling terminal to drain even after SIGKILL.
    let mut discarded = false;
    while !observe_exit(pid, libc::WNOHANG)? {
        if !discard_queued_output(master)? {
            break;
        }
        discarded = true;
        thread::sleep(Duration::from_millis(1));
    }
    Ok(discarded)
}

pub(super) fn discard_queued_output(master: &File) -> Result<bool> {
    loop {
        // SAFETY: the master remains open while tcflush discards queued output.
        match check(unsafe { libc::tcflush(master.as_raw_fd(), libc::TCOFLUSH) }) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::ENOTTY | libc::EIO | libc::ENXIO)
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) fn snapshot(pid: libc::pid_t) -> Result<ProcessSnapshot> {
    let info = bsd_info(pid)?;
    let start_time = info
        .pbi_start_tvsec
        .checked_mul(1_000_000)
        .and_then(|sec| sec.checked_add(info.pbi_start_tvusec))
        .ok_or(ProcessError::Overflow)?;
    Ok(ProcessSnapshot {
        identity: ProcessIdentity {
            pid: info.pbi_pid,
            start_time,
            pgid: info.pbi_pgid as libc::pid_t,
        },
        parent: info.pbi_ppid as libc::pid_t,
    })
}

fn bsd_info(pid: libc::pid_t) -> Result<libc::proc_bsdinfo> {
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer has the full size for PROC_PIDTBSDINFO. Its
    // argument also requests unreaped processes.
    let bytes = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            1,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if bytes == size {
        // SAFETY: the kernel wrote the full structure.
        return Ok(unsafe { info.assume_init() });
    }
    if bytes != 0 {
        return Err(ProcessError::Unsupported(
            "unexpected macOS process info size",
        ));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Err(ProcessError::ProcessChanged);
    }
    Err(error.into())
}

pub(super) fn group_has_exited(group: libc::pid_t) -> bool {
    // PROC_PGRP_ONLY in Darwin sys/proc_info.h.
    const PROC_PGRP_ONLY: u32 = 2;
    const SZOMB: u32 = 5;
    // SAFETY: a null output queries the required size in bytes.
    let space = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, group as u32, ptr::null_mut(), 0) };
    if space <= 0 {
        return false;
    }
    let mut pids = vec![0; (space as usize).div_ceil(size_of::<libc::pid_t>())];
    // SAFETY: pids has the requested capacity and stays live through the call.
    let bytes = unsafe {
        libc::proc_listpids(
            PROC_PGRP_ONLY,
            group as u32,
            pids.as_mut_ptr().cast(),
            space,
        )
    };
    if bytes <= 0 || bytes >= space {
        return false;
    }
    pids.truncate(bytes as usize / size_of::<libc::pid_t>());
    pids.into_iter().all(|pid| match bsd_info(pid) {
        Ok(info) => info.pbi_pgid != group as u32 || info.pbi_status == SZOMB,
        Err(ProcessError::ProcessChanged) => true,
        Err(_) => false,
    })
}

pub(super) fn signal_terminal(master: &File, signal: libc::c_int) -> Result<()> {
    // XNU locks the PTY while delivering the signal to the current foreground
    // group. It may flush the line discipline as for a keyboard interrupt.
    // SAFETY: XNU's TIOCSIG takes the signal number by value and the master
    // remains open for the duration of the call.
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSIG as _, signal) })?;
    Ok(())
}

pub(super) fn signal_foreground(
    _master: &File,
    _session: ProcessIdentity,
    _pgid: libc::pid_t,
    _signal: libc::c_int,
) -> Result<()> {
    Err(ProcessError::Unsupported(
        "macOS cannot safely signal a non-child process group by identity",
    ))
}

pub(super) fn signal_orphan(pid: libc::pid_t, identity: ProcessIdentity) -> Result<()> {
    verify_identity(identity, &snapshot(pid)?)?;
    Err(ProcessError::Unsupported(
        "macOS cannot safely signal a non-child process group by identity",
    ))
}
