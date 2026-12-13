//! Filter plugins (`TASKSLASH_FILTER`) on `taskslash run`, through a real daemon: what a filter
//! passes reaches the log and the caller, and a filter that fails lets nothing more through. The
//! filters are small scripts and the real redactor. `tests/moon.rs` has the `taskslash moon` ones.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

mod common;
#[path = "common/filter.rs"]
mod filter;
#[path = "common/pty.rs"]
mod pty;

const BIN: &str = env!("CARGO_BIN_EXE_taskslash");
const MARKER: &str = "[filter failed, output withheld]";

/// A daemon on a socket and database in a directory of its own, which the script filters are in
/// too; killed and removed on drop.
struct Daemon {
    dir: PathBuf,
    child: Child,
}

impl Daemon {
    fn start() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tkf-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        common::write_machine(&dir.join("machine.json"), 0.0);
        let child = Self::command(&dir, &["daemon"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the daemon starts");
        let daemon = Self { dir, child };
        wait_for("the daemon to accept", 5, || {
            UnixStream::connect(daemon.dir.join("d.sock")).ok()
        });
        daemon
    }

    fn command(dir: &PathBuf, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command
            .args(args)
            .current_dir(dir)
            .env("TASKSLASH_SOCKET", dir.join("d.sock"))
            .env("TASKSLASH_DB", dir.join("runs.db"))
            .env("TASKSLASH_FAKE_MACHINE", dir.join("machine.json"))
            .env_remove("TASKSLASH_FILTER")
            .env_remove("TASKSLASH_LOGS")
            .env_remove("TASKSLASH_CLASS")
            .stdin(Stdio::null());
        command
    }

    /// A daemon with the filter `x`, a `#!/bin/sh` script with `body`.
    fn with_filter(body: &str) -> Self {
        let daemon = Self::start();
        filter::script(&daemon.dir, "x", &format!("#!/bin/sh\n{body}"));
        daemon
    }

    /// `taskslash run --name job -- sh -c <script>` through the script filter `x`.
    fn job(&self, script: &str) -> Command {
        let args = ["run", "--name", "job", "--", "sh", "-c", script];
        let mut command = Self::command(&self.dir, &args);
        command
            .env("TASKSLASH_FILTER", "x")
            .env("PATH", filter::path(&self.dir))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// `job` through the redactor, which knows the secret `hunter2hunter2`.
    fn redacted(&self, script: &str) -> Command {
        let mut command = self.job(script);
        command
            .env("TASKSLASH_FILTER", "redact")
            .env("PATH", filter::path(filter::redactor()))
            .env("DB_PASSWORD", "hunter2hunter2");
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = Self::command(&self.dir, args).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"))
    }

    /// The exit code and the log of the newest run of `job`.
    fn recorded(&self) -> (Option<i64>, String) {
        let history = self.json(&["history", "job", "--json"]);
        let run = &history["runs"][0];
        let log = fs::read(run["log_path"].as_str().expect("a log path")).unwrap();
        (run["exit_code"].as_i64(), text(&log))
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Asks `found` every 20 ms until it returns something, for at most `secs`.
fn wait_for<T>(what: &str, secs: u64, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

/// The exit code of `run`, which has to end within `secs`; one that does not is killed.
fn ends_within(run: &mut Child, secs: u64) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(status) = run.try_wait().unwrap() {
            return status.code();
        }
        if Instant::now() >= deadline {
            run.kill().unwrap();
            run.wait().unwrap();
            panic!("the run was still going after {secs} s");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn signal(run: &Child, signal: libc::c_int) {
    // SAFETY: signals a child of ours that is not reaped yet.
    let sent = unsafe { libc::kill(run.id().try_into().unwrap(), signal) };
    assert_eq!(sent, 0);
}

/// Runs `command` with a pseudo-terminal as its stdout and stderr: its exit code and what the
/// terminal got.
fn on_terminal(mut command: Command) -> (Option<i32>, String) {
    let (master, slave) = pty::terminal();
    command.stdout(slave.try_clone().unwrap()).stderr(slave);
    let reading = thread::spawn(move || {
        let mut seen = Vec::new();
        // Ends with EIO once the other end is closed; what came before is kept.
        let _ = fs::File::from(master).read_to_end(&mut seen);
        text(&seen)
    });
    let status = command.status().unwrap();
    // It holds copies of the terminal, which would keep `reading` from ever ending.
    drop(command);
    (status.code(), reading.join().unwrap())
}

/// Runs `script` through the filter `x` of `daemon`, on pipes and then on a terminal, and checks
/// that the caller and the log both got exactly `expected` and the command's exit code stood.
fn both_ways(daemon: &Daemon, script: &str, code: i32, expected: &str) {
    let out = daemon.job(script).output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{out:?}");
    assert_eq!(
        (text(&out.stdout).as_str(), text(&out.stderr).as_str()),
        (expected, "")
    );
    assert_eq!(daemon.recorded(), (Some(code.into()), expected.to_owned()));

    let (ended, seen) = on_terminal(daemon.job(script));
    assert_eq!(ended, Some(code), "{seen:?}");
    // The caller's terminal adds a carriage return of its own.
    assert_eq!(seen.replace('\r', ""), expected);
    let logged = expected.replace('\n', "\r\n");
    assert_eq!(daemon.recorded(), (Some(code.into()), logged));
}

#[test]
fn cancel_ends_a_job_whose_filter_never_reads() {
    let daemon = Daemon::with_filter("exec sleep 600");
    let mut run = daemon.job("exec yes raw").spawn().unwrap();
    let job = wait_for("the job to run", 5, || {
        daemon.json(&["status", "--json"])["jobs"][0]["job"].as_u64()
    });
    let cancel = Daemon::command(&daemon.dir, &["cancel", &job.to_string()])
        .output()
        .unwrap();
    assert_eq!(cancel.status.code(), Some(0), "{cancel:?}");
    wait_for("the run to end", 20, || run.try_wait().unwrap());
    let Output { status, stdout, .. } = run.wait_with_output().unwrap();
    assert_eq!(status.code(), Some(143));
    assert_eq!(text(&stdout), format!("{MARKER}\n"));
    assert!(!daemon.recorded().1.contains("raw"));
}

// The script filters below leave a stream that gives nothing alone (`|| exit 0`), so only the
// command's stdout has a failed filter.

#[test]
fn a_filter_that_never_ends_is_killed_with_what_it_started() {
    let daemon = Daemon::with_filter(
        "read -r line || exit 0
echo \"$line\"
cat >/dev/null
sleep 600 &
echo $! > sleeper
wait",
    );
    both_ways(
        &daemon,
        "echo one; echo raw; exit 3",
        3,
        &format!("one\n{MARKER}\n"),
    );
    let sleeper = fs::read_to_string(daemon.dir.join("sleeper")).unwrap();
    wait_for("the filter's child to be gone", 5, || {
        filter::gone(&sleeper).then_some(())
    });
}

#[test]
fn a_filter_that_exits_0_early_lets_nothing_more_through() {
    let daemon = Daemon::with_filter("read -r line || exit 0\necho \"$line\"");
    // More than the pipes hold, so a command that was not read to its end would hang or get
    // SIGPIPE.
    let script = "echo one; head -c 500000 /dev/zero && exit 3";
    both_ways(&daemon, script, 3, &format!("one\n{MARKER}\n"));
}

#[test]
fn a_filter_that_exits_1_at_the_end_has_failed() {
    let daemon = Daemon::with_filter("read -r line || exit 0\necho \"$line\"\ncat\nexit 1");
    let expected = format!("one\ntwo\n{MARKER}\n");
    both_ways(&daemon, "echo one; printf two; exit 3", 3, &expected);
}

#[test]
fn one_failed_stream_leaves_the_other_filtered() {
    let daemon =
        Daemon::with_filter("read -r line\n[ \"$line\" = bad ] && exit 1\necho \"<$line>\"\ncat");
    let out = daemon
        .job("echo bad; echo raw; echo good >&2; echo more >&2")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(text(&out.stdout), format!("{MARKER}\n"));
    assert_eq!(text(&out.stderr), "<good>\nmore\n");
}

#[test]
fn a_slow_caller_is_not_the_filters_failure() {
    let daemon = Daemon::with_filter("exec cat");
    let run = daemon.job("head -c 200000 /dev/zero").spawn().unwrap();
    // Longer than a filter may hang. The command has ended and the caller's pipe is full.
    thread::sleep(Duration::from_secs(7));
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout == vec![0; 200_000], "{} bytes", out.stdout.len());
}

#[test]
fn a_caller_slow_to_take_the_marker_is_not_the_other_filters_failure() {
    let daemon = Daemon::with_filter(
        "read -r line; cat >/dev/null
[ \"$line\" = good ] || { sleep 1; exit 1; }
sleep 2; echo good",
    );
    let (mut reader, mut full) = std::io::pipe().unwrap();
    // As much as a pipe holds, so the marker has to wait.
    full.write_all(&vec![0; 65536]).unwrap();
    let mut command = daemon.job("echo bad; echo good >&2");
    let run = command.stdout(full).spawn().unwrap();
    // It holds a copy of the pipe, which would keep the read below from ever ending.
    drop(command);
    // Longer than a filter may hang, from the marker on.
    thread::sleep(Duration::from_secs(8));
    let mut seen = Vec::new();
    reader.read_to_end(&mut seen).unwrap();
    let out = run.wait_with_output().unwrap();
    assert_eq!(text(&seen[65536..]), format!("{MARKER}\n"));
    assert_eq!(text(&out.stderr), "good\n");
}

#[test]
fn a_missing_filter_is_a_usage_error_and_the_command_never_runs() {
    let daemon = Daemon::start();
    for args in [&["run", "--", "touch", "ran"][..], &["moon", "a:test"]] {
        let out = Daemon::command(&daemon.dir, args)
            .env("TASKSLASH_FILTER", "nope")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let err = text(&out.stderr);
        assert!(err.contains("no taskslash-filter-nope on PATH"), "{err}");
    }
    assert!(!daemon.dir.join("ran").exists());
    // Nothing was submitted.
    assert_eq!(daemon.json(&["history", "--json"]), serde_json::json!([]));
}

#[test]
fn a_filter_that_cannot_start_means_the_command_never_runs() {
    let daemon = Daemon::start();
    filter::script(&daemon.dir, "x", "#!/no/such/interpreter");
    let out = daemon.job("touch ran").output().unwrap();
    assert_eq!(out.status.code(), Some(127), "{out:?}");
    assert!(text(&out.stderr).contains("taskslash-filter-x"), "{out:?}");
    assert!(!daemon.dir.join("ran").exists());
    assert_eq!(daemon.recorded().0, Some(127));
}

#[test]
fn the_redactor_keeps_a_secret_from_the_log_and_the_caller() {
    let daemon = Daemon::start();
    let script = "echo \"a $DB_PASSWORD b\"; echo \"c $DB_PASSWORD d\" >&2";
    let out = daemon.redacted(script).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(text(&out.stdout), "a [redacted] b\n");
    assert_eq!(text(&out.stderr), "c [redacted] d\n");
    let mut log: Vec<String> = daemon.recorded().1.lines().map(str::to_owned).collect();
    log.sort();
    assert_eq!(log, ["a [redacted] b", "c [redacted] d"]);

    let (code, seen) = on_terminal(daemon.redacted(script));
    assert_eq!(code, Some(0), "{seen:?}");
    let expected = "a [redacted] b\nc [redacted] d\n";
    assert_eq!(seen.replace('\r', ""), expected);
    assert_eq!(daemon.recorded().1.replace('\r', ""), expected);
}

#[test]
fn a_caller_that_stops_reading_ends_the_command_by_sigpipe_with_no_marker() {
    let daemon = Daemon::start();
    let mut plain = daemon.redacted("exec yes");
    plain.env_remove("TASKSLASH_FILTER");
    for mut command in [plain, daemon.redacted("exec yes")] {
        let mut run = command.spawn().unwrap();
        let mut line = String::new();
        // Dropped after one line, as `| head -1` does.
        BufReader::new(run.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "y\n");
        let status = wait_for("the run to end", 20, || run.try_wait().unwrap());
        assert_eq!(status.code(), Some(128 + libc::SIGPIPE));
        assert!(!daemon.recorded().1.contains(MARKER));
    }
}

// Linux only: once the filter has failed, the client finds a caller that left by polling its stdout,
// and on macOS poll reports no POLLERR or POLLHUP for a pipe whose reader is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_caller_that_leaves_after_the_filter_failed_ends_the_command_as_with_no_filter() {
    let daemon = Daemon::with_filter("exit 0");
    let mut plain = daemon.job("exec yes");
    plain.env_remove("TASKSLASH_FILTER");
    for (mut command, first) in [(plain, "y"), (daemon.job("exec yes"), MARKER)] {
        let mut run = command.spawn().unwrap();
        let mut line = String::new();
        BufReader::new(run.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, format!("{first}\n"));
        let code = 128 + libc::SIGPIPE;
        assert_eq!(ends_within(&mut run, 5), Some(code));
        assert_eq!(daemon.recorded().0, Some(code.into()));
    }
}

#[test]
fn a_hung_filter_ends_with_its_killed_client() {
    let daemon = Daemon::start();
    filter::script(&daemon.dir, "x", filter::HANGS);
    let mut run = daemon
        .job("echo $$ >command; exec sleep 600")
        .spawn()
        .unwrap();
    let filters = filter::hanging(&daemon.dir);
    let command = wait_for("the command to run", 20, || {
        let pid = fs::read_to_string(daemon.dir.join("command")).ok()?;
        Some(pid.strip_suffix('\n')?.to_owned())
    });
    run.kill().unwrap();
    run.wait().unwrap();
    filter::assert_gone(filters, 5);
    // The daemon stops the command, so that has to be over before the daemon is dropped.
    filter::assert_gone(vec![command], 20);
}

/// A filter that prints without end once its input has ended, to a caller that reads all the time
/// but slower than the filter prints: `ask` (given the run and its job number) ends the run.
fn ends_an_endless_filter(ask: impl FnOnce(&Daemon, &Child, u64)) {
    let daemon = Daemon::with_filter(
        "read -r line || exit 0
cat >/dev/null
echo > over
exec yes more",
    );
    let mut run = daemon.job("echo one").spawn().unwrap();
    let mut stdout = run.stdout.take().unwrap();
    // About 3 MB/s, which bounds the log too.
    let reading = thread::spawn(move || {
        let mut buf = vec![0; 65536];
        while stdout.read(&mut buf).unwrap() > 0 {
            thread::sleep(Duration::from_millis(20));
        }
    });
    wait_for("the command to be over", 10, || {
        daemon.dir.join("over").exists().then_some(())
    });
    let jobs = || daemon.json(&["status", "--json"])["jobs"].clone();
    let job = jobs()[0]["job"].as_u64().expect("the job is listed");
    ask(&daemon, &run, job);
    assert_eq!(ends_within(&mut run, 10), Some(0));
    reading.join().unwrap();
    assert_eq!(jobs(), serde_json::json!([]));
    let (code, log) = daemon.recorded();
    assert_eq!(code, Some(0));
    assert!(log.ends_with(&format!("\n{MARKER}\n")));
}

#[test]
fn cancel_ends_a_filter_that_prints_without_end() {
    ends_an_endless_filter(|daemon, _, job| {
        let cancel = Daemon::command(&daemon.dir, &["cancel", &job.to_string()])
            .output()
            .unwrap();
        assert_eq!(cancel.status.code(), Some(0), "{cancel:?}");
    });
}

#[test]
fn sigint_ends_a_filter_that_prints_without_end() {
    ends_an_endless_filter(|_, run, _| signal(run, libc::SIGINT));
}

#[test]
fn sigterm_ends_a_filter_that_prints_without_end() {
    ends_an_endless_filter(|_, run, _| signal(run, libc::SIGTERM));
}

/// The shell in [`Typed`]: runs its arguments as its foreground job, in a process group of its own,
/// and exits with the job's code, 128+N when signal N killed or stopped it. Not `bash -c 'set -m'`:
/// the parent and the child both call setpgid there, and Apple's bash 3.2 can print `child setpgid
/// (N to N): Operation not permitted` onto the terminal. Here only the child does, before its exec.
const JOB_SHELL: &str = "
import os, signal, sys
pid = os.fork()
if pid == 0:
    os.setpgid(0, 0)
    signal.signal(signal.SIGTTOU, signal.SIG_IGN)
    os.tcsetpgrp(0, os.getpid())
    for s in (signal.SIGTTOU, signal.SIGPIPE, signal.SIGXFSZ):
        signal.signal(s, signal.SIG_DFL)
    os.execvp(sys.argv[1], sys.argv[1:])
_, status = os.waitpid(pid, os.WUNTRACED)
if os.WIFSTOPPED(status):
    sys.exit(128 + os.WSTOPSIG(status))
if os.WIFSIGNALED(status):
    sys.exit(128 + os.WTERMSIG(status))
sys.exit(os.WEXITSTATUS(status))
";

/// A run as a shell's foreground job on a terminal of its own, with the terminal on stdin.
struct Typed {
    shell: Child,
    keys: fs::File,
    modes: ([libc::tcflag_t; 4], [libc::cc_t; libc::NCCS]),
    screen: thread::JoinHandle<Vec<u8>>,
}

impl Typed {
    /// Starts `run`; `piped` sends its stdout elsewhere. A key that stops it ends the shell with 148.
    fn start(run: &Command, piped: bool) -> Self {
        let (master, slave) = pty::terminal();
        // Job control: a group with no parent beside it in its session cannot be stopped by a key.
        let mut command = Command::new("python3");
        command
            .args(["-c", JOB_SHELL])
            .arg(run.get_program())
            .args(run.get_args())
            .current_dir(run.get_current_dir().unwrap())
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        for (name, value) in run.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        if piped {
            command.stdout(Stdio::null());
        }
        // SAFETY: `own_terminal` only makes async-signal-safe calls.
        unsafe { command.pre_exec(pty::own_terminal) };
        let keys = fs::File::from(master);
        let modes = modes(&keys);
        let shell = command.spawn().unwrap();
        let mut reader = keys.try_clone().unwrap();
        let screen = thread::spawn(move || {
            let mut seen = Vec::new();
            // Ends with EIO once the other end is closed; what came before is kept.
            let _ = reader.read_to_end(&mut seen);
            seen
        });
        Self {
            shell,
            keys,
            modes,
            screen,
        }
    }

    /// Types `keys` once the filter of `daemon` has written `over`: the command has ended.
    fn type_after_the_command(&mut self, daemon: &Daemon, keys: &[u8]) {
        wait_for("the command to be over", 10, || {
            daemon.dir.join("over").exists().then_some(())
        });
        // The client takes a moment to see that too.
        thread::sleep(Duration::from_secs(1));
        self.keys.write_all(keys).unwrap();
    }

    /// Waits for the run to end with 0 and the terminal's modes as they were: what the terminal got.
    fn end(mut self) -> Vec<u8> {
        assert_eq!(ends_within(&mut self.shell, 20), Some(0));
        assert_eq!(modes(&self.keys), self.modes, "the terminal's modes");
        self.screen.join().unwrap()
    }
}

/// The modes and control characters of the terminal whose master is `master`.
fn modes(master: &fs::File) -> ([libc::tcflag_t; 4], [libc::cc_t; libc::NCCS]) {
    // SAFETY: tcgetattr writes one termios.
    let t = unsafe {
        let mut termios = std::mem::zeroed::<libc::termios>();
        assert_eq!(libc::tcgetattr(master.as_raw_fd(), &raw mut termios), 0);
        termios
    };
    ([t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag], t.c_cc)
}

#[test]
fn a_typed_ctrl_c_ends_a_filter_that_prints_without_end() {
    for piped in [false, true] {
        let daemon = Daemon::with_filter(
            "cat >/dev/null; echo >over; while :; do echo more; sleep 0.1; done",
        );
        let mut run = Typed::start(&daemon.job("echo one"), piped);
        run.type_after_the_command(&daemon, b"\x03");
        run.end();
        assert!(daemon.recorded().1.trim_end().ends_with(MARKER));
    }
}

#[test]
fn a_ctrl_z_or_ctrl_backslash_typed_while_the_filter_finishes_does_nothing() {
    for piped in [false, true] {
        // A filter that holds output prints only once both keys are typed: a fixed sleep would sit
        // inside `HUNG`. One that holds nothing prints at once, so no wait counts against its `HUNG`.
        let daemon = Daemon::with_filter(
            "cat >held.$$; echo >over; i=0; [ -s held.$$ ] && until [ -e typed ] || [ $((i += 1)) -gt 400 ]; do sleep 0.05; done; exec cat held.$$",
        );
        let mut run = Typed::start(&daemon.job("echo one"), piped);
        run.type_after_the_command(&daemon, b"\x1a");
        // Apart, so a stopped run is seen as one before the next key could kill it.
        thread::sleep(Duration::from_millis(500));
        run.keys.write_all(b"\x1c").unwrap();
        fs::write(daemon.dir.join("typed"), "").unwrap();
        let screen = run.end();
        if !piped {
            assert_eq!(text(&screen), "one\r\n");
        }
        assert_eq!(daemon.recorded().1.trim_end(), "one", "piped: {piped}");
    }
}

/// `screen` with each `\r\r\n` made `\r\n` on macOS, and as it is elsewhere. With ONLCR on, the macOS
/// kernel queues the `\r` of a `\n` and then finds the pty's output queue full; the write sleeps and
/// expands that `\n` again, so the reader gets `\r\r\n`. A plain Python pty running `seq 1 20000` with
/// a slow reader showed it in 200 of 200 runs on a loaded Mac, with no TaskSlash in the path.
fn kernel_crs_dropped(screen: Vec<u8>) -> Vec<u8> {
    if !cfg!(target_os = "macos") {
        return screen;
    }
    let mut out = Vec::with_capacity(screen.len());
    for &byte in &screen {
        if byte == b'\n' && out.ends_with(b"\r\r") {
            out.pop();
        }
        out.push(byte);
    }
    out
}

#[test]
fn a_terminal_gets_the_same_bytes_from_a_late_filter_as_with_none() {
    let daemon = Daemon::with_filter("cat >held.$$; sleep 1; exec cat held.$$");
    for script in ["stty raw; seq 1 20000", "seq 1 20000"] {
        let mut job = daemon.job(script);
        let late = kernel_crs_dropped(Typed::start(&job, false).end());
        let plain =
            kernel_crs_dropped(Typed::start(job.env_remove("TASKSLASH_FILTER"), false).end());
        assert!(plain.ends_with(b"20000\n") || plain.ends_with(b"20000\r\n"));
        let sizes = (late.len(), plain.len());
        let at = late
            .iter()
            .zip(&plain)
            .position(|(a, b)| a != b)
            .unwrap_or(late.len().min(plain.len()));
        let near = |s: &[u8]| {
            String::from_utf8_lossy(&s[at.saturating_sub(20)..(at + 20).min(s.len())]).into_owned()
        };
        assert!(
            late == plain,
            "{script}: late and plain bytes {sizes:?}, first differ at {at}: late {:?}, plain {:?}",
            near(&late),
            near(&plain)
        );
    }
}

#[test]
fn a_caller_that_stalls_after_a_sigint_is_not_the_filters_failure() {
    let daemon = Daemon::with_filter("cat >held.$$; echo >over; sleep 2; exec cat held.$$");
    let run = daemon.job("head -c 100000 /dev/zero").spawn().unwrap();
    wait_for("the command to be over", 10, || {
        daemon.dir.join("over").exists().then_some(())
    });
    signal(&run, libc::SIGINT);
    // The filter prints 2 s from here, more than the caller's pipe holds, and has 5 s in all.
    thread::sleep(Duration::from_secs(9));
    let out = run.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout == vec![0; 100_000], "{} bytes", out.stdout.len());
}
