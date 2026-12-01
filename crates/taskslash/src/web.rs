//! `taskslash web`: the job list, the machine and a job's live output in a browser, for a phone or
//! a tablet on the LAN. A client of the daemon like `top`: it asks the same `status`, `recent`,
//! `subscribe` and `log` questions over the socket, and the daemon does not know it is there.
//!
//! A small GET-only HTTP/1.1 server over [`TcpListener`], one thread per connection, one request
//! per connection. Every request carries the token, as `?token=` or as the cookie the page sets
//! on its first load; without it the answer is 401 and nothing else. Nothing it serves writes.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use taskslash_core::Error;
use taskslash_core::protocol::{ClientMessage, DaemonMessage, LogSelect, receive, send};

/// The page, with its CSS and JS inline: no build step and nothing fetched from elsewhere.
const PAGE: &str = include_str!("web/index.html");
/// How many finished runs `/api/recent` returns: the same list `top` starts with.
const RECENT: usize = 50;
/// The most a request's head may be; a longer one gets 431.
const HEAD_MAX: usize = 8 * 1024;
/// How long a client has to send its whole request head, however slowly its bytes trickle in. The
/// head comes before the token is checked, so this is how long a stranger can hold a place; a
/// browser sends its head at once.
const HEAD_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a refused request's unread body is drained after the answer, and the most drained.
const LINGER: Duration = Duration::from_secs(2);
const LINGER_MAX: u64 = 16 * 1024 * 1024;
/// How long one write to a client may block before the client is given up on.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// The most connections that have not shown the token yet; past it the oldest of them is closed to
/// make room, so idle sockets cannot keep a browser out.
const PENDING_MAX: usize = 64;
/// The most connections served at once after their token checked; past it a new one is closed
/// with no answer.
const CONNECTIONS_MAX: usize = 128;
/// A comment line on the event stream this often, so a proxy or a phone does not close it.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// How long the event stream waits before it subscribes again when the daemon is gone.
const RESUBSCRIBE: Duration = Duration::from_secs(1);
/// The most one `/api/log` answer carries; the page catches up over several polls.
const LOG_CHUNK: u64 = 1024 * 1024;
/// Where a log opens when the page asks without `from`: this far from its end, as `top` does.
const LOG_TAIL: u64 = 64 * 1024;
/// The cookie that carries the token after the first load.
const COOKIE: &str = "taskslash_web";
/// The shortest `TASKSLASH_WEB_TOKEN` taken.
const TOKEN_MIN: usize = 16;

/// Serves the web view on `listen` (`--listen`, else `TASKSLASH_WEB_LISTEN`) until killed. A
/// usage error (exit 2) when there is no address or it is not one, or when `TASKSLASH_WEB_TOKEN`
/// is not a token; an `Err` (exit 1) when it cannot listen.
pub fn run(socket: &Path, listen: Option<String>) -> Result<i32, Error> {
    let listen = listen
        .or_else(|| std::env::var("TASKSLASH_WEB_LISTEN").ok())
        .filter(|l| !l.trim().is_empty())
        .ok_or_else(|| {
            Error::usage(
                "web needs an address to listen on: --listen <host:port> or TASKSLASH_WEB_LISTEN",
            )
        })?;
    let addrs: Vec<SocketAddr> = listen
        .to_socket_addrs()
        .map_err(|e| Error::usage(format!("--listen {listen}: {e}")))?
        .collect();
    let token = token()?;
    let listener = TcpListener::bind(addrs.as_slice())
        .map_err(|e| Error::new(format!("cannot listen on {listen}: {e}")))?;
    let bound = listener
        .local_addr()
        .map_err(|e| Error::new(format!("cannot read the address listened on: {e}")))?;
    if let Err(e) = taskslash_core::status(socket) {
        eprintln!("taskslash web: {e}; the page says so until the daemon answers");
    }
    // The one line that holds the token.
    eprintln!("taskslash web: http://{bound}/?token={token}");
    let server = Arc::new(Server {
        socket: socket.to_owned(),
        token,
        pending: Arc::default(),
        open: AtomicUsize::new(0),
        spawn: spawn_thread,
    });
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        start(&server, stream, server.spawn);
    }
    Ok(0)
}

