//! The daemon on macOS with no socket set: it binds in the user's temporary directory, `status`
//! finds it there with no env either, and the real sampler reports the machine.
#![cfg(target_os = "macos")]

use serde_json::Value;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_taskslash");

/// A child, the daemon or a writer, killed on drop.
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
    // Ask Darwin independently of the test harness's socket and runtime overrides.
    let temp = Command::new("getconf")
        .arg("DARWIN_USER_TEMP_DIR")
        .output()
        .unwrap();
    assert!(temp.status.success(), "{temp:?}");
    let socket = Path::new(std::str::from_utf8(&temp.stdout).unwrap().trim_end())
        .join("taskslash/daemon.sock");
    let metadata = |path: &Path| fs::symlink_metadata(path).map(|m| (m.dev(), m.ino(), m.mode()));
    let identity = || (metadata(socket.parent().unwrap()), metadata(&socket));
    let initial = identity();
    let start = Instant::now();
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
    // Write directly so successful probes appear alongside inherited daemon stderr in CI.
    let pid = daemon.0.id();
    writeln!(
        io::stderr(),
        "daemon pid={pid} socket={socket:?} initial(parent,socket)[dev,ino,mode]={initial:?}"
    )
    .unwrap();
    let status: Value = loop {
        let before = identity();
        let out = taskslash(&["status", "--json"]).output().unwrap();
        let after = identity();
        let exit = daemon.0.try_wait().unwrap();
        writeln!(io::stderr(), "pid={pid} elapsed={:?} (parent,socket)={before:?} -> {after:?} daemon={exit:?} status={} stderr={}",
            start.elapsed(), out.status, String::from_utf8_lossy(&out.stderr)).unwrap();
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
    // CPU pressure is the load stand-in: the 1 and 5 minute loads over capacity.
    let load = &status["machine"]["load"];
    let capacity = cpu["capacity"].as_f64().unwrap();
    for (field, i) in [("some_avg10", 0), ("some_avg60", 1)] {
        let want = taskslash_core::sampler::load_pressure(load[i].as_f64().unwrap(), capacity);
        let got = cpu["pressure"][field].as_f64().unwrap();
        assert!(
            (got - want).abs() < 1e-9,
            "{field} {got} != {want}: {status}"
        );
    }
    let memory = &status["machine"]["memory"]["total_mib"];
    assert!(memory.as_u64().is_some_and(|m| m > 0), "{status}");
    eprintln!("macOS machine: {}", status["machine"]);
    let _ = fs::remove_file(&db);
}

/// A child that burns 1.5 s of CPU, as it counts it, then 32 MiB written by one long-lived writer
/// over more than 1 s, each MiB synced to disk, and the writer alive for a while after, so a
/// sample sees its total.
const BUSY_AND_WRITE: &str = r#"perl -e '1 while (times)[0] < 1.5'
exec perl -MIO::Handle -e 'open(my $f, ">", $ENV{OUT}) or exit 9; my $mib = "\0" x 1048576; for (1 .. 32) { print $f $mib; $f->flush; $f->sync; select(undef, undef, undef, 0.05) } select(undef, undef, undef, 0.6)'"#;

/// A `taskslash` with its own socket, database and a quiet fake machine, in `dir`.
fn scratch(dir: &Path, args: &[&str]) -> Command {
    let mut command = taskslash(args);
    command
        .env("TASKSLASH_SOCKET", dir.join("d.sock"))
        .env("TASKSLASH_DB", dir.join("runs.db"))
        .env("TASKSLASH_FAKE_MACHINE", dir.join("machine.json"))
        .current_dir(dir);
    command
}

fn json(command: &mut Command) -> Option<Value> {
    let out = command.output().unwrap();
    out.status
        .success()
        .then(|| serde_json::from_slice(&out.stdout).expect("JSON"))
}

