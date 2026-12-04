use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsRawFd;

use crate::PtySize;

use super::{ProcessError, Result, above_stdio, check, owned_file, platform};

pub(super) fn open_pty(size: PtySize) -> Result<(File, File)> {
    // SAFETY: posix_openpt opens a new master descriptor.
    let master = above_stdio(owned_file(unsafe {
        libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
    })?)?;
    // SAFETY: master is a live PTY descriptor.
    check(unsafe { libc::grantpt(master.as_raw_fd()) })?;
    // SAFETY: grantpt succeeded and the descriptor remains open.
    check(unsafe { libc::unlockpt(master.as_raw_fd()) })?;
    let slave = above_stdio(platform::open_pty_slave(master.as_raw_fd())?)?;
    resize(&slave, size)?;
    Ok((master, slave))
}

pub(super) fn resize(terminal: &File, size: PtySize) -> Result<()> {
    if !size.is_valid() {
        return Err(ProcessError::Invalid("PTY size is out of bounds"));
    }
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the descriptor and winsize remain live through the ioctl.
    check(unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &winsize) })?;
    Ok(())
}

pub(super) fn foreground_pgid(terminal: &File) -> Result<i32> {
    // SAFETY: the descriptor remains live through tcgetpgrp.
    let group = unsafe { libc::tcgetpgrp(terminal.as_raw_fd()) };
    check(group)?;
    if group <= 1 {
        return Err(ProcessError::ProcessChanged);
    }
    Ok(group)
}

pub(super) fn echo_enabled(terminal: &File) -> Result<bool> {
    let mut settings = MaybeUninit::<libc::termios>::uninit();
    // SAFETY: the descriptor is open and the kernel initializes settings on success.
    check(unsafe { libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()) })?;
    Ok(unsafe { settings.assume_init() }.c_lflag & libc::ECHO != 0)
}

pub(super) fn write_input(mut terminal: &File, bytes: &[u8]) -> io::Result<usize> {
    use std::io::Write;
    terminal.write(bytes)
}
