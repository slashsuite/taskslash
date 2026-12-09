//! Where the daemon's socket lives.

use crate::Error;
use std::env;
use std::path::PathBuf;

/// `$TASKSLASH_SOCKET` when set, else `$XDG_RUNTIME_DIR/taskslash/daemon.sock`. macOS has no
/// `XDG_RUNTIME_DIR` (launchd sets none), so there the fallback is the user's own temporary
/// directory, the one `confstr(_CS_DARWIN_USER_TEMP_DIR)` names, which every process of the user
/// sees the same.
pub fn socket_path() -> Result<PathBuf, Error> {
    let set = |name| {
        env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    choose(
        set("TASKSLASH_SOCKET"),
        set("XDG_RUNTIME_DIR"),
        user_temp_dir,
    )
}

/// The socket path from `TASKSLASH_SOCKET`, else `XDG_RUNTIME_DIR`, else `temp`'s directory.
fn choose(
    socket: Option<PathBuf>,
    runtime: Option<PathBuf>,
    temp: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, Error> {
    if let Some(path) = socket {
        return Ok(path);
    }
    match runtime.or_else(temp) {
        Some(dir) => Ok(dir.join("taskslash").join("daemon.sock")),
        None => Err(Error::new("set XDG_RUNTIME_DIR or TASKSLASH_SOCKET")),
    }
}

#[cfg(target_os = "linux")]
fn user_temp_dir() -> Option<PathBuf> {
    None
}

/// The user's temporary directory, private to the user (`/var/folders/../T/`).
#[cfg(target_os = "macos")]
fn user_temp_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; 1024];
    // SAFETY: `buf` is writable for its length; confstr writes at most that many bytes.
    let len = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    // `len` counts the terminating NUL; 0 is an error and past the buffer is cut off.
    if len == 0 || len > buf.len() {
        return None;
    }
    buf.truncate(len - 1);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::unnecessary_wraps,
        reason = "every argument it stands for is an Option"
    )]
    fn path(p: &str) -> Option<PathBuf> {
        Some(PathBuf::from(p))
    }

    #[test]
    fn taskslash_socket_then_the_runtime_dir_then_the_user_temp_dir() {
        let temp = || path("/var/folders/ab/T/");
        let chosen = choose(path("/s.sock"), path("/run/user/1"), temp).unwrap();
        assert_eq!(chosen, PathBuf::from("/s.sock"));
        let chosen = choose(None, path("/run/user/1"), temp).unwrap();
        assert_eq!(chosen, PathBuf::from("/run/user/1/taskslash/daemon.sock"));
        let chosen = choose(None, None, temp).unwrap();
        assert_eq!(
            chosen,
            PathBuf::from("/var/folders/ab/T/taskslash/daemon.sock")
        );
        let none = choose(None, None, || None).unwrap_err();
        assert!(none.to_string().contains("set XDG_RUNTIME_DIR"), "{none}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_has_no_fallback() {
        assert_eq!(user_temp_dir(), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_falls_back_to_the_users_temp_dir() {
        let dir = user_temp_dir().expect("confstr names the user's temp dir");
        assert!(dir.is_dir(), "{}", dir.display());
        // The longest socket path the tests make there must fit sun_path's 104 bytes.
        let longest = dir.join("taskslash").join("daemon.sock");
        assert!(longest.as_os_str().len() < 104, "{}", longest.display());
    }
}
