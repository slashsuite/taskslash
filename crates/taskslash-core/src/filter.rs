//! Filter plugins: a program that rewrites a job's output before it reaches the log or the caller.
//!
//! `TASKSLASH_FILTER=<name>` runs `taskslash-filter-<name>`, one process per output stream of the
//! command, started before it. A filter reads raw bytes on stdin, writes what may be kept to
//! stdout until stdin ends, then exits 0. The raw bytes are only ever in memory and in pipes.
//!
//! Failure is closed: when a filter ends early, exits non-zero, or hangs or outlasts a stop once the
//! command has ended, [`MARKER`] takes the place of the rest of its stream, which is read and dropped.

use crate::Error;
use crate::capture::{DRAIN, Stop, clear_signal_mask, write_log};
use crate::plugin;
use std::env;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What stands in the log and the caller's stream for the output a failed filter did not pass.
const MARKER: &str = "[filter failed, output withheld]";
/// How long a filter may neither take input nor give output once the command has ended, and how long
/// it gets in all once a stop was asked for too.
const HUNG: Duration = Duration::from_secs(5);
/// The first wait for something no file descriptor tells (a filter's last read, its exit). It
/// doubles up to `DRAIN`.
const TICK: Duration = Duration::from_millis(1);

/// The filter the caller chose.
pub(crate) struct Filter {
    program: PathBuf,
}

impl Filter {
    /// The filter `TASKSLASH_FILTER` names, `None` when it is unset or empty. A usage error when
    /// there is no such program on `PATH`.
    pub(crate) fn from_env() -> Result<Option<Self>, Error> {
        let Some(name) = env::var_os("TASKSLASH_FILTER").filter(|name| !name.is_empty()) else {
            return Ok(None);
        };
        let mut plugin = OsString::from("filter-");
        plugin.push(&name);
        match plugin::find(&plugin, &env::var_os("PATH").unwrap_or_default()) {
            Some(program) => Ok(Some(Self { program })),
            None => Err(Error::usage(format!(
                "TASKSLASH_FILTER={}: no {}{} on PATH",
                name.display(),
                plugin::PREFIX,
                plugin.display()
            ))),
        }
    }

    /// Starts `count` processes of the filter, one per output stream of a command. On Linux each is
    /// killed when the calling thread ends, so call it on the thread that waits for the command;
    /// everywhere the daemon kills them when the client dies, once `Stop::filters` has their pids.
    pub(crate) fn start(&self, count: usize) -> io::Result<Vec<Running>> {
        (0..count)
            .map(|_| self.start_one())
            .collect::<io::Result<_>>()
            .map_err(|e| {
                let named = format!("its filter {} cannot start: {e}", self.program.display());
                io::Error::new(e.kind(), named)
            })
    }

    /// Its stderr is discarded (an error text could quote the raw output), and it leads a process
    /// group of its own, so a signal meant for the command never stops it before the last output.
    fn start_one(&self) -> io::Result<Running> {
        let mut command = Command::new(&self.program);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let client = libc::pid_t::try_from(std::process::id()).unwrap_or(0);
        // SAFETY: the closure runs in the forked child before exec and only makes
        // async-signal-safe calls.
        unsafe {
            command.pre_exec(move || {
                // A killed client cannot end its filters: the daemon kills them, as the client
                // told it their pids. On Linux the kernel also sends this when the thread that
                // forked ends, not the process; macOS has no such signal.
                #[cfg(target_os = "linux")]
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                    return Err(io::Error::last_os_error());
                }
                // The client died before the line above.
                if libc::getppid() != client {
                    return Err(io::Error::from_raw_os_error(libc::ECANCELED));
                }
                clear_signal_mask()
            });
        }
        let mut child = command.spawn()?;
        let running = Running {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            child,
            unread: 0,
            reaped: false,
        };
        if let Some(stdin) = &running.stdin {
            let fd = stdin.as_raw_fd();
            // SAFETY: reads and sets the flags of the pipe's write end, which the filter has no
            // copy of.
            let set = unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK)
            };
            if set < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(running)
    }
}

/// A started filter. Dropped before it was reaped, it is killed with its whole process group; should
/// the client die, the daemon kills that group.
pub(crate) struct Running {
    child: Child,
    /// Non-blocking, so a filter that does not read never holds the loop that times it.
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    /// How many bytes waited in its stdin when last looked at.
    unread: usize,
    reaped: bool,
}

impl Running {
    /// Its pid, which is also its process group's id.
    pub(crate) fn pid(&self) -> libc::pid_t {
        libc::pid_t::try_from(self.child.id()).unwrap_or(0)
    }

