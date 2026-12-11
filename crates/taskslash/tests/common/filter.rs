//! Filter plugins for the tests: script filters, and the redactor this workspace builds.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

/// A filter that hangs, and writes its pid to `pids` beside itself first.
pub const HANGS: &str = "#!/bin/sh\necho $$ >> \"${0%/*}/pids\"\nexec sleep 600";

/// The pids of the two [`HANGS`] filters of one command in `dir`, once both run.
pub fn hanging(dir: &Path) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let pids = std::fs::read_to_string(dir.join("pids")).unwrap_or_default();
        if pids.matches('\n').count() == 2 {
            return pids.lines().map(str::to_owned).collect();
        }
        assert!(Instant::now() < deadline, "the filters never started");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Whether process `pid` is gone or a zombie. Asks the kernel with `kill(pid, 0)`, then `ps` for a
/// zombie, so it reads the same on Linux and macOS. Panics when `ps` cannot answer.
pub fn gone(pid: &str) -> bool {
    let number: libc::pid_t = pid.trim().parse().expect("a pid");
    // SAFETY: signal 0 only checks that the process exists and may be signalled.
    if unsafe { libc::kill(number, 0) } < 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) => true,
            Some(libc::EPERM) => false,
            _ => panic!("kill({number}, 0): {error}"),
        };
    }
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p"])
        .arg(number.to_string())
        .output()
        .expect("ps runs");
    let stat = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        assert!(
            out.status.code() == Some(1) && stat.trim().is_empty(),
            "ps -o stat= -p {number} failed: {out:?}"
        );
        return true;
    }
    stat.trim_start().starts_with('Z')
}

/// Waits up to `secs` for every process of `pids` to be gone, or a zombie nobody has reaped yet.
pub fn assert_gone(mut pids: Vec<String>, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        pids.retain(|pid| !gone(pid));
        if pids.is_empty() {
            return;
        }
        if Instant::now() >= deadline {
            let _ = Command::new("kill").arg("-9").args(&pids).status();
            panic!("processes still running after their client ended: {pids:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Puts `taskslash-filter-<name>` with `body` in `dir`. A shell writes it: a child another test
/// forks meanwhile would hold a file open for writing here, and running that file would fail.
pub fn script(dir: &Path, name: &str, body: &str) {
    let status = Command::new("sh")
        .args(["-c", r#"printf '%s\n' "$2" > "$1" && chmod +x "$1""#, "sh"])
        .arg(dir.join(format!("taskslash-filter-{name}")))
        .arg(body)
        .status()
        .unwrap();
    assert!(status.success());
}

/// `PATH` with `dir` in front.
pub fn path(dir: &Path) -> OsString {
    let rest = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(&rest));
    std::env::join_paths(dirs).unwrap()
}

/// The directory `taskslash-filter-redact` is in, built first: cargo gives a test only the binaries
/// of its own crate.
pub fn redactor() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let target = Path::new(env!("CARGO_BIN_EXE_taskslash"))
            .ancestors()
            .nth(2)
            .unwrap();
        let built = Command::new(env!("CARGO"))
            .args([
                "build",
                "--locked",
                "--quiet",
                "--package",
                "taskslash-redact",
            ])
            .arg("--target-dir")
            .arg(target)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .status()
            .unwrap();
        assert!(built.success(), "the redactor builds");
        target.join("debug")
    })
}
