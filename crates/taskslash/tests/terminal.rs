//! `taskslash run` with its stdout piped, typed into an interactive bash on a pseudo-terminal: who has
//! the terminal, and what the keys do.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod common;
#[expect(dead_code, reason = "this file uses only `gone`")]
#[path = "common/filter.rs"]
mod filter;
#[path = "common/pty.rs"]
mod pty;

const BIN: &str = env!("CARGO_BIN_EXE_taskslash");
const PROMPT: &str = "ready> ";
/// A filter that is still starting when the command has ended.
const LATE: &str = "sleep 0.4; exec cat";

/// An interactive bash on a terminal of its own, beside a daemon in a directory of its own, where
/// `ts` is `taskslash run --name job --`. All of it is gone on drop.
struct Shell {
    dir: PathBuf,
    daemon: Child,
    bash: Child,
    keys: Option<fs::File>,
    screen: Arc<Mutex<Vec<u8>>>,
    /// How much of the screen `see` is past.
    seen: usize,
}

impl Shell {
    fn start() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tkt-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        common::write_machine(&dir.join("machine.json"), 0.0);
        let command = |program: &str| {
            let mut command = Command::new(program);
            command
                .current_dir(&dir)
                .env("TASKSLASH_SOCKET", dir.join("d.sock"))
                .env("TASKSLASH_DB", dir.join("runs.db"))
                .env("TASKSLASH_FAKE_MACHINE", dir.join("machine.json"))
                .env_remove("TASKSLASH_FILTER")
                .env_remove("TASKSLASH_LOGS")
                .env_remove("TASKSLASH_CLASS");
            command
        };
        let daemon = command(BIN)
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the daemon starts");
        let (master, slave) = pty::terminal();
        let mut bash = command("bash");
        bash.args(["--norc", "--noprofile", "-i"])
            .env("PS1", PROMPT)
            .env("TERM", "xterm")
            .env("INPUTRC", "/dev/null")
            .env("HISTFILE", "/dev/null")
            .env("LC_ALL", "C")
            .env("LINES", "24")
            .env("COLUMNS", "200")
            .env("BIN", BIN)
            .env_remove("PROMPT_COMMAND")
            .env_remove("LESS")
            .env_remove("LESSOPEN")
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: `own_terminal` only makes async-signal-safe calls.
        unsafe { bash.pre_exec(pty::own_terminal) };
        let spawned = bash.spawn().unwrap();
        // It holds copies of the terminal.
        drop(bash);
        let keys = fs::File::from(master);
        let mut reader = keys.try_clone().unwrap();
        let screen = Arc::new(Mutex::new(Vec::new()));
        let filling = Arc::downgrade(&screen);
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let Some(screen) = filling.upgrade() else {
                    return;
                };
                screen.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        let mut shell = Self {
            dir,
            daemon,
            bash: spawned,
            keys: Some(keys),
            screen,
            seen: 0,
        };
        shell.until("the daemon to accept", |s| {
            UnixStream::connect(s.dir.join("d.sock")).is_ok()
        });
        shell.see(PROMPT);
        shell.enter("ts() { \"$BIN\" run --name job -- \"$@\"; }");
        shell.see(PROMPT);
        shell
    }

    /// A shell whose runs go through the filter `x`, a shell script with `body`.
    fn with_filter(body: &str) -> Self {
        let mut shell = Self::start();
        let file = shell.dir.join("taskslash-filter-x");
        // A shell writes it, so no child another test forks holds it open for writing.
        let made = Command::new("sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\n%s\\n' \"$2\" >\"$1\" && chmod +x \"$1\"",
                "sh",
            ])
            .arg(&file)
            .arg(body)
            .status();
        assert!(made.unwrap().success());
        shell.enter("export TASKSLASH_FILTER=x PATH=\"$PWD:$PATH\"");
        shell.see(PROMPT);
        shell
    }

    fn press(&mut self, keys: &str) {
        self.keys
            .as_mut()
            .unwrap()
            .write_all(keys.as_bytes())
            .unwrap();
    }

    fn enter(&mut self, line: &str) {
        self.press(&format!("{line}\r"));
    }

    fn screen(&self) -> String {
        String::from_utf8_lossy(&self.screen.lock().unwrap()).into_owned()
    }

    /// Waits for `text` after what was seen before. A typed line is on the screen too, so the text
    /// to wait for must not be in it.
    fn see(&mut self, text: &str) {
        self.until(&format!("{text:?}"), |shell| {
            let screen = shell.screen.lock().unwrap();
            let found = screen[shell.seen..]
                .windows(text.len())
                .position(|w| w == text.as_bytes());
            drop(screen);
            if let Some(at) = found {
                shell.seen += at + text.len();
            }
            found.is_some()
        });
    }

    fn until(&mut self, what: &str, mut holds: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !holds(self) {
            assert!(
                Instant::now() < deadline,
                "gave up waiting for {what}; the screen: {:?}",
                self.screen()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// The shell is at its prompt, has the terminal and echoes what is typed.
    fn answers(&mut self) {
        self.enter("echo an$((40+2))swer");
        self.see("echo an$((40+2))swer");
        self.see("an42swer");
        self.see(PROMPT);
    }

    /// Ctrl-Z still stops a program of the shell's.
    fn stops_a_sleep(&mut self) {
        let file = self.dir.join("sleep");
        let _ = fs::remove_file(&file);
        self.enter("sh -c 'echo $$ >sleep; echo up$((1+1)); exec sleep 30'");
        self.see("up2");
        // The job can print before the shell gives it the terminal; a Ctrl-Z then goes to the shell.
        let pid = fs::read_to_string(&file).unwrap().trim().to_owned();
        self.until("the sleep to have the terminal", |_| {
            let groups = ps(&pid, "pgid=,tpgid=");
            groups.len() == 2 && groups[0] == groups[1]
        });
        self.press("\x1a");
        self.see("Stopped");
        self.see(PROMPT);
    }

    /// The pid the command wrote to the file `pid`.
    fn pid(&mut self) -> String {
        let file = self.dir.join("pid");
        let read = || fs::read_to_string(&file).unwrap_or_default();
        self.until("the command's pid", |_| read().ends_with('\n'));
        read().trim().to_owned()
    }

    /// The shell, the daemon and every process under either.
    /// Leaves out one already reaped: its pid may be another process's by now.
    fn tree(&mut self) -> Vec<libc::pid_t> {
        [&mut self.bash, &mut self.daemon]
            .into_iter()
            .filter_map(|child| matches!(child.try_wait(), Ok(None)).then(|| child.id()))
            .flat_map(|pid| taskslash_core::process_tree(pid.cast_signed()))
            .collect()
    }

    fn jobs(&self) -> serde_json::Value {
        let out = Command::new(BIN)
            .args(["status", "--json"])
            .env("TASKSLASH_SOCKET", self.dir.join("d.sock"))
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["jobs"].clone()
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        // Every process under the shell and the daemon, stopped first so none forks or is
        // reparented out of reach while the rest are found, then killed.
        let mut stopped = Vec::new();
        loop {
            let mut pids = self.tree();
            pids.retain(|pid| !stopped.contains(pid));
            if pids.is_empty() {
                break;
            }
            for &pid in &pids {
                // SAFETY: kill takes no pointer.
                unsafe { libc::kill(pid, libc::SIGSTOP) };
            }
            stopped.extend(pids);
        }
        for pid in stopped {
            // SAFETY: kill takes no pointer.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        // A double fork leaves the tree but stays in the shell's session, whose id is the shell's
        // pid. macOS pkill has no -s, so there every pid is asked for its session.
        #[cfg(target_os = "linux")]
        {
            let session = self.bash.id().to_string();
            let _ = Command::new("pkill")
                .args(["-KILL", "-s", &session])
                .status();
        }
        #[cfg(target_os = "macos")]
        for pid in in_session(self.bash.id().cast_signed()) {
            // SAFETY: kill takes no pointer.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = self.bash.wait();
        let _ = self.daemon.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Every process in session `session`, from `proc_listallpids` and `getsid`. Not
/// `proc_listpgrppids`: a double-forked process is in a group of its own.
#[cfg(target_os = "macos")]
fn in_session(session: libc::pid_t) -> Vec<libc::pid_t> {
    let mut pids: Vec<libc::pid_t> = vec![0; 1 << 16];
    let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap();
    // SAFETY: `pids` has room for `bytes` bytes; the call returns how many pids it wrote.
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(usize::try_from(n).unwrap_or(0));
    // SAFETY: getsid only reads; a process that is gone is -1.
    pids.retain(|&pid| pid > 0 && unsafe { libc::getsid(pid) } == session);
    pids
}

/// What `ps -o <columns>` says of process `pid`, one word per column.
fn ps(pid: &str, columns: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args(["-o", columns, "-p", pid])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Whether process `pid` is stopped. Panics when `ps` finds no such process, so a caller that
/// asserts the command goes on never passes on one that is gone.
fn stopped(pid: &str) -> bool {
    let stat = ps(pid, "stat=");
    let stat = stat
        .first()
        .unwrap_or_else(|| panic!("ps found no process {pid}"));
    stat.starts_with('T')
}

#[test]
#[should_panic(expected = "ps found no process")]
fn stopped_panics_for_a_process_that_is_gone() {
    let mut child = Command::new("true").spawn().unwrap();
    let pid = child.id().to_string();
    child.wait().unwrap();
    stopped(&pid);
}

#[test]
fn a_backgrounded_run_leaves_the_terminal_to_the_shell() {
    for mut shell in [Shell::start(), Shell::with_filter(LATE)] {
        shell.enter("ts sh -c 'echo $$ >pid; until [ -e go ]; do sleep 0.05; done; echo do$((1+1))ne' | cat");
        shell.pid();
        shell.press("\x1a");
        shell.see("Stopped");
        shell.see(PROMPT);
        shell.enter("bg");
        shell.see(PROMPT);
        shell.enter("touch go");
        shell.see("do2ne");
        shell.until("the run to end", |shell| {
            shell.jobs() == serde_json::json!([])
        });
        shell.answers();
    }
}

#[test]
fn bg_continues_a_command_that_only_stopped_in_part() {
    let mut shell = Shell::start();
    // As when Ctrl-Z comes between a shell's vfork and the exec: the child stops, its parent does not,
    // so the client is never told of a stop and is still running when the shell continues the job.
    shell.enter("mkfifo go; ts sh -c 'trap : TSTP; sh -c \"echo \\$\\$ >pid; read x <go\"; echo do$((1+1))ne' | cat");
    let pid = shell.pid();
    shell.press("\x1a");
    shell.see("Stopped");
    shell.see(PROMPT);
    shell.until("the child to stop", |_| stopped(&pid));
    shell.enter("bg");
    shell.see(PROMPT);
    shell.enter("echo >go");
    shell.see("do2ne");
    shell.until("the run to end", |shell| {
        shell.jobs() == serde_json::json!([])
    });
    shell.answers();
}

#[test]
fn a_pager_shows_the_first_page_and_q_gives_the_prompt() {
    for filter in [None, Some(LATE)] {
        for (command, line) in [
            ("seq 1 20000", "\n20"),
            ("seq 1 100", "\n20"),
            ("yes page", "page\r\npage"),
        ] {
            let mut shell = filter.map_or_else(Shell::start, Shell::with_filter);
            shell.enter(&format!("ts sh -c '{command}' | less"));
            shell.see(line);
            shell.press("q");
            shell.see(PROMPT);
            shell.answers();
            shell.stops_a_sleep();
        }
    }
}

#[test]
fn ctrl_z_in_a_pager_stops_the_run_before_and_after_the_command_ends() {
    // A command that never ends, and one that has ended with more than the pager's pipe holds (64 KiB)
    // still to show, but no more than the command's own pipe takes as well.
    for (filter, command) in [
        (None, "yes page"),
        (None, "yes page | head -c 100000; echo >over"),
        (Some("exec cat"), "yes page | head -c 100000; echo >over"),
    ] {
        let mut shell = filter.map_or_else(Shell::start, Shell::with_filter);
        shell.enter(&format!("ts sh -c '{command}' | less"));
        shell.see("page\r\npage");
        if command.contains("over") {
            shell.until("the command to end", |shell| {
                shell.dir.join("over").exists()
            });
            // The client takes a moment to see that too.
            thread::sleep(Duration::from_millis(300));
        }
        shell.press("\x1a");
        shell.see("Stopped");
        shell.see(PROMPT);
        shell.enter("fg");
        shell.see("page\r\npage");
        shell.press("q");
        shell.see(PROMPT);
        shell.answers();
    }
}

#[test]
fn a_command_that_reads_the_terminal_gets_it() {
    let mut shell = Shell::start();
    shell.enter("ts sh -c 'echo as$((1+1))k >&2; read x; echo \"got <$x>\"' | cat");
    shell.see("as2k");
    shell.enter("line");
    shell.see("got <line>");
    shell.see(PROMPT);
    shell.answers();
    shell.stops_a_sleep();
}

#[test]
fn a_command_of_a_nested_run_that_reads_the_terminal_gets_it() {
    let mut shell = Shell::start();
    // Two jobs that never ran before would wait for each other.
    shell.enter("ts true");
    shell.see(PROMPT);
    shell.enter("ts \"$BIN\" run -- sh -c 'echo as$((1+1))k >&2; read x; echo \"got <$x>\"' | cat");
    shell.see("as2k");
    shell.enter("line");
    shell.see("got <line>");
    shell.see(PROMPT);
    shell.answers();
}

#[test]
fn no_process_outlives_the_shell() {
    let mut shell = Shell::start();
    shell.enter("ts sh -c 'echo $$ >pid; exec sleep 300' & sleep 300 & sleep 300");
    shell.pid();
    // bash, the client, the command, two sleeps and the daemon.
    shell.until("every process to start", |shell| shell.tree().len() >= 6);
    let pids = shell.tree();
    drop(shell);
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: kill takes no pointer.
    let alive = |pid: &libc::pid_t| unsafe { libc::kill(*pid, 0) } == 0;
    while pids.iter().any(alive) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let left: Vec<_> = pids.iter().filter(|pid| alive(pid)).collect();
    assert!(left.is_empty(), "{left:?} outlived the shell");
}

#[test]
fn a_command_on_a_pseudo_terminal_does_not_inherit_a_terminal_request() {
    let mut shell = Shell::start();
    shell.enter(r#"TASKSLASH_TTY_REQUEST=SIGTTOU "$BIN" run -- sh -c 'echo "marker<${TASKSLASH_TTY_REQUEST+set}>"'"#);
    shell.see("marker<>");
    shell.see(PROMPT);
}

#[test]
fn a_key_for_a_pager_that_lost_the_terminal_does_not_stop_the_run() {
    pager_handoff(Shell::start(), r#""$BIN""#, "less");
}

#[cfg(target_os = "macos")]
#[test]
fn a_pager_started_before_the_client_is_resumed_before_the_shell_reports_exit() {
    // Let the right side start first. XNU can then report the client's exit
    // before the pager's continuation when the shell wakes from waitpid.
    let mut shell = Shell::start();
    // The job-control shell need not be the session leader.
    shell.enter("bash --norc --noprofile -i");
    shell.see(PROMPT);
    assert!(
        Command::new("mkfifo")
            .arg(shell.dir.join("barrier"))
            .status()
            .unwrap()
            .success()
    );
    pager_handoff(
        shell,
        r#"sh -c 'read ready <barrier; exec "$@"' sh "$BIN""#,
        "sh -c 'echo ready >barrier; exec less'",
    );
}

fn pager_handoff(mut shell: Shell, client: &str, pager: &str) {
    // Not `ts`: the shell that runs a function is in less's group, and would stop with it.
    let request = if cfg!(target_os = "macos") {
        r#"if [ "$TASKSLASH_TTY_REQUEST" = SIGTTOU ]; then kill -s TTOU "$$" && echo sent >requested; fi;"#
    } else {
        ""
    };
    shell.enter(&format!(
        "{client} run -- sh -c 'seq 1 100; until [ -e go ]; do sleep 0.05; done; {request} stty -echo </dev/tty; echo $? >asked; until [ -e end ]; do sleep 0.05; done' | {pager}"
    ));
    shell.see("\n20");
    fs::write(shell.dir.join("go"), "").unwrap();
    let asked = shell.dir.join("asked");
    shell.until("the first stty exit status", |_| {
        fs::read_to_string(&asked).is_ok_and(|status| !status.is_empty())
    });
    if cfg!(target_os = "macos") {
        assert_eq!(
            fs::read_to_string(shell.dir.join("requested")).unwrap(),
            "sent\n"
        );
    }
    assert_eq!(fs::read_to_string(asked).unwrap(), "0\n");
    // The read less was waiting in takes the first; its next one is from the background.
    for _ in 0..2 {
        shell.press(" ");
        thread::sleep(Duration::from_millis(300));
    }
    fs::write(shell.dir.join("end"), "").unwrap();
    shell.until("the run to end", |shell| {
        shell.jobs() == serde_json::json!([])
    });
    shell.press("q");
    shell.see(PROMPT);
    assert!(!shell.screen().contains("Stopped"), "{:?}", shell.screen());
}

#[test]
fn a_backgrounded_command_that_reads_the_terminal_gets_it_after_fg() {
    let mut shell = Shell::start();
    shell.enter("ts sh -c 'echo $$ >pid; read x; echo \"got <$x>\"' | cat &");
    let pid = shell.pid();
    shell.until("the command to stop", |_| stopped(&pid));
    shell.answers();
    shell.enter("fg");
    shell.until("the command to go on", |_| !stopped(&pid));
    shell.enter("line");
    shell.see("got <line>");
    shell.see(PROMPT);
    shell.answers();
}

/// Runs `command` (after `run --`) in the background of a live terminal, in a group whose parent has
/// exited, so nothing can bring it to the foreground. It must end with `code` and leave no job, and
/// its stderr must be the one line that says why.
fn an_orphan_ends_with(code: &str, command: &str) {
    let mut shell = Shell::start();
    // Two jobs that never ran before would wait for each other.
    shell.enter("ts true");
    shell.see(PROMPT);
    // The command asks for the terminal once the shell has it back.
    shell.enter(&format!(
        "( (\"$BIN\" run --name job -- {command}; echo $? >code) </dev/tty >out 2>err & )"
    ));
    shell.pid();
    shell.answers();
    fs::write(shell.dir.join("go"), "").unwrap();
    let read =
        |shell: &Shell, file: &str| fs::read_to_string(shell.dir.join(file)).unwrap_or_default();
    shell.until("the orphaned run to end", |shell| {
        read(shell, "code").ends_with('\n')
    });
    assert_eq!(read(&shell, "code").trim(), code);
    assert_eq!(
        read(&shell, "err"),
        "taskslash: the command wanted the terminal, and nothing can bring this run to the foreground: hanging it up\n"
    );
    shell.until("no job to be left", |shell| {
        shell.jobs() == serde_json::json!([])
    });
    let pid = shell.pid();
    shell.until("the command to be gone", |_| filter::gone(&pid));
    shell.answers();
}

#[test]
fn an_orphaned_background_command_that_uses_the_terminal_is_hung_up() {
    for asks in ["read x", "stty -echo"] {
        an_orphan_ends_with(
            "129",
            &format!("sh -c 'echo $$ >pid; until [ -e go ]; do sleep 0.05; done; {asks}'"),
        );
    }
}

#[test]
fn an_orphaned_background_command_that_ignores_the_hangup_is_killed() {
    an_orphan_ends_with(
        "137",
        "sh -c 'trap \"\" HUP; echo $$ >pid; until [ -e go ]; do sleep 0.05; done; while :; do read x; done'",
    );
}

#[test]
fn an_orphaned_nested_run_whose_command_reads_the_terminal_is_hung_up() {
    an_orphan_ends_with(
        "129",
        "\"$BIN\" run -- sh -c 'echo $$ >pid; until [ -e go ]; do sleep 0.05; done; read x'",
    );
}

#[test]
fn an_orphaned_command_is_hung_up_when_nobody_reads_stderr() {
    let mut shell = Shell::start();
    shell.enter("mkfifo full; exec 3<>full; perl -MFcntl -e 'sysopen(my $f, \"full\", O_WRONLY | O_NONBLOCK) or die; 1 while syswrite($f, \"\\0\" x 4096)' 2>dd");
    shell.see(PROMPT);
    shell.enter("( (\"$BIN\" run -- sh -c 'echo $$ >pid; until [ -e go ]; do sleep 0.05; done; read x'; echo $? >code) </dev/tty >out 2>&3 & )");
    shell.pid();
    shell.answers();
    fs::write(shell.dir.join("go"), "").unwrap();
    let code = shell.dir.join("code");
    shell.until("the orphaned run to end", |_| {
        fs::read_to_string(&code).is_ok_and(|code| code == "129\n")
    });
}

#[test]
fn two_runs_of_the_foreground_job_that_read_the_terminal_each_get_it() {
    // The script's group is orphaned both ways: it leads the terminal's session.
    for start in ["exec sh both", "ts sh both"] {
        let mut shell = Shell::start();
        // Jobs that never ran before would wait for each other.
        shell.enter("ts true");
        shell.see(PROMPT);
        fs::write(
            shell.dir.join("both"),
            "reader() { \"$BIN\" run --name job -- sh -c 'echo $$ >pid; read x; echo \"got $x\"' </dev/tty >\"out$1\" 2>\"err$1\"; }
reader 1 &
until [ -e go ]; do sleep 0.05; done
reader 2 &
wait
",
        )
        .unwrap();
        let read = |shell: &Shell, file: &str| {
            fs::read_to_string(shell.dir.join(file)).unwrap_or_default()
        };
        shell.enter(start);
        let first = shell.pid();
        shell.until("the first to have the terminal", |_| {
            let fields = ps(&first, "stat=,pgid=,tpgid=");
            fields.len() == 3 && fields[0].starts_with('S') && fields[1] == fields[2]
        });
        fs::remove_file(shell.dir.join("pid")).unwrap();
        fs::write(shell.dir.join("go"), "").unwrap();
        let second = shell.pid();
        shell.until("the second to wait for it", |shell| {
            !read(shell, "err2").is_empty() || stopped(&second)
        });
        for (line, out) in [("one", "out1"), ("two", "out2")] {
            shell.enter(line);
            shell.until(out, |shell| read(shell, out) == format!("got {line}\n"));
        }
        assert_eq!(read(&shell, "err1") + &read(&shell, "err2"), "");
    }
}

/// A password prompt as sudo and ssh write it, under `before`.
#[cfg(not(target_os = "macos"))]
fn asks_for_a_password(before: &str) {
    let mut shell = Shell::start();
    fs::write(
        shell.dir.join("ask"),
        format!(
            "{before}
stty -echo </dev/tty
printf 'Password: ' >/dev/tty
read x </dev/tty
stty echo </dev/tty
echo \"got $x\" | tr a-z A-Z"
        ),
    )
    .unwrap();
    shell.enter("ts sh -c 'bash ask; exit' | cat");
    shell.see("Password: ");
    let from = shell.seen;
    shell.enter("hunter");
    shell.see("GOT HUNTER");
    shell.see(PROMPT);
    let screen = shell.screen()[from..].to_owned();
    assert!(
        !screen.contains("hunter") && !screen.contains("Stopped"),
        "{screen:?}"
    );
    shell.answers();
}

// Not on macOS: a background `tcsetattr` that SIGTTOU stopped fails with EINTR once continued, and
// stty does not retry it, so `stty -echo` leaves echo on (plain bash job control does the same).
#[cfg(not(target_os = "macos"))]
#[test]
fn a_password_prompt_is_shown_and_read_without_echo() {
    asks_for_a_password("");
}

// Not on macOS: a background `tcsetattr` that SIGTTOU stopped fails with EINTR once continued, and
// stty does not retry it, so `stty -echo` leaves echo on (plain bash job control does the same).
#[cfg(not(target_os = "macos"))]
#[test]
fn a_program_that_stops_itself_after_it_was_given_the_terminal_goes_on() {
    // sudo and ssh catch the signal and then stop themselves with it, which can come after the
    // terminal was handed over. Here it always does: bash runs the trap once stty has ended.
    asks_for_a_password("trap 'trap - TTOU; kill -TTOU $$' TTOU");
}

#[test]
fn ctrl_c_and_ctrl_backslash_end_a_command_that_never_reads_the_terminal() {
    for (key, code) in [("\x03", 130), ("\x1c", 131)] {
        let mut shell = Shell::start();
        shell.enter(
            "ulimit -c 0; ts sh -c 'echo $$ >pid; exec sleep 600' | (trap '' INT QUIT; cat)",
        );
        shell.pid();
        shell.press(key);
        // An interrupted pipeline takes the rest of its line with it.
        shell.see(PROMPT);
        shell.enter("\"$BIN\" history job --json | tr -d ' \\n' | grep -o 'exit_code\":[0-9]*'");
        shell.see(&format!("exit_code\":{code}"));
        shell.see(PROMPT);
        shell.answers();
    }
}

#[test]
fn ctrl_z_stops_the_command_and_fg_continues_it() {
    let mut shell = Shell::start();
    // Also with a stdin that is not the terminal.
    for stdin in ["", "</dev/null"] {
        let _ = fs::remove_file(shell.dir.join("pid"));
        shell.enter(&format!(
            "ts sh -c 'echo $$ >pid; exec sleep 600' {stdin} | cat"
        ));
        let pid = shell.pid();
        // macOS drops a SIGTSTP that comes while sh is still in its exec of sleep, so Ctrl-Z waits
        // until sleep runs.
        shell.until("the command to be sleep", |_| {
            ps(&pid, "comm=")
                .first()
                .is_some_and(|comm| comm.ends_with("sleep"))
        });
        for _ in 0..2 {
            shell.press("\x1a");
            shell.see("Stopped");
            shell.see(PROMPT);
            // The shell says so for its own part of the job: the client may still have to pass Ctrl-Z on.
            shell.until("the command to stop", |_| stopped(&pid));
            shell.enter("fg");
            shell.until("the command to go on", |_| !stopped(&pid));
        }
        shell.press("\x03");
        shell.see(PROMPT);
        shell.answers();
    }
}

#[test]
fn a_run_whose_terminal_closes_without_a_sighup_ends_with_its_command() {
    for to in ["| cat", ""] {
        let mut shell = Shell::start();
        shell.enter(&format!(
            "ts sh -c 'echo $$ >pid; until [ -e go ]; do sleep 0.05; done; echo end' {to} &"
        ));
        let pid = shell.pid();
        shell.see(PROMPT);
        // Killed, the shell hangs up the terminal and sends its background job nothing.
        shell.bash.kill().unwrap();
        shell.bash.wait().unwrap();
        shell.keys = None;
        thread::sleep(Duration::from_millis(500));
        assert!(!stopped(&pid), "the command goes on");
        assert_ne!(shell.jobs(), serde_json::json!([]));
        fs::write(shell.dir.join("go"), "").unwrap();
        shell.until("the run to end", |shell| {
            shell.jobs() == serde_json::json!([])
        });
        let session = shell.bash.id().to_string();
        shell.until("the client to exit", |_| {
            let left = Command::new("pgrep")
                .args(["-s", &session])
                .output()
                .unwrap();
            left.stdout.is_empty()
        });
    }
}