/// Runs `job` on a new thread; an `Err` when none can be made.
fn spawn_thread(job: Box<dyn FnOnce() + Send>) -> io::Result<()> {
    thread::Builder::new().spawn(job).map(drop)
}

/// Serves `stream` on a thread from `spawn`, holding a pending place until its token checks. When
/// no thread can be made the job is dropped, and with it the stream and its place: the connection
/// closes and the place comes back, and the server goes on.
fn start(
    server: &Arc<Server>,
    stream: TcpStream,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<()>,
) {
    let Ok(waiting) = Pending::admit(&server.pending, &stream) else {
        return;
    };
    let server = Arc::clone(server);
    let _ = spawn(Box::new(move || {
        let _ = server.serve(stream, waiting);
    }));
}

/// The connections that have not shown the token yet, oldest first, each with a handle to close it.
#[derive(Debug, Default)]
struct Pending(Mutex<(u64, VecDeque<(u64, TcpStream)>)>);

impl Pending {
    fn lock(&self) -> MutexGuard<'_, (u64, VecDeque<(u64, TcpStream)>)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds `stream`, first closing the oldest pending connections while [`PENDING_MAX`] wait.
    fn admit(pending: &Arc<Self>, stream: &TcpStream) -> io::Result<Waiting> {
        let handle = stream.try_clone()?;
        let mut inner = pending.lock();
        while inner.1.len() >= PENDING_MAX {
            if let Some((_, oldest)) = inner.1.pop_front() {
                let _ = oldest.shutdown(Shutdown::Both);
            }
        }
        inner.0 += 1;
        let id = inner.0;
        inner.1.push_back((id, handle));
        Ok(Waiting {
            pending: Arc::clone(pending),
            id,
        })
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().1.len()
    }
}

/// A connection's place in [`Pending`], given back when it leaves or is dropped.
#[derive(Debug)]
struct Waiting {
    pending: Arc<Pending>,
    id: u64,
}

impl Waiting {
    /// Gives the place back; false when the connection was already closed to make room.
    fn leave(&self) -> bool {
        let mut inner = self.pending.lock();
        let Some(at) = inner.1.iter().position(|(id, _)| *id == self.id) else {
            return false;
        };
        inner.1.remove(at);
        true
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.leave();
    }
}

