//! `taskslash cancel`, and `taskslash run --no-wait` and `--timeout` giving up, through a real `taskslash daemon` and real `taskslash run`s, on whichever launch
//! path the daemon chose (`scope` with a systemd user session, `plain` without). The fake machine
//! keeps admission off this machine's real pressure and use; a second never-seen job always waits behind the first.

use serde_json::Value;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod common;
#[path = "common/session.rs"]
mod session;

const BIN: &str = env!("CARGO_BIN_EXE_taskslash");

/// A daemon on a socket and database in a directory of its own; killed and removed on drop.
struct Daemon {
    dir: PathBuf,
    child: Child,
}

impl Daemon {
    fn command(dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .env("TASKSLASH_SOCKET", dir.join("d.sock"))
            .env("TASKSLASH_DB", dir.join("runs.db"))
            .env("TASKSLASH_FAKE_MACHINE", dir.join("machine.json"))
            .stdin(Stdio::null());
        command
    }

    fn start(tag: &str) -> Self {
        Self::start_on(tag, None)
    }

    /// A daemon on the launch path `TASKSLASH_LAUNCH` names (`None`: whichever the machine has).
    fn start_on(tag: &str, launch: Option<&str>) -> Self {
        let dir = std::env::temp_dir().join(format!("tkc-{}-{tag}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        common::write_machine(&dir.join("machine.json"), 0.0);
        let log = fs::File::create(dir.join("daemon.log")).unwrap();
        let mut command = Self::command(&dir, &["daemon"]);
        match launch {
            Some(launch) => command.env("TASKSLASH_LAUNCH", launch),
            None => command.env_remove("TASKSLASH_LAUNCH"),
        };
        let mut child = command
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("the daemon starts");
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(dir.join("d.sock")).is_err() {
            if let Some(status) = child.try_wait().unwrap() {
                let log = fs::read_to_string(dir.join("daemon.log")).unwrap_or_default();
                panic!("the daemon exited early: {status}: {log}");
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not accept in 5 s"
            );
            thread::sleep(Duration::from_millis(20));
        }
        Self { dir, child }
    }

    /// Starts `taskslash run --name <name> -- sh -c <script>`.
    fn spawn(&self, name: &str, script: &str) -> Child {
        self.spawn_with(name, script, &[])
    }

    /// `spawn`, with `env` set on the client.
    fn spawn_with(&self, name: &str, script: &str, env: &[(&str, &Path)]) -> Child {
        self.spawn_flagged(name, &[], script, env)
    }

    /// `spawn_with`, with `flags` given to `run` before the command.
    fn spawn_flagged(
        &self,
        name: &str,
        flags: &[&str],
        script: &str,
        env: &[(&str, &Path)],
    ) -> Child {
        let mut args = vec!["run", "--name", name];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--", "sh", "-c", script]);
        Self::command(&self.dir, &args)
            .envs(env.iter().copied())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("taskslash run starts")
    }

    fn run(&self, args: &[&str]) -> Output {
        Self::command(&self.dir, args).output().unwrap()
    }

    fn status(&self) -> Value {
        let out = self.run(&["status", "--json"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Polls `status --json` every 50 ms until `found` returns something, for at most 5 s.
    fn wait_for<T>(&self, found: impl Fn(&Value) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let status = self.status();
            if let Some(value) = found(&status) {
                return value;
            }
            assert!(Instant::now() < deadline, "gave up waiting: {status}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// The number of the running job named `name`, once it runs.
    fn running(&self, name: &str) -> u64 {
        self.wait_for(|s| job_in(&s["jobs"], name))
    }

    /// The number of the waiting job named `name`, once it waits.
    fn waiting(&self, name: &str) -> u64 {
        self.wait_for(|s| job_in(&s["waiting"], name))
    }

    fn cancel(&self, job: u64, extra: &[&str]) -> (Option<i32>, String, String) {
        let number = job.to_string();
        let mut args = vec!["cancel", number.as_str()];
        args.extend_from_slice(extra);
        let out = self.run(&args);
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    /// The exit code the newest run of `key` was recorded with.
    fn recorded_exit(&self, key: &str) -> Value {
        let out = self.run(&["history", key, "--json"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let history: Value = serde_json::from_slice(&out.stdout).unwrap();
        history["runs"][0]["exit_code"].clone()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn job_in(list: &Value, name: &str) -> Option<u64> {
    list.as_array()?
        .iter()
        .find(|j| j["key"] == name)
        .and_then(|j| j["job"].as_u64())
}

/// Waits for `child` to end, for at most `secs`; its exit code and stderr.
fn ended(mut child: Child, secs: u64) -> (Option<i32>, String) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("the run did not end in {secs} s");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_cancelled_waiting_job_leaves_the_queue_and_its_client_exits_1() {
    let daemon = Daemon::start("waiting");
    let holder = daemon.spawn("holder", "sleep 600");
    let held = daemon.running("holder");
    let waiter = daemon.spawn("waiter", "echo ran");
    let job = daemon.waiting("waiter");

    let (code, stdout, stderr) = daemon.cancel(job, &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, format!("job {job} cancelled (was waiting)\n"));

    let (code, stderr) = ended(waiter, 5);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(
        stderr.ends_with(&format!("taskslash: job {job} cancelled while waiting\n")),
        "{stderr}"
    );
    let status = daemon.status();
    assert_eq!(status["waiting"], serde_json::json!([]), "{status}");
    let why = daemon.run(&["why", &job.to_string()]);
    assert!(
        String::from_utf8_lossy(&why.stdout).contains("ended without running"),
        "{why:?}"
    );

    // The holder is stopped the same way, so the test leaves nothing behind.
    let (code, _, stderr) = daemon.cancel(held, &["--grace", "0"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, _) = ended(holder, 5);
    assert_eq!(code, Some(137), "{}", daemon.log());
}

#[test]
fn a_cancelled_running_job_ends_143_and_is_recorded() {
    let daemon = Daemon::start("running");
    let run = daemon.spawn("demo", "sleep 600");
    let job = daemon.running("demo");

    let (code, stdout, stderr) = daemon.cancel(job, &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!(
            "job {job} cancelled (was running; SIGTERM sent, SIGKILL in 10s if it has not ended)\n"
        )
    );
    let (code, stderr) = ended(run, 5);
    assert_eq!(code, Some(143), "{stderr}\n{}", daemon.log());
    assert!(
        stderr.contains(&format!("taskslash: job {job} cancelled\n")),
        "{stderr}"
    );
    assert_eq!(daemon.recorded_exit("demo"), 143);

    // Ended now: a cancel says how, and where to look.
    let (code, _, stderr) = daemon.cancel(job, &[]);
    assert_eq!(code, Some(1));
    assert!(
        stderr.starts_with(&format!(
            "taskslash: job {job} is not waiting or running\n  job {job} ended: run "
        )),
        "{stderr}"
    );
    assert!(stderr.contains(", exit 143 "), "{stderr}");
    assert!(
        stderr.ends_with("\n  (taskslash status lists jobs)\n"),
        "{stderr}"
    );
}

#[test]
fn a_command_that_ignores_sigterm_is_killed_after_the_grace_and_a_second_cancel_says_so() {
    let daemon = Daemon::start("stubborn");
    let ready = daemon.dir.join("trapped");
    let script = format!(
        "trap '' TERM; touch {}; while :; do sleep 0.1; done",
        ready.display()
    );
    let run = daemon.spawn("stubborn", &script);
    let job = daemon.running("stubborn");
    // Cancelled only once the trap is set, or SIGTERM would end it first.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready.exists() {
        assert!(Instant::now() < deadline, "the trap was never set");
        thread::sleep(Duration::from_millis(20));
    }

    let started = Instant::now();
    let (code, stdout, stderr) = daemon.cancel(job, &["--grace", "1"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("SIGKILL in 1s"), "{stdout}");
    let (code, stdout, stderr) = daemon.cancel(job, &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!("job {job} is already being cancelled (it was running)\n")
    );

    let (code, stderr) = ended(run, 5);
    assert_eq!(code, Some(137), "{stderr}\n{}", daemon.log());
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "killed before its grace"
    );
    assert_eq!(daemon.recorded_exit("stubborn"), 137);
}

#[test]
fn sigusr1_from_outside_ends_the_client_as_its_default_action_does() {
    use std::os::unix::process::ExitStatusExt;
    let daemon = Daemon::start("usr1");
    let mut run = daemon.spawn("usr1", "exec sleep 30");
    daemon.running("usr1");
    let pid = libc::pid_t::try_from(run.id()).unwrap();
    // SAFETY: signals the client this test started.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGUSR1) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = run.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the client lived on after SIGUSR1"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.signal(), Some(libc::SIGUSR1), "{status:?}");
}

#[test]
fn cancelling_a_job_the_daemon_does_not_hold_exits_1() {
    let daemon = Daemon::start("unknown");
    let (code, stdout, stderr) = daemon.cancel(999, &[]);
    assert_eq!(code, Some(1));
    assert_eq!(stdout, "");
    assert_eq!(
        stderr,
        "taskslash: job 999 is not waiting or running\n  (taskslash status lists jobs)\n"
    );
}

/// The job number on the first waiting line in `stderr` (`taskslash: job <n> waiting ...`).
fn waiting_job(stderr: &str) -> u64 {
    stderr
        .lines()
        .find_map(|l| {
            l.strip_prefix("taskslash: job ")?
                .split_once(" waiting ")?
                .0
                .parse()
                .ok()
        })
        .unwrap_or_else(|| panic!("no waiting line: {stderr}"))
}

/// The reason on the first waiting line in `stderr`, without the never-run hint.
fn waiting_reason(stderr: &str) -> &str {
    let line = stderr.lines().next().unwrap_or_default();
    let reason = line.split_once("): ").map_or(line, |(_, reason)| reason);
    reason
        .split_once(" (never run before:")
        .map_or(reason, |(reason, _)| reason)
}

/// Polls the daemon's log until it says job `job` left the queue, for at most 5 s.
fn left_the_queue(daemon: &Daemon, job: u64) {
    let line = format!("job {job} left the queue");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !daemon.log().contains(&line) {
        assert!(Instant::now() < deadline, "no '{line}': {}", daemon.log());
        thread::sleep(Duration::from_millis(50));
    }
}

/// Stops the holder of a test, so it leaves nothing behind.
fn stop_holder(daemon: &Daemon, held: u64, holder: Child) {
    let (code, _, stderr) = daemon.cancel(held, &["--grace", "0"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, _) = ended(holder, 5);
    assert_eq!(code, Some(137), "{}", daemon.log());
}

#[test]
fn no_wait_behind_a_held_job_gives_up_with_75_and_leaves_the_queue() {
    let daemon = Daemon::start("no-wait-held");
    let holder = daemon.spawn("holder", "sleep 600");
    let held = daemon.running("holder");
    let ran = daemon.dir.join("ran");
    let script = format!("touch {}", ran.display());
    let waiter = daemon.spawn_flagged("waiter", &["--no-wait"], &script, &[]);

    let (code, stderr) = ended(waiter, 5);
    assert_eq!(code, Some(75), "{stderr}");
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 2, "{stderr}");
    let reason = waiting_reason(&stderr);
    assert_eq!(lines[1], format!("taskslash: gave up waiting: {reason}"));
    assert!(!ran.exists(), "the command ran");
    left_the_queue(&daemon, waiting_job(&stderr));
    assert_eq!(daemon.status()["waiting"], serde_json::json!([]));

    stop_holder(&daemon, held, holder);
}

#[test]
fn no_wait_on_an_idle_daemon_runs_the_command() {
    let daemon = Daemon::start("no-wait-free");
    let run = daemon.spawn_flagged("free", &["--no-wait"], "exit 3", &[]);
    let (code, stderr) = ended(run, 5);
    assert_eq!(code, Some(3), "{stderr}");
}

#[test]
fn timeout_behind_a_held_job_gives_up_with_75_after_its_seconds() {
    let daemon = Daemon::start("timeout-held");
    let holder = daemon.spawn("holder", "sleep 600");
    let held = daemon.running("holder");
    let ran = daemon.dir.join("ran");
    let script = format!("touch {}", ran.display());
    let started = Instant::now();
    let waiter = daemon.spawn_flagged("waiter", &["--timeout", "2"], &script, &[]);

    // Well under the daemon's 15 s between waiting lines: the client keeps its own deadline.
    let (code, stderr) = ended(waiter, 6);
    let took = started.elapsed();
    assert_eq!(code, Some(75), "{stderr}");
    assert!(took >= Duration::from_secs(2), "gave up after {took:?}");
    assert!(took < Duration::from_secs(5), "gave up after {took:?}");
    let reason = waiting_reason(&stderr);
    assert!(
        stderr.ends_with(&format!(
            "taskslash: gave up waiting after 2s: {reason}
"
        )),
        "{stderr}"
    );
    assert!(!ran.exists(), "the command ran");
    left_the_queue(&daemon, waiting_job(&stderr));

    stop_holder(&daemon, held, holder);
}

#[test]
fn timeout_admitted_before_its_deadline_runs_the_command() {
    let daemon = Daemon::start("timeout-admitted");
    let holder = daemon.spawn("holder", "sleep 600");
    let held = daemon.running("holder");
    let waiter = daemon.spawn_flagged("waiter", &["--timeout", "30"], "exit 3", &[]);
    daemon.waiting("waiter");

    stop_holder(&daemon, held, holder);
    let (code, stderr) = ended(waiter, 10);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(!stderr.contains("gave up"), "{stderr}");
}

#[test]
fn timeout_admitted_then_cancelled_after_its_deadline_still_ends_the_command() {
    let daemon = Daemon::start("timeout-cancel");
    let holder = daemon.spawn("holder", "sleep 600");
    let held = daemon.running("holder");
    let mut waiter = daemon.spawn_flagged("waiter", &["--timeout", "3"], "sleep 5; exit 3", &[]);
    daemon.waiting("waiter");

    // Freed well inside the 3 s, so the run starts with time left on the wait's read timeout.
    stop_holder(&daemon, held, holder);
    let job = daemon.running("waiter");
    let started = Instant::now();
    // Cancelled once the leftover time has run out: the run phase must still hear the daemon.
    let at = started + Duration::from_secs(4);
    while Instant::now() < at {
        assert!(
            waiter.try_wait().unwrap().is_none(),
            "the run ended before the cancel"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let (code, _, stderr) = daemon.cancel(job, &["--grace", "0"]);
    assert_eq!(code, Some(0), "{stderr}");

    let (code, stderr) = ended(waiter, 5);
    assert_eq!(code, Some(137), "{stderr}\n{}", daemon.log());
    assert!(!stderr.contains("could not report job"), "{stderr}");
}

#[test]
fn no_wait_with_a_timeout_or_a_zero_timeout_is_a_usage_error() {
    let daemon = Daemon::start("give-up-usage");
    for flags in [&["--no-wait", "--timeout", "1"][..], &["--timeout", "0"]] {
        let mut args = vec!["run"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--", "true"]);
        let out = daemon.run(&args);
        assert_eq!(out.status.code(), Some(2), "{flags:?}: {out:?}");
    }
}

/// Whether `pid` has ended: `kill(pid, 0)` finds no such process, or `ps` shows a zombie its
/// parent has yet to reap (`Z`), or one being reaped (`X`, Linux, for the moment between the two). Anything it cannot read panics, so it never calls a live process gone.
fn gone(pid: &str) -> bool {
    let number: libc::pid_t = pid.parse().unwrap_or_else(|_| panic!("not a pid: {pid}"));
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(number, 0) } != 0 {
        let error = std::io::Error::last_os_error();
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ESRCH),
            "kill -0 {pid}: {error}"
        );
        return true;
    }
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .unwrap_or_else(|e| panic!("could not run ps: {e}"));
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    // The process may end between kill and ps: then ps lists nothing, and kill must agree.
    if stat.is_empty() && !out.status.success() {
        // SAFETY: as above.
        let ended = unsafe { libc::kill(number, 0) } != 0;
        assert!(
            ended && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
            "ps found no {pid}, but it is still there"
        );
        return true;
    }
    assert!(
        stat.starts_with(|c: char| c.is_ascii_uppercase()),
        "ps -o stat= -p {pid} gave {stat:?}"
    );
    stat.starts_with(['Z', 'X'])
}

/// A `taskslash run` killed before its command ends: the daemon stops the command (the shell and
/// the `sleep` it started) and records the run with no exit code. On the scope path it also stops a
/// `sleep` that left the command's process group, which only the scope still holds. The test hook
/// holds the client for a second between forking the command and telling the daemon its pid, so a
/// command let run before then writes its pids, and is killed, inside that window.
fn a_run_whose_client_is_killed_has_its_command_stopped(launch: Option<&str>) {
    let daemon = Daemon::start_on(&format!("orphan-{}", launch.unwrap_or("default")), launch);
    let shell = daemon.dir.join("shell");
    let sleep = daemon.dir.join("sleep");
    let escaped = daemon.dir.join("escaped");
    // The escaped sleep writes its own pid once it has left the group, so a stop that comes as soon
    // as all three pids are known cannot catch it still in the group.
    let script = format!(
        "perl -MPOSIX -e 'setsid or die; exec @ARGV' -- sh -c 'echo $$ > {}; exec sleep 600' & sleep 600 & echo $! > {}; echo $$ > {}; wait",
        escaped.display(),
        sleep.display(),
        shell.display()
    );
    let forked = daemon.dir.join("forked");
    let mut run = daemon.spawn_with(
        "orphan",
        &script,
        &[("TASKSLASH_TEST_ANNOUNCE_PAUSE", &forked)],
    );
    daemon.running("orphan");
    let deadline = Instant::now() + Duration::from_secs(5);
    let pids = loop {
        let read = |path: &Path| fs::read_to_string(path).ok().map(|s| s.trim().to_owned());
        if let (Some(shell), Some(sleep), Some(escaped)) =
            (read(&shell), read(&sleep), read(&escaped))
            && !shell.is_empty()
            && !sleep.is_empty()
            && !escaped.is_empty()
        {
            break [shell, sleep, escaped];
        }
        assert!(Instant::now() < deadline, "the command never started");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(pids.iter().all(|pid| !gone(pid)), "{pids:?}");

    run.kill().unwrap();
    run.wait().unwrap();

    daemon.wait_for(|s| {
        s["jobs"]
            .as_array()
            .is_some_and(Vec::is_empty)
            .then_some(())
    });
    let [.., escaped] = &pids;
    if session::expected_launch(launch) == "plain" {
        // Out of the group, so out of reach without a scope: the test stops it.
        assert!(!gone(escaped), "the escaped sleep ended on the plain path");
        let _ = Command::new("kill").arg(escaped).status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(escaped) {
            assert!(Instant::now() < deadline, "the escaped sleep outlived kill");
            thread::sleep(Duration::from_millis(20));
        }
    }
    for pid in &pids {
        assert!(
            gone(pid),
            "process {pid} outlived its client\n{}",
            daemon.log()
        );
    }
    assert_eq!(daemon.recorded_exit("orphan"), Value::Null);
    assert!(
        daemon
            .log()
            .contains("its client went away; its command was stopped with SIGTERM"),
        "{}",
        daemon.log()
    );
}

#[test]
fn a_run_whose_client_is_killed_has_its_command_stopped_on_the_machines_path() {
    a_run_whose_client_is_killed_has_its_command_stopped(None);
}

#[test]
fn a_run_whose_client_is_killed_has_its_command_stopped_on_the_plain_path() {
    a_run_whose_client_is_killed_has_its_command_stopped(Some("plain"));
}