#[test]
fn a_run_is_measured_by_its_process_group() {
    let dir = std::env::temp_dir().join(format!("tkmac-run-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    common::write_machine(&dir.join("machine.json"), 0.0);
    let log = fs::File::create(dir.join("daemon.log")).unwrap();
    let _daemon = Daemon(
        scratch(&dir, &["daemon"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("the daemon starts"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while json(&mut scratch(&dir, &["status", "--json"])).is_none() {
        assert!(Instant::now() < deadline, "no daemon in 10 s");
        thread::sleep(Duration::from_millis(50));
    }
    let said = fs::read_to_string(dir.join("daemon.log")).unwrap();
    assert!(
        said.contains("jobs are measured by process group, moon targets by process tree"),
        "{said}"
    );

    let run = |key: &str| {
        scratch(
            &dir,
            &["run", "--name", key, "--", "sh", "-c", BUSY_AND_WRITE],
        )
        .env("OUT", dir.join(format!("{key}.out")))
        .stdout(Stdio::null())
        .spawn()
        .expect("run starts")
    };
    let mut first = run("mac-measure");
    let deadline = Instant::now() + Duration::from_secs(20);
    let live = loop {
        let status = json(&mut scratch(&dir, &["status", "--json"])).unwrap();
        if let Some(job) = status["jobs"]
            .as_array()
            .and_then(|jobs| jobs.iter().find(|job| !job["cpu_threads"].is_null()))
        {
            break job.clone();
        }
        assert!(
            first.try_wait().unwrap().is_none(),
            "ended with no live reading: {status}"
        );
        assert!(Instant::now() < deadline, "no live reading: {status}");
        thread::sleep(Duration::from_millis(100));
    };
    eprintln!("live: {live}");
    assert!(first.wait().unwrap().success());

    let history = json(&mut scratch(&dir, &["history", "mac-measure", "--json"])).expect("history");
    let row = &history["runs"][0];
    eprintln!("run: {row}");
    assert!(
        row["cpu_usec"].as_u64().is_some_and(|c| c > 1_000_000),
        "{row}"
    );
    assert!(
        row["peak_mem_bytes"].as_u64().is_some_and(|m| m > 0),
        "{row}"
    );
    assert!(
        row["written_bytes"].as_u64().is_some_and(|w| w >= 32 << 20),
        "{row}"
    );

    assert!(run("mac-measure").wait().unwrap().success());
    let history = json(&mut scratch(&dir, &["history", "mac-measure", "--json"])).expect("history");
    eprintln!("estimate: {}", history["estimate"]);
    assert!(
        history["estimate"]["samples"]["measured"]
            .as_u64()
            .is_some_and(|n| n >= 1),
        "{history}"
    );
    let _ = fs::remove_dir_all(&dir);
}

/// One child that burns about 100 ms of CPU and appends the CPU it used, as it counts it, to `$OUT`.
const BURN: &str =
    r#"perl -e '1 while (times)[0] < 0.1; my @t = times; print $t[0] + $t[1], "\n"' >> "$OUT" &"#;

#[test]
fn a_runs_cpu_counts_the_short_children_its_leader_reaped() {
    let dir = std::env::temp_dir().join(format!("tkmac-cpu-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    common::write_machine(&dir.join("machine.json"), 0.0);
    let _daemon = Daemon(
        scratch(&dir, &["daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the daemon starts"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while json(&mut scratch(&dir, &["status", "--json"])).is_none() {
        assert!(Instant::now() < deadline, "no daemon in 10 s");
        thread::sleep(Duration::from_millis(50));
    }
    let out = dir.join("burn.out");
    let script = format!("{} wait", [BURN; 20].join(" "));
    let ran = scratch(
        &dir,
        &["run", "--name", "mac-cpu", "--", "sh", "-c", &script],
    )
    .env("OUT", &out)
    .stdout(Stdio::null())
    .status()
    .unwrap();
    assert!(ran.success());
    let printed = fs::read_to_string(&out).unwrap();
    let children: f64 = printed.lines().map(|l| l.parse::<f64>().unwrap()).sum();
    assert_eq!(printed.lines().count(), 20, "{printed}");
    let history = json(&mut scratch(&dir, &["history", "mac-cpu", "--json"])).expect("history");
    let row = &history["runs"][0];
    #[expect(clippy::cast_precision_loss, reason = "CPU microseconds fit an f64")]
    let recorded = row["cpu_usec"].as_u64().unwrap_or(0) as f64 / 1e6;
    let ratio = recorded / children;
    eprintln!("children printed {children:.3} s, recorded {recorded:.3} s, ratio {ratio:.3}");
    // The rusage at exit holds every child's CPU in full (about 1.03 with the shell's own); sampling
    // alone misses what ran after its last sample, about 0.89 to 0.97 here.
    assert!(
        ratio >= 0.99,
        "ratio {ratio:.3}, cpu_usec {}",
        row["cpu_usec"]
    );
    let _ = fs::remove_dir_all(&dir);
}

/// Writes 1 MiB at a time, each synced to disk, rewinding every 64 MiB, until it is killed.
const WRITER: &str = r#"open(my $f, "+>", $ENV{OUT}) or exit 9; my $mib = "x" x 1048576; while (1) { for (1 .. 64) { print $f $mib; $f->flush; $f->sync } seek($f, 0, 0) }"#;

#[test]
fn the_disks_show_with_their_write_rate() {
    let dir = std::env::temp_dir().join(format!("tkmac-disk-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let daemon = |args: &[&str]| {
        let mut command = taskslash(args);
        command
            .env("TASKSLASH_SOCKET", dir.join("d.sock"))
            .env("TASKSLASH_DB", dir.join("runs.db"));
        command
    };
    let _daemon = Daemon(
        daemon(&["daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the daemon starts"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = json(&mut daemon(&["status", "--json"])) {
            break status;
        }
        assert!(Instant::now() < deadline, "no daemon in 10 s");
        thread::sleep(Duration::from_millis(50));
    };
    let disks = status["machine"]["io"]["disks"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(!disks.is_empty(), "no disk: {status}");
    assert!(
        disks
            .iter()
            .all(|d| d["name"].as_str().is_some_and(|n| n.starts_with("disk"))),
        "not BSD names: {status}"
    );

    let writer = Daemon(
        Command::new("perl")
            .args(["-MIO::Handle", "-e", WRITER])
            .env("OUT", dir.join("written"))
            .spawn()
            .expect("the writer starts"),
    );
    // A loaded machine samples late, so poll for up to 10 s.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = json(&mut daemon(&["status", "--json"])).expect("status");
        let disks = &status["machine"]["io"]["disks"];
        let writing = disks.as_array().is_some_and(|d| {
            d.iter()
                .any(|d| d["write_mib_s"].as_f64().is_some_and(|w| w > 0.0))
        });
        if writing {
            eprintln!("disks while writing: {disks}");
            break;
        }
        assert!(Instant::now() < deadline, "no write rate in 10 s: {disks}");
        thread::sleep(Duration::from_millis(250));
    }
    drop(writer);
    let _ = fs::remove_dir_all(&dir);
}