    /// Whether it has exited, and if so whether with code 0. It is left unreaped, so its process
    /// group's id cannot become another's before `kill` has used it.
    fn exited(&self) -> Option<bool> {
        // SAFETY: waitid writes one siginfo, which starts zeroed: its pid stays 0 while the child
        // runs.
        unsafe {
            let mut info = std::mem::zeroed::<libc::siginfo_t>();
            let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            if libc::waitid(libc::P_PID, self.child.id(), &raw mut info, options) < 0 {
                return Some(false);
            }
            (info.si_pid() != 0).then(|| info.si_code == libc::CLD_EXITED && info.si_status() == 0)
        }
    }

    /// Kills what is left of its process group and reaps it.
    fn kill(&mut self) {
        if self.reaped {
            return;
        }
        if let Ok(group) = libc::pid_t::try_from(self.child.id()) {
            // SAFETY: signals the group our own child was started in; the child is not reaped
            // yet, so the id is still its own.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        // It may have moved to another group.
        let _ = self.child.kill();
        self.reap();
    }

    fn reap(&mut self) {
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill();
    }
}

/// One output of the command and the filter it goes through.
pub(crate) struct Stream {
    /// The command's output, until it has ended.
    source: Option<OwnedFd>,
    /// `None` once it has ended, failed or lost its destination. What the source still gives is
    /// then dropped.
    filter: Option<Running>,
    /// What ends a line here: a terminal in raw mode needs the carriage return too.
    newline: &'static str,
    /// Raw bytes the filter has not taken yet. The source is not read while there are any.
    pending: Vec<u8>,
    /// The last time the source gave something, or when the command's end was seen.
    heard: Instant,
    /// The last time the filter took or gave something, or when the command's end was seen.
    moved: Instant,
    /// When the command had ended and a stop was asked for: the filter has `HUNG` from here.
    stopping: Option<Instant>,
    /// The last byte delivered.
    last: u8,
}

impl Stream {
    pub(crate) fn new(source: OwnedFd, filter: Running, newline: &'static str) -> Self {
        let now = Instant::now();
        Self {
            source: Some(source),
            filter: Some(filter),
            newline,
            pending: Vec::new(),
            heard: now,
            moved: now,
            stopping: None,
            last: b'\n',
        }
    }

    /// Whether the filter, its command over, has had all the time it gets.
    fn late(&self) -> bool {
        let spent = |since: Instant| since.elapsed() >= HUNG;
        self.filter.is_some() && (spent(self.moved) || self.stopping.is_some_and(spent))
    }

    fn over(&self) -> bool {
        self.source.is_none() && self.filter.is_none()
    }

    /// Whether the next step is one no file descriptor tells: the filter reading the last of its
    /// input, or exiting.
    fn settling(&self) -> bool {
        self.filter.as_ref().is_some_and(|filter| {
            self.source.is_none() && (filter.stdin.is_some() || filter.stdout.is_none())
        })
    }

    /// Writes what the filter's stdin has room for. An `Err` means it takes no more.
    fn feed(&mut self) -> io::Result<()> {
        let Some(filter) = &mut self.filter else {
            return Ok(());
        };
        let Some(stdin) = &mut filter.stdin else {
            return Ok(());
        };
        match stdin.write(&self.pending) {
            Ok(n) => {
                self.pending.drain(..n);
                filter.unread += n;
                self.moved = Instant::now();
                Ok(())
            }
            Err(e) => match e.kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => Ok(()),
                _ => Err(e),
            },
        }
    }

    /// Looks at how far the filter is: closes its stdin once the command's output has ended and
    /// the filter has read all of it, and lets it go when it has ended well. False when it failed.
    fn check(&mut self) -> bool {
        let Some(filter) = &mut self.filter else {
            return true;
        };
        let exited = filter.exited();
        if let Some(stdin) = &filter.stdin {
            if exited.is_some() {
                return false;
            }
            // Closed only once it is empty, so a filter that exits 0 with input left unread has
            // ended early, and one that reads slowly is seen to read.
            let unread = waiting(stdin.as_raw_fd());
            if unread < filter.unread {
                self.moved = Instant::now();
            }
            filter.unread = unread;
            if self.source.is_none() && self.pending.is_empty() && unread == 0 {
                filter.stdin = None;
            }
            return true;
        }
        if exited == Some(true) && filter.stdout.is_none() {
            filter.reap();
            self.filter = None;
        }
        exited != Some(false)
    }
}

/// How many bytes wait in the pipe `fd` is an end of.
#[cfg(not(target_os = "macos"))]
fn waiting(fd: RawFd) -> usize {
    let mut bytes: libc::c_int = 0;
    // SAFETY: FIONREAD writes one int.
    unsafe { libc::ioctl(fd, libc::FIONREAD, &raw mut bytes) };
    usize::try_from(bytes).unwrap_or(0)
}

