//! Filter plugins for the tests: script filters, and the redactor this workspace builds.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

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
