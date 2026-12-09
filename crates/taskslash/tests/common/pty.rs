//! Pseudo-terminals for the tests.

use std::io;
use std::os::fd::{FromRawFd, OwnedFd};

/// A new pseudo-terminal: (master, slave), closed in a program another test starts meanwhile.
pub fn terminal() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (-1, -1);
    let none = std::ptr::null_mut();
    // SAFETY: openpty writes two fds; null settings and size take the defaults.
    let ok = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            none,
            none.cast(),
            none.cast(),
        )
    };
    assert_eq!(ok, 0, "openpty");
    for fd in [master, slave] {
        // SAFETY: sets a flag on a fresh fd.
        let set = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        assert_eq!(set, 0);
    }
    // SAFETY: two fresh fds nothing else owns.
    unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) }
}

/// For a `pre_exec`: the terminal on stdin becomes the new program's own, so a key typed there
/// signals its foreground job. Async-signal-safe.
pub fn own_terminal() -> io::Result<()> {
    // `ioctl` takes a `c_ulong` request on macOS, where `TIOCSCTTY` is a `c_uint`.
    #[cfg(target_os = "macos")]
    const TIOCSCTTY: libc::c_ulong = libc::TIOCSCTTY as libc::c_ulong;
    #[cfg(target_os = "linux")]
    use libc::TIOCSCTTY;
    // SAFETY: setsid and ioctl change only the calling process.
    if unsafe { libc::setsid() < 0 || libc::ioctl(0, TIOCSCTTY, 0) < 0 } {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