/// One of the [`CONNECTIONS_MAX`] places, given back on drop.
struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(open: &'a AtomicUsize) -> Option<Self> {
        if open.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS_MAX {
            open.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Self(open))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `TASKSLASH_WEB_TOKEN` when set, else 32 random bytes from `/dev/urandom` as hex.
fn token() -> Result<String, Error> {
    if let Some(token) = std::env::var("TASKSLASH_WEB_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
    {
        if token.len() < TOKEN_MIN
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(Error::usage(format!(
                "TASKSLASH_WEB_TOKEN must be at least {TOKEN_MIN} letters, digits, - or _"
            )));
        }
        return Ok(token);
    }
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| Error::new(format!("cannot read /dev/urandom for a token: {e}")))?;
    Ok(bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

/// Whether `a` and `b` are equal, in time that depends only on their lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A request: its method, its path and its query, and the token it carries, if any.
#[derive(Debug, PartialEq)]
struct Request {
    method: String,
    path: String,
    query: Vec<(String, String)>,
    cookie_token: Option<String>,
}

impl Request {
    fn param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Why a request head was not read.
#[derive(Debug, PartialEq)]
enum Bad {
    /// Over [`HEAD_MAX`]: 431.
    TooLarge,
    /// Not HTTP: 400.
    Malformed,
    /// The client went away or was too slow: no answer.
    Gone,
}

/// A connection that stops reading at `until`: each read waits only for the time left, so a client
/// sending a byte at a time cannot hold the connection past [`HEAD_TIMEOUT`].
#[derive(Debug)]
struct Deadline {
    stream: TcpStream,
    until: Instant,
}

impl Read for Deadline {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

/// Answers a request that is not served, then reads away what the client still sends (a POST
/// body, the rest of a long head) for a moment: closing with unread bytes makes Linux send a
/// reset, and the client may then see "connection reset" in place of the answer.
fn refuse(stream: &mut TcpStream, answer: &Answer) -> io::Result<()> {
    write_answer(stream, answer)?;
    stream.shutdown(Shutdown::Write)?;
    let rest = Deadline {
        stream: stream.try_clone()?,
        until: Instant::now() + LINGER,
    };
    // The answer is out; a client that keeps sending past the linger is cut off, as before.
    let _ = io::copy(&mut rest.take(LINGER_MAX), &mut io::sink());
    Ok(())
}

/// Reads a request head from `reader`, at most [`HEAD_MAX`] bytes of it.
fn read_head(reader: &mut impl BufRead) -> Result<Request, Bad> {
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader
            .by_ref()
            .take((HEAD_MAX + 1 - head.len().min(HEAD_MAX)) as u64)
            .read_until(b'\n', &mut line)
            .map_err(|_| Bad::Gone)?;
        head.extend_from_slice(&line);
        if head.len() > HEAD_MAX {
            return Err(Bad::TooLarge);
        }
        if read == 0 {
            return Err(if head.is_empty() {
                Bad::Gone
            } else {
                Bad::Malformed
            });
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    parse_head(&String::from_utf8(head).map_err(|_| Bad::Malformed)?)
}

fn parse_head(head: &str) -> Result<Request, Bad> {
    let mut lines = head.lines();
    let mut first = lines.next().ok_or(Bad::Malformed)?.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (first.next(), first.next(), first.next(), first.next())
    else {
        return Err(Bad::Malformed);
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(Bad::Malformed);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_owned(), v.to_owned())
        })
        .collect();
    let cookie_token = lines
        .filter_map(|l| l.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"))
        .flat_map(|(_, value)| value.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(name, _)| *name == COOKIE)
        .map(|(_, value)| value.to_owned());
    Ok(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query,
        cookie_token,
    })
}

/// An answer with a body.
struct Answer {
    code: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn new(code: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            code,
            content_type,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    fn text(code: u16, body: &str) -> Self {
        Self::new(code, "text/plain; charset=utf-8", format!("{body}\n"))
    }

    fn json(code: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::new(code, "application/json", body)
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}

/// The head of every answer: no caching, no sniffing, no framing, no referrer (the first URL holds
/// the token), and a page that may fetch only from here.
fn head(code: u16, content_type: &str, extra: &[(&'static str, String)]) -> String {
    let mut head = format!(
        "HTTP/1.1 {code} {}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'unsafe-inline'; \
         style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'\r\nConnection: close\r\n",
        reason(code)
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head
}

fn write_answer(stream: &mut TcpStream, answer: &Answer) -> io::Result<()> {
    let mut out = head(answer.code, answer.content_type, &answer.headers);
    out.push_str(&format!("Content-Length: {}\r\n\r\n", answer.body.len()));
    stream.write_all(out.as_bytes())?;
    stream.write_all(&answer.body)?;
    stream.flush()
}

struct Server {
    socket: std::path::PathBuf,
    token: String,
    pending: Arc<Pending>,
    open: AtomicUsize,
    /// Starts a thread: [`spawn_thread`], or a failing one in a test.
    spawn: fn(Box<dyn FnOnce() + Send>) -> io::Result<()>,
}

impl Server {
    fn serve(&self, mut stream: TcpStream, waiting: Waiting) -> io::Result<()> {
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let head = Deadline {
            stream: stream.try_clone()?,
            until: Instant::now() + HEAD_TIMEOUT,
        };
        let request = match read_head(&mut BufReader::new(head)) {
            Ok(request) => request,
            Err(Bad::Gone) => return Ok(()),
            Err(Bad::TooLarge) => {
                return refuse(&mut stream, &Answer::text(431, "request head too large"));
            }
            Err(Bad::Malformed) => {
                return refuse(&mut stream, &Answer::text(400, "bad request"));
            }
        };
        self.after_head(&request, stream, waiting)
    }

    /// Serves `request`, whose head was read from `stream`: the token, the pending place and a
    /// served place, then the answer.
    fn after_head(
        &self,
        request: &Request,
        mut stream: TcpStream,
        waiting: Waiting,
    ) -> io::Result<()> {
        let from_query = request.param("token");
        let allowed = [from_query, request.cookie_token.as_deref()]
            .into_iter()
            .flatten()
            .any(|t| same(t.as_bytes(), self.token.as_bytes()));
        if !allowed {
            return refuse(&mut stream, &Answer::new(401, "text/plain", ""));
        }
        // Closed to make room while its head was read, or no room among the served: no answer.
        if !waiting.leave() {
            return Ok(());
        }
        let Some(_slot) = Slot::take(&self.open) else {
            return Ok(());
        };
        if request.method != "GET" {
            return refuse(
                &mut stream,
                &Answer::text(405, "read-only: GET only").header("Allow", "GET"),
            );
        }
        if request.path == "/api/events" {
            self.events(stream);
            return Ok(());
        }
        let mut answer = self.answer(request);
        if request.path == "/" && from_query.is_some() {
            answer = answer.header(
                "Set-Cookie",
                format!("{COOKIE}={}; HttpOnly; SameSite=Strict; Path=/", self.token),
            );
        }
        write_answer(&mut stream, &answer)
    }

    fn answer(&self, request: &Request) -> Answer {
        let path = request.path.as_str();
        match path {
            "/" => Answer::new(200, "text/html; charset=utf-8", PAGE),
            "/api/status" => match taskslash_core::status(&self.socket) {
                Ok(status) => Answer::json(200, taskslash_core::protocol::status_json(status)),
                Err(e) => unavailable(&e),
            },
            "/api/recent" => match taskslash_core::recent(&self.socket, RECENT) {
                Ok(runs) => {
                    let mut body = Vec::new();
                    let _ = send(&mut body, &DaemonMessage::Recent { runs });
                    Answer::json(200, body)
                }
                Err(e) => unavailable(&e),
            },
            _ => {
                let select = if let Some(job) = path.strip_prefix("/api/log/job/") {
                    job.parse().ok().map(|job| LogSelect::Job { job })
                } else if let Some(run) = path.strip_prefix("/api/log/run/") {
                    run.parse().ok().map(|run| LogSelect::Run { run })
                } else {
                    None
                };
                match select {
                    Some(select) => self.log(&select, request.param("from")),
                    None => Answer::text(404, "not found"),
                }
            }
        }
    }

    /// The log `select` picks, from byte `from` (its last [`LOG_TAIL`] when not given), at most
    /// [`LOG_CHUNK`] of it. The path is the daemon's answer, never anything from the request.
    fn log(&self, select: &LogSelect, from: Option<&str>) -> Answer {
        let from = match from.map(str::parse::<u64>) {
            None => None,
            Some(Ok(from)) => Some(from),
            Some(Err(_)) => return Answer::text(400, "from is a byte offset"),
        };
        let found = match ask(
            &self.socket,
            &ClientMessage::Log {
                select: select.clone(),
            },
        ) {
            Ok(DaemonMessage::Log { found }) => found,
            Ok(other) => return Answer::text(500, &format!("unexpected reply {other:?}")),
            Err(e) => return unavailable(&e),
        };
        let Some(found) = found.filter(|f| !f.never_ran) else {
            return Answer::text(404, "no such job or run");
        };
        let Some(path) = found.log_path else {
            // A waiting job has no log yet; a run recorded before logs were kept never will.
            return Answer::new(200, "text/plain; charset=utf-8", "")
                .header("X-Next-Offset", "0")
                .header("X-Log-Missing", "1");
        };
        match read_log(Path::new(&path), from) {
            Ok(chunk) => {
                let mut answer = Answer::new(200, "text/plain; charset=utf-8", chunk.bytes)
                    .header("X-Next-Offset", chunk.next.to_string());
                if chunk.reset {
                    answer = answer.header("X-Log-Reset", "1");
                }
                answer
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Answer::text(404, "the log is gone: it expired, or was never written")
            }
            Err(e) => Answer::text(500, &format!("cannot read the log: {e}")),
        }
    }

    /// Server-Sent Events: one `data:` line per daemon event line, unchanged, `event: subscribed`
    /// each time the daemon answers a subscription (so the page asks again what it missed), and a
    /// comment every [`HEARTBEAT`]. When the daemon goes it subscribes again every
    /// [`RESUBSCRIBE`], until the browser goes.
    fn events(&self, stream: TcpStream) {
        let out = Arc::new(Mutex::new(stream));
        let gone = Arc::new(AtomicBool::new(false));
        // The daemon side of the current subscription, so the heartbeat can end it when the
        // browser goes while no event is coming.
        let daemon: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
        let head = head(200, "text/event-stream", &[]);
        emit(&out, &gone, format!("{head}\r\nretry: 1000\n\n").as_bytes());
        let beat = {
            let (out, gone, daemon) = (Arc::clone(&out), Arc::clone(&gone), Arc::clone(&daemon));
            (self.spawn)(Box::new(move || {
                let mut beat = Instant::now();
                while !gone.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(200));
                    if beat.elapsed() >= HEARTBEAT {
                        beat = Instant::now();
                        emit(&out, &gone, b": heartbeat\n\n");
                    }
                }
                if let Some(d) = daemon
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                {
                    let _ = d.shutdown(Shutdown::Both);
                }
            }))
        };
        // No thread for the heartbeat: end the stream now; the page reconnects on its own.
        if beat.is_err() {
            gone.store(true, Ordering::SeqCst);
        }
        while !gone.load(Ordering::SeqCst) {
            if let Ok(stream) = UnixStream::connect(&self.socket) {
                let reader = stream.try_clone().map(BufReader::new);
                *daemon.lock().unwrap_or_else(PoisonError::into_inner) = stream.try_clone().ok();
                if let Ok(mut reader) = reader
                    && send(&mut &stream, &ClientMessage::Subscribe).is_ok()
                    && matches!(
                        receive::<DaemonMessage>(&mut reader),
                        Ok(Some(DaemonMessage::Subscribed { .. }))
                    )
                {
                    emit(&out, &gone, b"event: subscribed\ndata: {}\n\n");
                    let mut line = String::new();
                    while !gone.load(Ordering::SeqCst) {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let data = format!("data: {}\n\n", line.trim_end());
                                emit(&out, &gone, data.as_bytes());
                            }
                        }
                    }
                    if !gone.load(Ordering::SeqCst) {
                        emit(&out, &gone, b"event: lost\ndata: {}\n\n");
                    }
                }
            }
            let waited = Instant::now();
            while !gone.load(Ordering::SeqCst) && waited.elapsed() < RESUBSCRIBE {
                thread::sleep(Duration::from_millis(100));
            }
        }
        if let Ok(out) = out.lock() {
            let _ = out.shutdown(Shutdown::Both);
        }
    }
}

/// Writes `bytes` to the browser; a failure marks it gone.
fn emit(out: &Mutex<TcpStream>, gone: &AtomicBool, bytes: &[u8]) {
    let mut stream = out.lock().unwrap_or_else(PoisonError::into_inner);
    if stream
        .write_all(bytes)
        .and_then(|()| stream.flush())
        .is_err()
    {
        gone.store(true, Ordering::SeqCst);
        let _ = stream.shutdown(Shutdown::Both);
    }
}

/// 503: the daemon does not answer, so the page says it is not running and tries again.
fn unavailable(e: &Error) -> Answer {
    Answer::text(503, &e.to_string())
}

/// One question to the daemon and its answer.
fn ask(socket: &Path, message: &ClientMessage) -> Result<DaemonMessage, Error> {
    let stream = UnixStream::connect(socket)
        .map_err(|e| Error::new(format!("no daemon at {} ({e})", socket.display())))?;
    let lost = |e: io::Error| Error::new(format!("lost the daemon: {e}"));
    send(&mut &stream, message).map_err(lost)?;
    match receive(&mut BufReader::new(&stream)).map_err(lost)? {
        Some(DaemonMessage::Error { message }) => {
            Err(Error::new(format!("the daemon refused: {message}")))
        }
        Some(reply) => Ok(reply),
        None => Err(Error::new("the daemon hung up")),
    }
}

/// A piece of a log: its bytes, the offset after them, and whether it starts over from 0 (the
/// `from` asked for was past the end, so the log was written anew).
#[derive(Debug)]
struct Chunk {
    bytes: Vec<u8>,
    next: u64,
    reset: bool,
}

/// Reads the log at `path` from `from`, at most [`LOG_CHUNK`]. With no `from`, its last
/// [`LOG_TAIL`], from the first whole line in it. A `from` past the end starts over at 0.
fn read_log(path: &Path, from: Option<u64>) -> io::Result<Chunk> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let (start, reset) = match from {
        Some(from) if from > len => (0, true),
        Some(from) => (from, false),
        None => (len.saturating_sub(LOG_TAIL), false),
    };
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(LOG_CHUNK).read_to_end(&mut bytes)?;
    let next = start + bytes.len() as u64;
    if from.is_none() && start > 0 {
        let line = bytes.iter().position(|&b| b == b'\n').map_or(0, |n| n + 1);
        bytes.drain(..line);
    }
    Ok(Chunk { bytes, next, reset })
}

#[cfg(test)]
mod tests {
    use super::{
        Bad, CONNECTIONS_MAX, LOG_TAIL, Pending, Server, parse_head, read_head, read_log, same,
        spawn_thread, start,
    };
    use std::fs;
    use std::io::{self, BufReader, Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    const TOKEN: &str = "tttttttttttttttt";

    /// A server with the test token, no daemon behind it, and `spawn` to start threads.
    fn server(spawn: fn(Box<dyn FnOnce() + Send>) -> io::Result<()>) -> Arc<Server> {
        Arc::new(Server {
            socket: "/nonexistent".into(),
            token: TOKEN.to_owned(),
            pending: Arc::default(),
            open: AtomicUsize::new(0),
            spawn,
        })
    }

    fn no_thread(_job: Box<dyn FnOnce() + Send>) -> io::Result<()> {
        Err(io::Error::other("no thread"))
    }

    /// Everything the peer of `client` sends until it closes.
    fn all(client: &mut TcpStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        client
            .read_to_end(&mut bytes)
            .expect("the peer closes within 5 s");
        bytes
    }

    /// A connected pair: the client end and the server end.
    fn pair(listener: &TcpListener) -> (TcpStream, TcpStream) {
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (client, server)
    }

    /// Whether the peer of `client` closed the connection (it reads end of file).
    fn closed(client: &mut TcpStream) -> bool {
        matches!(client.read(&mut [0u8; 1]), Ok(0))
    }

    #[test]
    fn a_failed_spawn_closes_the_connection_and_gives_its_place_back() {
        let server = server(spawn_thread);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut client, stream) = pair(&listener);
        let mut ran = false;
        start(&server, stream, |_job| {
            ran = true;
            Err(io::Error::other("no thread"))
        });
        assert!(ran);
        assert_eq!(server.pending.len(), 0);
        assert!(closed(&mut client), "the peer reads end of file");
    }

    #[test]
    fn a_connection_closed_to_make_room_while_its_head_was_read_gets_no_answer() {
        let server = server(spawn_thread);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut client, stream) = pair(&listener);
        let waiting = Pending::admit(&server.pending, &stream).unwrap();
        // 64 newer connections push it out; written out, so a raised cap fails here too.
        let newer: Vec<_> = (0..64)
            .map(|_| {
                let (client, stream) = pair(&listener);
                (client, Pending::admit(&server.pending, &stream).unwrap())
            })
            .collect();
        assert_eq!(server.pending.len(), 64);
        // Its head, read before it was pushed out, is whole and carries the token.
        let request = parse_head(&format!("GET /?token={TOKEN} HTTP/1.1\r\n\r\n")).unwrap();
        server.after_head(&request, stream, waiting).unwrap();
        assert!(all(&mut client).is_empty(), "no answer, not even a head");
        drop(newer);
    }

    #[test]
    fn the_token_is_checked_before_a_served_place_is_taken() {
        let server = server(spawn_thread);
        server.open.store(CONNECTIONS_MAX, Ordering::SeqCst);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut client, stream) = pair(&listener);
        let waiting = Pending::admit(&server.pending, &stream).unwrap();
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        server.serve(stream, waiting).unwrap();
        let answer = String::from_utf8(all(&mut client)).unwrap();
        assert!(answer.starts_with("HTTP/1.1 401 "), "{answer:?}");
    }

    #[test]
    fn no_thread_for_the_heartbeat_ends_the_event_stream() {
        let server = server(no_thread);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let (mut client, stream) = pair(&listener);
        let (done, ended) = mpsc::channel();
        let serving = Arc::clone(&server);
        std::thread::spawn(move || {
            serving.events(stream);
            let _ = done.send(());
        });
        ended
            .recv_timeout(Duration::from_secs(5))
            .expect("events returns");
        let answer = String::from_utf8(all(&mut client)).unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 200 ") && answer.ends_with("\r\n\r\nretry: 1000\n\n"),
            "{answer:?}"
        );
    }

    #[test]
    fn a_head_gives_its_method_path_query_and_cookie_token() {
        let request = parse_head(
            "GET /api/log/run/3?from=10&token=abc HTTP/1.1\r\nHost: x\r\n\
             Cookie: a=1; taskslash_web=tok; b=2\r\n\r\n",
        )
        .unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/log/run/3");
        assert_eq!(request.param("from"), Some("10"));
        assert_eq!(request.param("token"), Some("abc"));
        assert_eq!(request.cookie_token.as_deref(), Some("tok"));
        assert_eq!(parse_head("GET\r\n\r\n"), Err(Bad::Malformed));
        assert_eq!(
            parse_head("GET http://x/ HTTP/1.1\r\n\r\n"),
            Err(Bad::Malformed)
        );
    }

    #[test]
    fn an_endless_line_is_too_large_and_an_empty_connection_is_gone() {
        let endless = "a".repeat(9000);
        assert_eq!(
            read_head(&mut BufReader::new(endless.as_bytes())),
            Err(Bad::TooLarge)
        );
        assert_eq!(read_head(&mut BufReader::new(&b""[..])), Err(Bad::Gone));
        assert!(read_head(&mut BufReader::new(&b"GET / HTTP/1.1\r\n\r\n"[..])).is_ok());
    }

    #[test]
    fn tokens_compare_whole() {
        assert!(same(b"abcd", b"abcd"));
        assert!(!same(b"abcd", b"abce"));
        assert!(!same(b"abc", b"abcd"));
    }

    #[test]
    fn a_log_opened_without_an_offset_starts_its_tail_at_a_whole_line() {
        let dir = std::env::temp_dir().join(format!("tkweb-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("job.log");
        let long = format!("{}\nlast\n", "x".repeat(usize::try_from(LOG_TAIL).unwrap()));
        fs::write(&path, &long).unwrap();
        let tail = read_log(&path, None).unwrap();
        assert_eq!(tail.bytes, b"last\n");
        assert_eq!(tail.next, long.len() as u64);
        fs::remove_dir_all(&dir).unwrap();
    }
}
