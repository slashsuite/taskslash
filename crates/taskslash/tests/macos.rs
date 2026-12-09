//! The daemon on macOS with no socket set: it binds in the user's temporary directory, `status`
//! finds it there with no env either, and the real sampler reports the machine.
#![cfg(target_os = "macos")]

use serde_json::Value;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_taskslash");

/// The daemon, killed on drop.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn taskslash(args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env_remove("TASKSLASH_SOCKET")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("TASKSLASH_FAKE_MACHINE")
        .stdin(Stdio::null());
    command
}

#[test]
fn status_finds_the_daemon_with_no_env_and_shows_the_machine() {
    let db = std::env::temp_dir().join(format!("tkmac-{}.db", std::process::id()));
    let mut daemon = Daemon(
        taskslash(&["daemon"])
            .env("TASKSLASH_DB", &db)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the daemon starts"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status: Value = loop {
        let out = taskslash(&["status", "--json"]).output().unwrap();
        if out.status.success() {
            break serde_json::from_slice(&out.stdout).unwrap();
        }
        assert!(Instant::now() < deadline, "no answer in 10 s: {out:?}");
        thread::sleep(Duration::from_millis(100));
    };
    // The answer is this test's daemon, not an installed one that already holds the socket.
    assert!(daemon.0.try_wait().unwrap().is_none(), "the daemon exited");
    assert_eq!(
        status["daemon"]["pid"].as_u64(),
        Some(u64::from(daemon.0.id())),
        "{status}"
    );
    let cpu = &status["machine"]["cpu"];
    assert!(cpu["threads"].as_u64().is_some_and(|n| n > 0), "{status}");
    assert!(
        cpu["capacity"].as_f64().is_some_and(|c| c > 0.0),
        "{status}"
    );
    let memory = &status["machine"]["memory"]["total_mib"];
    assert!(memory.as_u64().is_some_and(|m| m > 0), "{status}");
    eprintln!("macOS machine: {}", status["machine"]);
    let _ = std::fs::remove_file(&db);
}