/// How many bytes wait in the pipe `fd` is an end of. On macOS FIONREAD tells 0 on a pipe's write
/// end whatever waits in it, so a filter's stdin was closed before the filter had read a byte, and
/// its reads never moved its clock: `HUNG` then counted its start too. A pipe's size is the count
/// at either end.
#[cfg(target_os = "macos")]
fn waiting(fd: RawFd) -> usize {
    // SAFETY: fstat writes one stat, which starts zeroed.
    let size = unsafe {
        let mut stat = std::mem::zeroed::<libc::stat>();
        libc::fstat(fd, &raw mut stat);
        stat.st_size
    };
    usize::try_from(size).unwrap_or(0)
}

/// Where filtered bytes go: the log, then the caller.
struct Out<'a, D> {
    log: Option<&'a mut File>,
    /// The last byte logged, of any stream.
    last: u8,
    deliver: D,
}

impl<D: FnMut(usize, &[u8]) -> bool> Out<'_, D> {
    /// Passes `chunk` of stream `i` on. When the caller's stream is gone, that stream is over: its
    /// source is closed, as `capture::pump` does, and its filter killed. False when the caller's
    /// stream is gone.
    fn pass(&mut self, streams: &mut [Stream], i: usize, chunk: &[u8]) -> bool {
        let started = Instant::now();
        self.write_log(chunk);
        let there = (self.deliver)(i, chunk);
        excuse(streams, started);
        streams[i].last = chunk.last().copied().unwrap_or(streams[i].last);
        if !there {
            streams[i].source = None;
            streams[i].filter = None;
        }
        there
    }

    fn write_log(&mut self, chunk: &[u8]) {
        write_log(&mut self.log, chunk);
        self.last = chunk.last().copied().unwrap_or(self.last);
    }

    /// Ends stream `i`'s failed filter. What it had written stays, then comes the marker, on a line
    /// of its own. A caller whose stream is gone gets none, and neither does the log.
    fn fail(&mut self, streams: &mut [Stream], i: usize, buf: &mut [u8]) {
        let Some(mut filter) = streams[i].filter.take() else {
            return;
        };
        filter.kill();
        streams[i].pending = Vec::new();
        if let Some(stdout) = &mut filter.stdout {
            // Counted once, so a process that left the filter's group cannot keep this going.
            let mut left = waiting(stdout.as_raw_fd());
            while left > 0 {
                let most = left.min(buf.len());
                let Ok(n @ 1..) = stdout.read(&mut buf[..most]) else {
                    break;
                };
                left -= n;
                if !self.pass(streams, i, &buf[..n]) {
                    return;
                }
            }
        }
        let started = Instant::now();
        let stream = &mut streams[i];
        let line = format!("{MARKER}{}", stream.newline);
        let alone = |last: u8| match last {
            b'\n' => line.clone(),
            _ => format!("{}{line}", stream.newline),
        };
        if (self.deliver)(i, alone(stream.last).as_bytes()) {
            let logged = alone(self.last);
            self.write_log(logged.as_bytes());
        } else {
            stream.source = None;
        }
        excuse(streams, started);
    }
}

/// Moves every filter's clocks on by the time since `started`, which went to the log and the caller.
/// Of each such wait `DRAIN` still counts after a stop: a filter that prints faster than the caller
/// reads spends all its time there, and would never run out of it.
fn excuse(streams: &mut [Stream], started: Instant) {
    let spent = started.elapsed();
    for stream in streams {
        stream.moved += spent;
        if let Some(stopping) = &mut stream.stopping {
            *stopping += spent.saturating_sub(DRAIN);
        }
    }
}

