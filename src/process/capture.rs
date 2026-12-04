//! Nonblocking PTY output operations used by the holder pump.

use std::fs::File;
use std::io::{self, Read};
use std::os::fd::AsRawFd;

use super::check;

pub(super) fn read_output(mut master: &File, bytes: &mut [u8]) -> io::Result<usize> {
    loop {
        match master.read(bytes) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if disconnected(&error) => return Ok(0),
            result => return result,
        }
    }
}

/// Limit post-exit draining to an observed tail. An escaped descendant can
/// otherwise keep the reopened slave busy after the session leader exits.
pub(super) fn pending_output_len(master: &File) -> io::Result<usize> {
    let mut pending: libc::c_int = 0;
    #[cfg(target_os = "linux")]
    let output_queue = libc::FIONREAD;
    // XNU routes FIONREAD to the line discipline's input accounting even
    // on the master. TIOCOUTQ queries the master-readable slave output queue.
    #[cfg(target_os = "macos")]
    let output_queue = libc::TIOCOUTQ;
    // SAFETY: the master is open and the ioctl writes one c_int.
    match check(unsafe { libc::ioctl(master.as_raw_fd(), output_queue, &mut pending) }) {
        Ok(()) => Ok(pending.max(0) as usize),
        Err(error) if disconnected(&error) || error.raw_os_error() == Some(libc::ENOTTY) => Ok(0),
        Err(error) => Err(error),
    }
}

fn disconnected(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EIO | libc::ENXIO))
}
