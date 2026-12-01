//! `taskslash web` against a real `taskslash daemon`: the token, the read-only rule, the event
//! stream and the log reads, each test with its own socket, database and fake machine.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

mod common;

const BIN: &str = env!("CARGO_BIN_EXE_taskslash");
const TOKEN: &str = "test-token-0123456789abcdef";

/// A directory of its own for a daemon's socket, database and fake machine; removed on drop. The
/// daemon itself is started with [`Dir::daemon`], so a test can run `web` without one.
struct Dir {
    dir: PathBuf,
    children: Vec<Child>,
}

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tkw-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        common::write_machine(&dir.join("machine.json"), 0.0);
        Self {
            dir,
            children: Vec::new(),
        }
    }

    /// A directory with a daemon answering on its socket.
    fn with_daemon() -> Self {
        let mut dir = Self::new();
        dir.daemon();
        dir
    }

    fn daemon(&mut self) {
        let log = fs::File::create(self.dir.join("daemon.log")).unwrap();
        let mut child = command(&self.dir, &["daemon"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("the daemon starts");
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(self.dir.join("d.sock")).is_err() {
            if let Some(status) = child.try_wait().unwrap() {
                let log = fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default();
                panic!("the daemon exited early: {status}: {log}");
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not accept in 5 s"
            );
            thread::sleep(Duration::from_millis(20));
        }
        self.children.push(child);
    }

    fn run(&self, args: &[&str]) -> Output {
        command(&self.dir, args).output().expect("the binary runs")
    }

    fn daemon_log(&self) -> String {
        fs::read_to_string(self.dir.join("daemon.log")).unwrap_or_default()
    }

    /// Starts `taskslash web --listen 127.0.0.1:0` with the test token and returns the address it
    /// printed.
    fn web(&mut self) -> String {
        let mut child = command(&self.dir, &["web", "--listen", "127.0.0.1:0"])
            .env("TASKSLASH_WEB_TOKEN", TOKEN)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("taskslash web starts");
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        self.children.push(child);
        let mut line = String::new();
        loop {
            line.clear();
            assert_ne!(
                stderr.read_line(&mut line).unwrap(),
                0,
                "web printed no address"
            );
            if let Some(url) = line.trim().strip_prefix("taskslash web: http://") {
                let (addr, token) = url.split_once("/?token=").expect("the URL holds the token");
                assert_eq!(token, TOKEN);
                // Drain the rest, so a write to stderr never blocks it.
                thread::spawn(move || std::io::copy(&mut stderr, &mut std::io::sink()));
                return addr.to_owned();
            }
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env("TASKSLASH_SOCKET", dir.join("d.sock"))
        .env("TASKSLASH_DB", dir.join("runs.db"))
        .env("TASKSLASH_FAKE_MACHINE", dir.join("machine.json"))
        .env_remove("TASKSLASH_WEB_LISTEN")
        .env_remove("TASKSLASH_WEB_TOKEN")
        .stdin(Stdio::null());
    command
}

/// An answer: its status code, its head and its body.
struct Answer {
    code: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Sends `request` as it is and reads the whole answer.
fn raw(addr: &str, request: &str) -> Answer {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut all = Vec::new();
    let _ = stream.read_to_end(&mut all);
    let split = all
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no head in {:?}", String::from_utf8_lossy(&all)));
    let head = String::from_utf8_lossy(&all[..split]).into_owned();
    let code = head.split(' ').nth(1).unwrap().parse().unwrap();
    Answer {
        code,
        head,
        body: all[split + 4..].to_vec(),
    }
}

fn get(addr: &str, target: &str) -> Answer {
    raw(
        addr,
        &format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
    )
}

/// `target` with the token added to its query.
fn with_token(target: &str) -> String {
    let join = if target.contains('?') { '&' } else { '?' };
    format!("{target}{join}token={TOKEN}")
}

/// Runs a job that prints `one` and `two` and returns its run id.
fn run_one_two(dir: &Dir) -> i64 {
    let out = dir.run(&["run", "--name", "two-lines", "--", "printf", "one\\ntwo\\n"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let out = dir.run(&["history", "two-lines", "--json"]);
    let history: Value = serde_json::from_slice(&out.stdout).unwrap();
    history
        .pointer("/runs/0/id")
        .and_then(Value::as_i64)
        .unwrap()
}

#[test]
fn without_the_token_every_route_is_401_with_no_body() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    for target in [
        "/",
        "/api/status",
        "/api/recent",
        "/api/events",
        "/api/log/job/1?from=0",
        "/api/log/run/1",
        "/nothing",
        "/?token=wrong-token-0123456789abcde",
    ] {
        let answer = get(&addr, target);
        assert_eq!(answer.code, 401, "{target}");
        assert!(answer.body.is_empty(), "{target}: {}", answer.text());
    }
    let cookie = raw(
        &addr,
        "GET /api/status HTTP/1.1\r\nCookie: taskslash_web=wrong\r\n\r\n",
    );
    assert_eq!(cookie.code, 401);
}

#[test]
fn the_page_sets_the_cookie_and_the_cookie_alone_lets_a_request_in() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    let page = get(&addr, &with_token("/"));
    assert_eq!(page.code, 200);
    assert!(page.text().contains("<title>TaskSlash</title>"));
    let cookie = page.header("Set-Cookie").expect("the page sets the cookie");
    assert_eq!(
        cookie,
        format!("taskslash_web={TOKEN}; HttpOnly; SameSite=Strict; Path=/")
    );
    let status = raw(
        &addr,
        &format!("GET /api/status HTTP/1.1\r\nCookie: a=b; taskslash_web={TOKEN}\r\n\r\n"),
    );
    assert_eq!(status.code, 200, "{}", status.text());
    let status: Value = serde_json::from_slice(&status.body).unwrap();
    assert_eq!(status.pointer("/type"), Some(&Value::from("status")));
    assert!(status.pointer("/machine/cpu/threads").is_some(), "{status}");
}

#[test]
fn a_post_is_405() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    let answer = raw(
        &addr,
        &format!(
            "POST {} HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
            with_token("/api/status")
        ),
    );
    assert_eq!(answer.code, 405);
    assert_eq!(answer.header("Allow"), Some("GET"));
}

#[test]
fn a_request_head_over_8_kib_is_431() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    let answer = raw(
        &addr,
        &format!(
            "GET {} HTTP/1.1\r\nX-Big: {}\r\n\r\n",
            with_token("/"),
            "a".repeat(9000)
        ),
    );
    assert_eq!(answer.code, 431);
}

#[test]
fn recent_lists_the_finished_runs() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    let run = run_one_two(&dir);
    let answer = get(&addr, &with_token("/api/recent"));
    assert_eq!(answer.code, 200);
    let recent: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(
        recent.pointer("/runs/0/id"),
        Some(&Value::from(run)),
        "{recent}"
    );
    assert_eq!(
        recent.pointer("/runs/0/key"),
        Some(&Value::from("two-lines"))
    );
}

#[test]
fn events_delivers_the_daemons_events_as_server_sent_events() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    let mut stream = TcpStream::connect(&addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "GET {} HTTP/1.1\r\n\r\n", with_token("/api/events")).unwrap();
    let mut reader = BufReader::new(stream);
    let mut lines = Vec::new();
    let mut next = || {
        let mut line = String::new();
        reader.read_line(&mut line).expect("a line within 10 s");
        assert!(!line.is_empty(), "the stream ended: {lines:?}");
        lines.push(line.clone());
        line
    };
    assert!(next().starts_with("HTTP/1.1 200"));
    while !next().starts_with("Content-Type: text/event-stream") {}
    while next() != "event: subscribed\n" {}

    let out = dir.run(&["run", "--name", "sse", "--", "true"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let mut types = Vec::new();
    while types.len() < 3 {
        let line = next();
        // `event: subscribed` carries `data: {}`; every other data line is a daemon event.
        if let Some(data) = line.strip_prefix("data: ")
            && data.trim() != "{}"
        {
            let event: Value = serde_json::from_str(data.trim()).unwrap();
            assert_eq!(
                event.pointer("/type"),
                Some(&Value::from("event")),
                "{event}"
            );
            let kind = event.pointer("/event/type").and_then(Value::as_str);
            types.push(kind.unwrap().to_owned());
        }
    }
    assert_eq!(
        types,
        ["queued", "started", "finished"],
        "{}",
        dir.daemon_log()
    );
}

#[test]
fn a_log_reads_from_an_offset_and_a_later_offset_gives_only_what_came_after() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    let run = run_one_two(&dir);
    for route in [format!("/api/log/run/{run}"), "/api/log/job/1".to_owned()] {
        let all = get(&addr, &with_token(&format!("{route}?from=0")));
        assert_eq!(all.code, 200, "{route}: {}", all.text());
        assert_eq!(all.text(), "one\ntwo\n", "{route}");
        assert_eq!(all.header("X-Next-Offset"), Some("8"), "{route}");
        assert_eq!(all.header("X-Log-Reset"), None);

        let after = get(&addr, &with_token(&format!("{route}?from=4")));
        assert_eq!(after.text(), "two\n", "{route}");
        assert_eq!(after.header("X-Next-Offset"), Some("8"));

        let end = get(&addr, &with_token(&format!("{route}?from=8")));
        assert_eq!(end.text(), "");

        let past = get(&addr, &with_token(&format!("{route}?from=99")));
        assert_eq!(past.text(), "one\ntwo\n", "a from past the end starts over");
        assert_eq!(past.header("X-Log-Reset"), Some("1"));

        let tail = get(&addr, &with_token(&route));
        assert_eq!(tail.text(), "one\ntwo\n", "no from: the tail");
    }
}

#[test]
fn a_waiting_job_has_no_log_yet_and_an_empty_body() {
    let mut dir = Dir::new();
    // CPU pressure over its gate holds every job in the queue.
    common::write_machine(&dir.dir.join("machine.json"), 90.0);
    dir.daemon();
    let addr = dir.web();
    let held = command(&dir.dir, &["run", "--name", "held", "--", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    dir.children.push(held);
    let deadline = Instant::now() + Duration::from_secs(5);
    let answer = loop {
        let answer = get(&addr, &with_token("/api/log/job/1?from=0"));
        if answer.code == 200 {
            break answer;
        }
        assert!(
            Instant::now() < deadline,
            "job 1 never queued: {}",
            answer.text()
        );
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(answer.header("X-Log-Missing"), Some("1"));
    assert_eq!(answer.header("X-Next-Offset"), Some("0"));
    assert_eq!(
        answer.text(),
        "",
        "an empty body, so the page keeps its placeholder"
    );
}

#[test]
fn an_unknown_job_or_run_is_404() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    for target in [
        "/api/log/job/999",
        "/api/log/run/999",
        "/api/log/job/x",
        "/api/log/job/..%2F..%2Fetc%2Fpasswd",
        "/api/nothing",
    ] {
        assert_eq!(get(&addr, &with_token(target)).code, 404, "{target}");
    }
}

#[test]
fn without_a_daemon_web_starts_and_status_is_503_until_one_answers() {
    let mut dir = Dir::new();
    let addr = dir.web();
    assert_eq!(get(&addr, &with_token("/")).code, 200);
    assert_eq!(get(&addr, &with_token("/api/status")).code, 503);
    assert_eq!(get(&addr, &with_token("/api/recent")).code, 503);
    dir.daemon();
    assert_eq!(get(&addr, &with_token("/api/status")).code, 200);
}

#[test]
fn idle_sockets_without_the_token_cannot_keep_a_browser_out() {
    let mut dir = Dir::with_daemon();
    let addr = dir.web();
    // A page's event stream, open before the idle sockets come.
    let mut events = TcpStream::connect(&addr).unwrap();
    events
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(events, "GET {} HTTP/1.1\r\n\r\n", with_token("/api/events")).unwrap();
    let mut events = BufReader::new(events);
    let mut next = || {
        let mut line = String::new();
        events.read_line(&mut line).expect("a line within 20 s");
        assert!(!line.is_empty(), "the event stream ended");
        line
    };
    while next() != "event: subscribed\n" {}

    // Twice as many idle sockets as the old cap left room for: none sends a head.
    let mut idle: Vec<TcpStream> = (0..128)
        .map(|_| TcpStream::connect(&addr).unwrap())
        .collect();
    let page = get(&addr, &with_token("/"));
    assert_eq!(page.code, 200, "a browser still gets the page");
    let status = get(&addr, &with_token("/api/status"));
    assert_eq!(status.code, 200, "and its polls still answer");

    // The stream opened before them keeps its heartbeat (every 15 s).
    while next() != ": heartbeat\n" {}

    // Every idle socket was closed, by its head deadline or to make room, with no answer.
    for socket in &mut idle {
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut buf = [0u8; 64];
        assert_eq!(
            socket.read(&mut buf).unwrap(),
            0,
            "an idle socket is closed"
        );
    }
}

#[test]
fn past_64_idle_sockets_the_oldest_is_closed_at_once() {
    let mut dir = Dir::new();
    let addr = dir.web();
    // One more than the 64 that may wait without the token.
    let mut idle: Vec<TcpStream> = (0..65)
        .map(|_| TcpStream::connect(&addr).unwrap())
        .collect();
    let last = Instant::now();
    let oldest = &mut idle[0];
    oldest
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert_eq!(
        oldest.read(&mut [0u8; 64]).unwrap(),
        0,
        "the oldest is closed"
    );
    assert!(
        last.elapsed() < Duration::from_millis(1500),
        "closed to make room, not by its head deadline: {:?}",
        last.elapsed()
    );
}

#[test]
fn an_idle_socket_is_closed_after_about_3_s() {
    let mut dir = Dir::new();
    let addr = dir.web();
    let mut idle = TcpStream::connect(&addr).unwrap();
    let connected = Instant::now();
    idle.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
    assert_eq!(
        idle.read(&mut [0u8; 64]).unwrap(),
        0,
        "closed with no answer"
    );
    let after = connected.elapsed();
    assert!(
        after > Duration::from_secs(2) && after < Duration::from_secs(5),
        "closed after {after:?}"
    );
}

#[test]
fn a_missing_listen_address_exits_2() {
    let dir = Dir::new();
    let out = dir.run(&["web"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("--listen"), "{stderr}");
    let out = command(&dir.dir, &["web"])
        .env("TASKSLASH_WEB_LISTEN", "nowhere")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

#[test]
fn a_short_token_is_refused_with_2() {
    let dir = Dir::new();
    let out = command(&dir.dir, &["web", "--listen", "127.0.0.1:0"])
        .env("TASKSLASH_WEB_TOKEN", "short")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}