/// `capture::pump` with a filter on each output: the command's bytes go to `raw(index, chunk)` and
/// the stream's filter, and what the filter gives goes into `log` and to `deliver(index, chunk)`,
/// which returns false when its destination is gone. Returns when every output has ended (`done`
/// and `DRAIN` as there) and every filter with it, which `stop` bounds once the command has ended.
///
/// Once a stream's filter has failed nothing is delivered, so `gone(index)` is asked instead, after
/// each chunk dropped: true closes the source, as a failed `deliver` does.
///
/// One thread does it all and only `log` and `deliver` can block it, so a filter that hangs is
/// always timed.
pub(crate) fn pump(
    mut streams: Vec<Stream>,
    log: Option<&mut File>,
    done: &AtomicBool,
    stop: &Stop,
    mut raw: impl FnMut(usize, &[u8]),
    deliver: impl FnMut(usize, &[u8]) -> bool,
    gone: impl Fn(usize) -> bool,
) {
    let mut out = Out {
        log,
        last: b'\n',
        deliver,
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut finished = false;
    let mut stopping = false;
    let mut tick = TICK;
    while !streams.iter().all(Stream::over) {
        if !finished && done.load(Ordering::Acquire) {
            finished = true;
            let now = Instant::now();
            for stream in &mut streams {
                (stream.heard, stream.moved) = (now, now);
            }
        }
        if finished && !stopping && stop.asked() {
            stopping = true;
            let now = Instant::now();
            for stream in &mut streams {
                stream.stopping = Some(now);
            }
        }
        let wait = if streams.iter().any(Stream::settling) {
            tick
        } else {
            tick = TICK;
            DRAIN
        };
        tick = (tick * 2).min(DRAIN);
        let Some(ready) = poll(&streams, wait) else {
            break;
        };
        let now = Instant::now();
        for (i, ready) in ready.into_iter().enumerate() {
            if ready.stdout
                && let Some(stdout) = streams[i].filter.as_mut().and_then(|f| f.stdout.as_mut())
            {
                match stdout.read(&mut buf) {
                    Ok(n @ 1..) => {
                        streams[i].moved = Instant::now();
                        out.pass(&mut streams, i, &buf[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    _ => {
                        if let Some(filter) = &mut streams[i].filter {
                            filter.stdout = None;
                        }
                    }
                }
            }
            let stream = &mut streams[i];
            if let Some(source) = &stream.source {
                if ready.source {
                    match read_fd(source.as_raw_fd(), &mut buf) {
                        Ok(n @ 1..) => {
                            stream.heard = now;
                            raw(i, &buf[..n]);
                            if stream.filter.is_some() {
                                stream.pending.extend_from_slice(&buf[..n]);
                            } else if gone(i) {
                                stream.source = None;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                            ) => {}
                        // EIO is a terminal's end, as in `capture::pump`.
                        _ => stream.source = None,
                    }
                } else if finished
                    && stream.pending.is_empty()
                    && now.duration_since(stream.heard) >= DRAIN
                {
                    stream.source = None;
                }
            }
            let fed = !ready.broken && (stream.pending.is_empty() || stream.feed().is_ok());
            let well = fed && stream.check();
            if !well || (finished && stream.late()) {
                out.fail(&mut streams, i, &mut buf);
            }
        }
    }
}

/// What `poll` found of one stream.
#[derive(Clone, Copy, Default)]
struct Ready {
    source: bool,
    stdout: bool,
    /// Nothing reads the filter's stdin any more.
    broken: bool,
}

/// Waits up to `wait` for something to do. A source is only asked when its filter has taken all it
/// gave before. `None` when polling fails.
fn poll(streams: &[Stream], wait: Duration) -> Option<Vec<Ready>> {
    let asked = |fd: Option<RawFd>, events| libc::pollfd {
        // A negative fd is skipped.
        fd: fd.unwrap_or(-1),
        events,
        revents: 0,
    };
    let mut fds = Vec::with_capacity(streams.len() * 3);
    for stream in streams {
        let full = !stream.pending.is_empty();
        let source = stream.source.as_ref().filter(|_| !full);
        let filter = stream.filter.as_ref();
        let stdin = filter.and_then(|f| f.stdin.as_ref());
        let stdout = filter.and_then(|f| f.stdout.as_ref());
        fds.push(asked(source.map(AsRawFd::as_raw_fd), libc::POLLIN));
        // POLLERR is told whatever is asked.
        let room = if full { libc::POLLOUT } else { 0 };
        fds.push(asked(stdin.map(AsRawFd::as_raw_fd), room));
        fds.push(asked(stdout.map(AsRawFd::as_raw_fd), libc::POLLIN));
    }
    let wait = i32::try_from(wait.as_millis()).unwrap_or(100);
    // SAFETY: `fds` is a valid array of `fds.len()` pollfds for the duration of the call.
    let polled = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            libc::nfds_t::try_from(fds.len()).unwrap_or(libc::nfds_t::MAX),
            wait,
        )
    };
    if polled < 0 {
        let interrupted = io::Error::last_os_error().kind() == io::ErrorKind::Interrupted;
        return interrupted.then(|| vec![Ready::default(); streams.len()]);
    }
    let ready = fds.as_chunks::<3>().0.iter().map(|fd| Ready {
        source: fd[0].revents != 0,
        stdout: fd[2].revents != 0,
        broken: fd[1].revents & libc::POLLERR != 0,
    });
    Some(ready.collect())
}

fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is valid for `buf.len()` bytes and `fd` is open.
    let got = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(got).map_err(|_| io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::waiting;
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;

    #[test]
    fn what_waits_in_a_pipe_is_told_at_either_end() {
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"hello").unwrap();
        assert_eq!(waiting(writer.as_raw_fd()), 5);
        assert_eq!(waiting(reader.as_raw_fd()), 5);
        reader.read_exact(&mut [0; 2]).unwrap();
        assert_eq!(waiting(writer.as_raw_fd()), 3);
    }
}
