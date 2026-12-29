//! Running a job's command with its output copied into the job's log as well as to the caller.
//!
//! `taskslash run` runs the command on a pseudo-terminal when the caller's stdout is a terminal (so
//! colours and progress bars stay), its window size following the caller's and the caller's stdin
//! forwarded to it when stdin is a terminal too; otherwise on two pipes, stdout and stderr each
//! copied to the caller's matching stream. Either way the command is in a process group of its
//! own, and SIGINT, SIGTERM and SIGHUP sent to the client are forwarded to that group; on the pipe
//! path SIGTSTP and SIGQUIT are too. On the pseudo-terminal path the caller's terminal is put back as
//! it was when the command ends. On the pipe path the client's group, which a pager shares, keeps
//! the terminal until the command asks for it, and gets it back when the command ends or stops
//! (Ctrl-Z; on a pseudo-terminal the command's group is orphaned, so the kernel drops its stop). When
//! the client's own group is orphaned and the terminal is not with another command of its job,
//! nothing can give the command the terminal it asks for, so it is hung up.

use crate::filter::{self, Filter};
use crate::phases::{self, Phases};
use crate::proc::tree;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// `TIOCSCTTY` as `ioctl` takes it: a `c_uint` on macOS, the request type already on Linux.
#[cfg(target_os = "macos")]
const TIOCSCTTY: libc::c_ulong = libc::TIOCSCTTY as libc::c_ulong;
#[cfg(target_os = "linux")]
use libc::TIOCSCTTY;

/// The signal the client sends itself to learn that the forwarder has taken every signal that came
/// before it ([`Forwarder::settle`]). The kernel hands out pending signals lowest number first, so it
/// must be numbered above every held one: SIGRTMIN on Linux. macOS has no real-time signals, so
/// there it is SIGUSR2 (31, the highest), above SIGWINCH (28) and every forwarded one; its
/// `sigwait` also takes the lowest pending signal first.
#[cfg(target_os = "linux")]
fn settle_signal() -> libc::c_int {
    libc::SIGRTMIN()
}
#[cfg(target_os = "macos")]
fn settle_signal() -> libc::c_int {
    libc::SIGUSR2
}

/// The signal that ends a tick of the forwarder's wait on macOS ([`next_signal`]), sent to its
/// thread alone. Every thread holds it, so its default action must be to ignore it: then a copy sent
/// from outside does nothing, as on Linux, where the client does not hold it. `sigwait` takes the
/// lowest pending signal first, so it is numbered above SIGTSTP, SIGCONT and SIGTTIN (a tick never
/// comes before a pending `fg`; on the pipe path, where another thread takes SIGCONT,
/// [`Forwarder::suspend_if_held_up`] catches up with it first) and below [`settle_signal`]: SIGIO, 23. Nothing here sets `O_ASYNC`.
#[cfg(target_os = "macos")]
const TICK: libc::c_int = libc::SIGIO;
/// The number of the tick the forwarder last armed, and of the last one sent.
#[cfg(target_os = "macos")]
static TICKS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
static FIRED: AtomicU64 = AtomicU64::new(0);

/// The signal [`Forwarder::catch_up`] sends the thread that takes SIGCONT on macOS's pipe path
/// ([`Forwarder::wait_for_continues`]). XNU hands a thread its pending signals lowest number first,
/// and the SIGCONT handler holds this one, so it comes after every SIGCONT that came before it.
/// Nothing else here uses SIGVTALRM: one sent from outside answers a catch up nobody waits for.
#[cfg(target_os = "macos")]
const CATCH_UP: libc::c_int = libc::SIGVTALRM;
/// The write end of the pipe [`on_continue`] writes to; the client's pid, since a forked child runs
/// the handler too until it execs; and the number of the last catch up asked for.
#[cfg(target_os = "macos")]
static CONTINUED: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(target_os = "macos")]
static CLIENT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
#[cfg(target_os = "macos")]
static CATCH_UPS: AtomicU64 = AtomicU64::new(0);

/// The pipe carries only wakeups. A full pipe already guarantees a read, so even when
/// the handler cannot write, the reader sees the continue and the latest acknowledgment.
#[cfg(target_os = "macos")]
struct Continues {
    pending: AtomicBool,
    acknowledged: AtomicU64,
}

#[cfg(target_os = "macos")]
static CONTINUES: Continues = Continues::new();

#[cfg(target_os = "macos")]
impl Continues {
    const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            acknowledged: AtomicU64::new(0),
        }
    }

    /// Called from a signal handler. Only lock-free atomics and async-signal-safe calls.
    fn notify(&self, fd: RawFd, asked: Option<u64>) {
        if let Some(asked) = asked {
            self.acknowledged.fetch_max(asked, Ordering::Release);
        } else {
            self.pending.store(true, Ordering::Release);
        }
        // SAFETY: one byte is atomic. On permanent failure the client cannot safely
        // continue or wait for a barrier. _exit does not run locks or destructors.
        unsafe {
            loop {
                match libc::write(fd, b"x".as_ptr().cast(), 1) {
                    1 => return,
                    -1 if *libc::__error() == libc::EAGAIN => return,
                    -1 if *libc::__error() == libc::EINTR => (),
                    _ => libc::_exit(1),
                }
            }
        }
    }

    fn take(&self, reader: &mut File) -> io::Result<(bool, u64)> {
        reader.read_exact(&mut [0])?;
        // Snapshot the barrier first. A handler interrupting us between these swaps
        // cannot acknowledge a continue we have not yet collected.
        let asked = self.acknowledged.swap(0, Ordering::Acquire);
        Ok((self.pending.swap(false, Ordering::Acquire), asked))
    }
}

#[cfg(target_os = "macos")]
extern "C" fn on_continue(signal: libc::c_int) {
    // SAFETY: __error returns this thread's errno. Ignore a child between fork and exec.
    unsafe {
        let saved = *libc::__error();
        if libc::getpid() == CLIENT.load(Ordering::Relaxed) {
            let asked = (signal == CATCH_UP).then(|| CATCH_UPS.load(Ordering::Acquire));
            CONTINUES.notify(CONTINUED.load(Ordering::Relaxed), asked);
        }
        *libc::__error() = saved;
    }
}

/// How long the copy loop waits for more output once the command has exited, and its poll period.
pub(crate) const DRAIN: Duration = Duration::from_millis(100);
/// The signals the client forwards to the command's process group.
const FORWARDED: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
/// The ones it forwards on the pipe path as well, where a key signals the client's group.
const FORWARDED_PIPED: [libc::c_int; 2] = [libc::SIGTSTP, libc::SIGQUIT];
/// When a command given the terminal is continued again, each after the one before.
const NUDGES: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(500)];

/// Opens (creating it, mode 0600, and its directory, mode 0700) the log at `path` for appending.
/// A log that cannot be opened costs a warning, not the job.
pub(crate) fn open_log(path: &Path) -> Option<File> {
    let made = path.parent().map_or(Ok(()), |dir| {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)
    });
    let opened = made.and_then(|()| {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
    });
    match opened {
        Ok(file) => Some(file),
        Err(e) => {
            eprintln!("taskslash: warning: no log at {}: {e}", path.display());
            None
        }
    }
}

/// Copies the command's outputs `sources` until each is at its end, or `done` is set and nothing
/// arrived for `DRAIN` (a process the command left behind may hold an output open). Every source
/// at its end returns at once, `done` or not: there is nothing left to wait for. Each chunk goes
/// into `log`, then to `deliver(index, chunk)`, which returns false when its destination is gone:
/// that source is then closed, so a command writing to it gets SIGPIPE (or SIGHUP on a terminal) as
/// it would have with no client in between.
pub(crate) fn pump(
    sources: Vec<OwnedFd>,
    mut log: Option<&mut File>,
    done: &AtomicBool,
    mut deliver: impl FnMut(usize, &[u8]) -> bool,
) {
    let mut open: Vec<Option<OwnedFd>> = sources.into_iter().map(Some).collect();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // Without this, a command whose outputs end before its waiter sets `done` (the usual
        // order) would poll no fds for a whole `DRAIN`, 100 ms on every run.
        if open.iter().all(Option::is_none) {
            break;
        }
        let finished = done.load(Ordering::Acquire);
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let mut index = Vec::new();
        for (i, source) in open.iter().enumerate() {
            if let Some(source) = source {
                fds.push(libc::pollfd {
                    fd: source.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
                index.push(i);
            }
        }
        let wait = i32::try_from(DRAIN.as_millis()).unwrap_or(100);
        // SAFETY: `fds` is a valid array of `fds.len()` pollfds for the duration of the call.
        let ready = unsafe {
            libc::poll(
                fds.as_mut_ptr(),
                libc::nfds_t::try_from(fds.len()).unwrap_or(libc::nfds_t::MAX),
                wait,
            )
        };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            if finished {
                break;
            }
            continue;
        }
        for (fd, &i) in fds.iter().zip(&index) {
            if fd.revents == 0 {
                continue;
            }
            // SAFETY: `buf` is valid for `buf.len()` bytes and `fd` is open.
            let got = unsafe { libc::read(fd.fd, buf.as_mut_ptr().cast(), buf.len()) };
            let keep = match usize::try_from(got) {
                Ok(0) => false,
                Ok(n) => {
                    let chunk = &buf[..n];
                    write_log(&mut log, chunk);
                    deliver(i, chunk)
                }
                // EIO is a terminal's end, once the command and everything it started are gone.
                Err(_) => matches!(
                    io::Error::last_os_error().kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ),
            };
            if !keep {
                open[i] = None;
            }
        }
    }
}

/// Appends `chunk` to the log. A full disk loses the rest of the log, never the caller's copy or the
/// job; said once, so a short log is not taken for the whole output.
pub(crate) fn write_log(log: &mut Option<&mut File>, chunk: &[u8]) {
    if let Some(file) = log
        && let Err(e) = file.write_all(chunk)
    {
        eprintln!("taskslash: warning: the log stops here: {e}");
        *log = None;
    }
}

/// Writes all of `bytes` to `fd`, unbuffered, waiting for room when `fd` is non-blocking and full.
fn write_fd(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: `bytes` is valid for `bytes.len()` bytes.
        let wrote = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        match usize::try_from(wrote) {
            Ok(n) => bytes = &bytes[n..],
            Err(_) => {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted => {}
                    io::ErrorKind::WouldBlock => {
                        let mut room = libc::pollfd {
                            fd,
                            events: libc::POLLOUT,
                            revents: 0,
                        };
                        // SAFETY: one valid pollfd; -1 waits until there is room or an error.
                        unsafe { libc::poll(&raw mut room, 1, -1) };
                    }
                    _ => return Err(e),
                }
            }
        }
    }
    Ok(())
}

/// Whether nothing reads what is written to `fd` any more, found without writing.
fn unread(fd: RawFd) -> bool {
    let mut sink = libc::pollfd {
        fd,
        events: 0,
        revents: 0,
    };
    // SAFETY: one valid pollfd; a zero wait returns at once. Only POLLERR, POLLHUP and POLLNVAL are
    // told when nothing is asked.
    unsafe { libc::poll(&raw mut sink, 1, 0) > 0 }
}

fn is_tty(fd: RawFd) -> bool {
    // SAFETY: isatty only inspects the descriptor.
    unsafe { libc::isatty(fd) == 1 }
}

fn errno<T>(result: libc::c_int, value: T) -> io::Result<T> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

/// The signals the client keeps for itself while a command runs: the forwarded ones, SIGWINCH,
/// and SIGTTOU (so handing the terminal back and forth never stops the client). `piped` adds the
/// pipe path's.
fn held_signals(piped: bool) -> libc::sigset_t {
    // SAFETY: sigemptyset and sigaddset initialise and fill a local set.
    unsafe {
        let mut set = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&raw mut set);
        for signal in FORWARDED {
            libc::sigaddset(&raw mut set, signal);
        }
        if piped {
            for signal in FORWARDED_PIPED {
                libc::sigaddset(&raw mut set, signal);
            }
            // Still continues a stopped client; held so that the forwarder hears of it (on macOS, one
            // thread of its own lets it in: see [`Forwarder::wait_for_continues`]).
            libc::sigaddset(&raw mut set, libc::SIGCONT);
            // A pager reading keys while the command has the terminal: it waits, not the client.
            libc::sigaddset(&raw mut set, libc::SIGTTIN);
            libc::sigaddset(&raw mut set, settle_signal());
        }
        libc::sigaddset(&raw mut set, libc::SIGWINCH);
        libc::sigaddset(&raw mut set, libc::SIGTTOU);
        #[cfg(target_os = "macos")]
        libc::sigaddset(&raw mut set, TICK);
        set
    }
}

/// Unblocks every signal: a child would else inherit the client's held ones. Async-signal-safe, for
/// a `pre_exec`.
pub(crate) fn clear_signal_mask() -> io::Result<()> {
    // SAFETY: sigemptyset fills a local set; the old mask is not wanted.
    unsafe {
        let mut none = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&raw mut none);
        errno(
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const none, std::ptr::null_mut()),
            (),
        )
    }
}

/// Blocks the signals the client keeps for itself in the calling thread, so one sent to the client
/// never lands on a thread of its own that does not forward it (it would take the default action).
/// A thread started before `run` calls this first. It holds the pipe path's too: on the other
/// path the main thread still takes those.
pub(crate) fn hold_signals() {
    hold(&held_signals(true));
}

/// Blocks `signals` in the calling thread.
fn hold(signals: &libc::sigset_t) {
    // SAFETY: `signals` is an initialised set; the old mask is not wanted.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, signals, std::ptr::null_mut()) };
}

/// Opens the pipe [`on_continue`] writes to and makes it the handler of SIGCONT and [`CATCH_UP`].
/// Returns the read end.
#[cfg(target_os = "macos")]
fn catch_continue() -> io::Result<File> {
    let mut ends = [0; 2];
    // SAFETY: pipe fills `ends` with two new fds, each owned once; fcntl only sets their flags; the
    // handler is async-signal-safe and `action` is initialised before sigaction reads it.
    unsafe {
        errno(libc::pipe(ends.as_mut_ptr()), ())?;
        let (read, write) = (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1]));
        for fd in ends {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        errno(libc::fcntl(ends[1], libc::F_SETFL, libc::O_NONBLOCK), ())?;
        CLIENT.store(libc::getpid(), Ordering::Relaxed);
        CONTINUED.store(ends[1], Ordering::Relaxed);
        let mut action = std::mem::zeroed::<libc::sigaction>();
        action.sa_sigaction = on_continue as extern "C" fn(libc::c_int) as libc::sighandler_t;
        // A SIGCONT may come in its own handler, which holds a catch up until it is over: else the
        // catch up's handler would run first.
        action.sa_flags = libc::SA_RESTART | libc::SA_NODEFER;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaddset(&raw mut action.sa_mask, CATCH_UP);
        errno(
            libc::sigaction(libc::SIGCONT, &raw const action, std::ptr::null_mut()),
            (),
        )?;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&raw mut action.sa_mask);
        errno(
            libc::sigaction(CATCH_UP, &raw const action, std::ptr::null_mut()),
            (),
        )?;
        // Open for as long as the process lives.
        let _ = std::os::fd::IntoRawFd::into_raw_fd(write);
        Ok(File::from(read))
    }
}

/// Stops the client with `signal`, a stop the calling thread holds, and with `group` the rest of its
/// process group, so a pager can put its screen back. Returns once continued, or at once in an
/// orphaned group, where the kernel drops the stop.
fn suspend(signal: libc::c_int, group: bool) {
    // SAFETY: fills a local set and changes this thread's mask. All of it is pending before the
    // unblock: one sent after it could come after the SIGCONT, and stop the client again. The
    // one to this thread is the one no other thread can take.
    #[cfg(target_os = "linux")]
    unsafe {
        let mut stop = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&raw mut stop);
        libc::sigaddset(&raw mut stop, signal);
        libc::pthread_kill(libc::pthread_self(), signal);
        if group {
            libc::kill(0, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const stop, std::ptr::null_mut());
        hold(&stop);
    }
    // SAFETY: as above. macOS's `sigwait` takes a signal pending for any thread, so a stop that
    // waited for the unblock could go to the forwarder instead, which would take it for a Ctrl-Z
    // and pass it on, and the client would not stop. The stop is sent once this thread lets it
    // in, the one thread that does: XNU gives it to this thread, which stops before the call
    // returns, so none is left to come after the SIGCONT.
    #[cfg(target_os = "macos")]
    unsafe {
        let mut stop = std::mem::zeroed::<libc::sigset_t>();
        libc::sigemptyset(&raw mut stop);
        libc::sigaddset(&raw mut stop, signal);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const stop, std::ptr::null_mut());
        if group {
            libc::kill(0, signal);
        } else {
            libc::pthread_kill(libc::pthread_self(), signal);
        }
        hold(&stop);
    }
}

/// Waits for the next of the `wanted` signals, at most a [`DRAIN`] tick when `tick`: (the signal, or
/// 0 when the tick passed or the wait was cut short; whether the client sent it to itself).
#[cfg(target_os = "linux")]
fn next_signal(wanted: libc::sigset_t, tick: bool) -> (libc::c_int, bool) {
    let tick = tick.then_some(libc::timespec {
        tv_sec: 0,
        tv_nsec: DRAIN.subsec_nanos().into(),
    });
    let timeout = tick.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    // SAFETY: `wanted` is initialised and blocked in every thread; `info` is written before it is
    // read; only a signal sent by a process has the pid asked for, 0 for a key's.
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        let signal = libc::sigtimedwait(&raw const wanted, &raw mut info, timeout);
        (signal, signal > 0 && info.si_pid() == libc::getpid())
    }
}

/// As on Linux, but macOS has neither `sigtimedwait` nor a sender in `sigwait`. Its `sigpending`
/// shows only the calling thread's signals, and one sent to the process that every thread holds
/// waits on another thread, so a tick cannot poll it: a thread of its own sends this one [`TICK`]
/// after [`DRAIN`] instead, and `sigwait`, which sees every thread's, waits for both. It takes the
/// lowest pending one as Linux does, so [`settle_signal`] still comes after the signals sent before
/// it. A [`TICK`] sent from outside is taken as a tick, or as a stale one, and does nothing. The
/// forwarder never sees a stop of the client's own:
/// [`suspend`] sends it only to the one thread that lets it in.
#[cfg(target_os = "macos")]
fn next_signal(wanted: libc::sigset_t, tick: bool) -> (libc::c_int, bool) {
    let armed = tick.then(|| {
        let n = TICKS.fetch_add(1, Ordering::AcqRel) + 1;
        // SAFETY: only reads this thread's id.
        let forwarder = unsafe { libc::pthread_self() };
        thread::spawn(move || {
            thread::sleep(DRAIN);
            if TICKS.load(Ordering::Acquire) == n {
                // A late one of an earlier wait must not put the number back.
                FIRED.fetch_max(n, Ordering::AcqRel);
                // SAFETY: the forwarder's thread lives until the process exits and holds TICK.
                unsafe { libc::pthread_kill(forwarder, TICK) };
            }
        });
        n
    });
    loop {
        let mut signal = 0;
        // SAFETY: `wanted` is initialised and blocked in this thread; `signal` outlives the call.
        if unsafe { libc::sigwait(&raw const wanted, &raw mut signal) } != 0 {
            return (0, false);
        }
        if signal == TICK {
            // One armed for an earlier wait, sent before that wait took another signal, is stale.
            if armed.is_some_and(|n| FIRED.load(Ordering::Acquire) == n) {
                return (0, false);
            }
            continue;
        }
        return (signal, false);
    }
}

/// Forwards the signals the client receives to the command's process group, once there is one
/// (a signal that comes first waits for it), and the caller's window size to the pseudo-terminal.
struct Forwarder {
    state: Mutex<Forwarding>,
    /// A copy of the pseudo-terminal's master of its own, so a late SIGWINCH never meets a closed fd.
    master: Option<OwnedFd>,
    /// Told of each signal but SIGTSTP, which asks for a stop as a cancel does.
    stop: Arc<Stop>,
    /// Counted up before and after each write to the caller: odd while one is under way.
    writes: AtomicU64,
    /// Told when `Forwarding::marker` is over.
    settled: Condvar,
    /// The thread that takes SIGCONT on macOS's pipe path, and the last catch up it answered.
    #[cfg(target_os = "macos")]
    continuer: std::sync::OnceLock<libc::pthread_t>,
    #[cfg(target_os = "macos")]
    caught_up: Mutex<u64>,
    #[cfg(target_os = "macos")]
    caught_up_changed: Condvar,
}

#[derive(Default)]
struct Forwarding {
    /// The command's process group, once it started.
    group: Option<libc::pid_t>,
    /// The signals that came before it did.
    early: Vec<libc::c_int>,
    /// The command has ended.
    ended: bool,
    /// A SIGTSTP came, and the client has not stopped or been continued since.
    suspended: bool,
    /// [`Forwarder::settle`] waits for the signals that came before it.
    marker: Marker,
    /// A SIGCONT the pipe reader queued while the forwarder may still be handling Ctrl-Z.
    #[cfg(target_os = "macos")]
    continuing: bool,
}

/// Only one internal signal can be outstanding. A wake still belongs to the reader
/// even if catch_up has already consumed the continue.
#[derive(Default, PartialEq, Eq)]
enum Marker {
    #[default]
    Idle,
    #[cfg(target_os = "macos")]
    Wake,
    Settle,
}

impl Forwarder {
    /// Blocks the held signals in this thread (every thread it starts after inherits that) and
    /// starts the thread that waits for them. It lives until the process exits.
    fn start(master: Option<OwnedFd>, stop: &Arc<Stop>) -> Arc<Self> {
        let mut wanted = held_signals(master.is_none());
        hold(&wanted);
        // SAFETY: removes two signals from a local, initialised set.
        unsafe {
            libc::sigdelset(&raw mut wanted, libc::SIGTTIN);
            libc::sigdelset(&raw mut wanted, libc::SIGTTOU);
        }
        #[cfg(target_os = "macos")]
        let continues = master.is_none().then(catch_continue).and_then(|caught| {
            caught
                .inspect_err(|e| eprintln!("taskslash: warning: no SIGCONT handler: {e}"))
                .ok()
        });
        #[cfg(target_os = "macos")]
        if continues.is_some() {
            // SAFETY: removes a signal from a local, initialised set.
            unsafe { libc::sigdelset(&raw mut wanted, libc::SIGCONT) };
        }
        let forwarder = Arc::new(Self {
            state: Mutex::default(),
            master,
            stop: Arc::clone(stop),
            writes: AtomicU64::new(0),
            settled: Condvar::new(),
            #[cfg(target_os = "macos")]
            continuer: std::sync::OnceLock::new(),
            #[cfg(target_os = "macos")]
            caught_up: Mutex::new(0),
            #[cfg(target_os = "macos")]
            caught_up_changed: Condvar::new(),
        });
        let waiting = Arc::clone(&forwarder);
        thread::spawn(move || waiting.wait_for_signals(wanted));
        #[cfg(target_os = "macos")]
        if let Some(continues) = continues {
            use std::os::unix::thread::JoinHandleExt;
            let waiting = Arc::clone(&forwarder);
            let thread = thread::spawn(move || waiting.wait_for_continues(continues));
            // Set once, here; the thread lives until the process exits.
            let _ = forwarder.continuer.set(thread.as_pthread_t());
        }
        forwarder
    }

    /// Passes each SIGCONT to [`Self::resume`] on macOS's pipe path, and answers each catch up. XNU
    /// marks the client stopped for good when `sigwait` takes the SIGCONT that continued it: the
    /// client runs on, but `wait4` no longer reports the command's next stop, and a child it forks
    /// starts stopped. A SIGCONT that a handler takes leaves it running. This thread lets SIGCONT in
    /// at all times, and no other does: XNU leaves one that comes while every thread holds it with
    /// a thread that holds it, for good.
    #[cfg(target_os = "macos")]
    fn wait_for_continues(&self, mut continues: File) {
        // SAFETY: fills a local set and changes this thread's mask.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, libc::SIGCONT);
            libc::sigaddset(&raw mut set, CATCH_UP);
            if libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut()) != 0 {
                libc::_exit(1);
            }
        }
        loop {
            let Ok((pending, asked)) = CONTINUES.take(&mut continues) else {
                // No thread can acknowledge this or any future barrier.
                std::process::exit(1);
            };
            if pending {
                let mut state = self.state();
                state.continuing = true;
                // An outstanding wake or settle already drains the continue.
                if state.marker == Marker::Idle {
                    state.marker = Marker::Wake;
                    // SAFETY: signals this process, where only the forwarder takes it.
                    if unsafe { libc::kill(libc::getpid(), settle_signal()) } != 0 {
                        std::process::exit(1);
                    }
                }
            }
            if asked != 0 {
                let mut caught = self
                    .caught_up
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *caught = (*caught).max(asked);
                self.caught_up_changed.notify_all();
            }
        }
    }

    /// Returns once every SIGCONT that came before is passed to [`Self::resume`] (macOS's pipe path).
    #[cfg(target_os = "macos")]
    fn catch_up(&self) {
        let Some(&thread) = self.continuer.get() else {
            return;
        };
        let asked = CATCH_UPS.fetch_add(1, Ordering::AcqRel) + 1;
        let mut caught = self
            .caught_up
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // SAFETY: the thread lives until the process exits.
        if unsafe { libc::pthread_kill(thread, CATCH_UP) } != 0 {
            std::process::exit(1);
        }
        while *caught < asked {
            caught = self
                .caught_up_changed
                .wait(caught)
                .unwrap_or_else(PoisonError::into_inner);
        }
        drop(caught);
        Self::resume_pending(&mut self.state());
    }

    fn wait_for_signals(&self, wanted: libc::sigset_t) {
        let mut writes = 0;
        loop {
            // Its own statement: the guard would otherwise hold the state through the wait.
            let suspended = self.state().suspended;
            let (signal, own) = next_signal(wanted, suspended);
            match signal {
                libc::SIGWINCH => self.resize(),
                // The client's own, meant for the rest of its group.
                libc::SIGTSTP if own => {}
                libc::SIGCONT => Self::resume(&mut self.state()),
                signal if signal == settle_signal() => {
                    let mut state = self.state();
                    #[cfg(target_os = "macos")]
                    if state.marker == Marker::Wake {
                        Self::resume_pending(&mut state);
                    }
                    state.marker = Marker::Idle;
                    self.settled.notify_all();
                }
                1.. => self.forward(signal),
                _ => self.suspend_if_held_up(&mut writes),
            }
        }
    }

    /// After a Ctrl-Z that found the command over, the client goes on, so its filter can finish. But
    /// once a write to the caller has been stuck for a tick (`writes` is the count at the last one),
    /// the same Ctrl-Z may have stopped the pager that has to read it: then the client stops too, or
    /// the shell would never get its terminal back.
    fn suspend_if_held_up(&self, writes: &mut u64) {
        let before = std::mem::replace(writes, self.writes.load(Ordering::Acquire));
        let held_up = |state: &Forwarding| {
            state.suspended && state.ended && *writes % 2 == 1 && *writes == before
        };
        // An `fg` that came first goes on instead.
        #[cfg(target_os = "macos")]
        if held_up(&self.state()) {
            self.catch_up();
        }
        let mut state = self.state();
        if held_up(&state) {
            state.suspended = false;
            drop(state);
            suspend(libc::SIGTSTP, false);
        }
    }

    /// Returns once every signal that came before is forwarded (pipe path only): the kernel hands
    /// out pending signals lowest number first, so the client's own [`settle_signal`] comes after them.
    fn settle(&self) {
        let mut state = self.state();
        // Do not let a wake already taken by sigwait acknowledge this new marker.
        #[cfg(target_os = "macos")]
        while state.marker == Marker::Wake {
            state = self
                .settled
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.marker = Marker::Settle;
        // SAFETY: signals this process, where only the forwarder's thread takes it.
        if unsafe { libc::kill(libc::getpid(), settle_signal()) } != 0 && cfg!(target_os = "macos")
        {
            std::process::exit(1);
        }
        while state.marker == Marker::Settle {
            state = self
                .settled
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        // On macOS a SIGCONT goes to a thread of its own: it is passed on first too.
        #[cfg(target_os = "macos")]
        {
            drop(state);
            self.catch_up();
        }
    }

    fn state(&self) -> MutexGuard<'_, Forwarding> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn forward(&self, signal: libc::c_int) {
        let mut state = self.state();
        if signal == libc::SIGTSTP {
            state.suspended = true;
        }
        if state.ended && FORWARDED_PIPED.contains(&signal) {
            return;
        }
        if signal != libc::SIGTSTP {
            self.stop.ask();
        }
        match state.group {
            // SAFETY: kill with a negative pid signals that process group; a gone group is ESRCH.
            Some(group) => unsafe {
                libc::kill(-group, signal);
            },
            None => state.early.push(signal),
        }
    }

    /// A SIGCONT came. The shell can continue its job after a Ctrl-Z before the client has stopped,
    /// or when it never will: a command whose leader did not stop (a shell in a vfork, whose child
    /// did) reports nothing to [`wait`]. Then the command is continued here.
    #[cfg(target_os = "macos")]
    fn resume_pending(state: &mut Forwarding) {
        if std::mem::take(&mut state.continuing) {
            Self::resume(state);
        }
    }

    fn resume(state: &mut Forwarding) {
        if !std::mem::take(&mut state.suspended) || state.ended {
            return;
        }
        state.early.retain(|&signal| signal != libc::SIGTSTP);
        if let Some(group) = state.group {
            // SAFETY: as in `forward`.
            unsafe { libc::kill(-group, libc::SIGCONT) };
        }
    }

    /// The command started as process group `group`: it gets any signal that came first.
    fn started(&self, group: libc::pid_t) {
        let mut state = self.state();
        state.group = Some(group);
        for signal in state.early.drain(..) {
            // SAFETY: as in `forward`.
            unsafe { libc::kill(-group, signal) };
        }
    }

    /// Writes `chunk` to the caller's `sink`; false when it is gone.
    fn deliver(&self, sink: RawFd, chunk: &[u8]) -> bool {
        self.writes.fetch_add(1, Ordering::AcqRel);
        let written = write_fd(sink, chunk).is_ok();
        self.writes.fetch_add(1, Ordering::AcqRel);
        written
    }

    fn resize(&self) {
        if let Some(master) = &self.master
            && let Some(size) = window_size(libc::STDOUT_FILENO)
        {
            // SAFETY: `size` is a valid winsize; the kernel tells the command with SIGWINCH.
            unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) };
        }
    }
}

/// How a job's command is stopped when the daemon cancels it: SIGTERM to its process group, then
/// SIGKILL after a grace period if it has not ended. The client's reader of the job connection
/// calls [`Stop::stop`]; whoever runs the command calls [`Stop::started`] and [`Stop::ended`]. A
/// stop that comes before the command starts waits for it.
#[derive(Default)]
pub(crate) struct Stop {
    state: Mutex<StopState>,
    /// Whether a stop was ever asked for, by a cancel or a signal, the command over or not.
    asked: AtomicBool,
}

/// Told the command's pid, whether it leads a group, and its filters' pids.
type Announce = dyn FnOnce(libc::pid_t, bool, Vec<libc::pid_t>) + Send;

#[derive(Default)]
struct StopState {
    /// The process to signal, and whether it leads a process group of its own (signal the group,
    /// else the process and its descendants).
    target: Option<(libc::pid_t, bool)>,
    /// A stop asked for before the command started: its grace period.
    pending: Option<Duration>,
    ended: bool,
    /// Told the command's pid and whether it leads a group, once, when it starts.
    announce: Option<Box<Announce>>,
    /// The pids of the command's filters, told with the command's pid.
    filters: Vec<libc::pid_t>,
}

impl StopState {
    fn signal(&self, signal: libc::c_int) {
        if self.ended {
            return;
        }
        match self.target {
            // SAFETY: a negative pid signals that process group; a gone one is ESRCH.
            Some((pid, true)) => unsafe {
                libc::kill(-pid, signal);
            },
            // Not a group of its own (it shares the client's): the process and everything under
            // it, gathered before any is signalled, so none is reparented out of reach first.
            Some((pid, false)) => {
                for pid in tree(pid) {
                    // SAFETY: signals one process; a gone one is ESRCH.
                    unsafe { libc::kill(pid, signal) };
                }
            }
            None => {}
        }
    }
}

impl Stop {
    /// Stops the command: SIGTERM now and SIGKILL after `grace` if it is still running, or SIGKILL
    /// straight away when `grace` is zero.
    pub(crate) fn stop(self: &Arc<Self>, grace: Duration) {
        self.ask();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.target.is_none() {
            state.pending = Some(grace);
            return;
        }
        drop(state);
        self.term_then_kill(grace);
    }

    fn ask(&self) {
        self.asked.store(true, Ordering::Release);
    }

    /// Whether a stop was asked for, which bounds the filters once the command has ended.
    pub(crate) fn asked(&self) -> bool {
        self.asked.load(Ordering::Acquire)
    }

    fn term_then_kill(self: &Arc<Self>, grace: Duration) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if grace.is_zero() {
            state.signal(libc::SIGKILL);
            return;
        }
        state.signal(libc::SIGTERM);
        drop(state);
        let stop = Arc::clone(self);
        thread::spawn(move || {
            thread::sleep(grace);
            stop.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .signal(libc::SIGKILL);
        });
    }

    /// Has `announce` told the command's pid, whether it leads a group, and its filters' pids, when
    /// it starts.
    pub(crate) fn announce(
        &self,
        announce: impl FnOnce(libc::pid_t, bool, Vec<libc::pid_t>) + Send + 'static,
    ) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .announce = Some(Box::new(announce));
    }

    /// The command's filters started as `pids`: told with the command's pid, so the daemon can kill
    /// them should the client die.
    pub(crate) fn filters(&self, pids: Vec<libc::pid_t>) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .filters = pids;
    }

    /// Tells `announce` the command's pid now, if it has not been told yet: before the command is
    /// let run, so the daemon knows what to stop should the client die in between.
    fn announce_now(&self, pid: libc::pid_t, group: bool) {
        let (announce, filters) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.announce.take(), state.filters.clone())
        };
        if let Some(announce) = announce {
            #[cfg(debug_assertions)]
            pause_before_announce();
            announce(pid, group, filters);
        }
    }

    /// The command started as process `pid`, leading a process group of its own when `group`. A
    /// stop asked for earlier is sent now.
    pub(crate) fn started(self: &Arc<Self>, pid: libc::pid_t, group: bool) {
        let pending = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.target = Some((pid, group));
            state.pending.take()
        };
        self.announce_now(pid, group);
        if let Some(grace) = pending {
            self.term_then_kill(grace);
        }
    }

    /// The command has ended: nothing is signalled after this.
    pub(crate) fn ended(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ended = true;
    }
}

/// A test hook, in debug builds only: when `TASKSLASH_TEST_ANNOUNCE_PAUSE` names a path, the client
/// writes that file once the command is forked and then waits `ANNOUNCE_PAUSE` before it tells the
/// daemon the command's pid. A test that waits for the file and then kills the client lands the kill
/// inside the window between fork and announce every time, so a spawn that skips the gate leaves
/// its command running and fails the test.
#[cfg(debug_assertions)]
fn pause_before_announce() {
    const ANNOUNCE_PAUSE: Duration = Duration::from_secs(1);
    if let Some(path) = std::env::var_os("TASKSLASH_TEST_ANNOUNCE_PAUSE") {
        let _ = std::fs::write(path, b"");
        thread::sleep(ANNOUNCE_PAUSE);
    }
}

/// Holds the command between fork and exec until the daemon has been told its pid. The pid is only
/// known once the command is forked, and a client killed between the fork and its `running`
/// message would leave a command the daemon cannot find (on the plain path nothing else holds it).
/// So the forked child writes its pid to a socket and waits; a thread here announces the pid and
/// then lets it go. A client that dies first closes its end, and the child exits without ever
/// running the command. Spawn through [`spawn_gated`], which forks one gated command at a time.
struct Gate {
    /// The parent's copy of the child's end, closed once the child is forked.
    theirs: UnixStream,
    waiter: thread::JoinHandle<()>,
}

impl Gate {
    /// Adds the wait to `command`'s pre-exec steps, after the ones already there (so the child
    /// already leads its group when it is announced), and starts the thread that releases it.
    /// `group`: the child leads a process group of its own (else it shares the client's).
    fn hold(command: &mut Command, stop: &Arc<Stop>, group: bool) -> io::Result<Self> {
        let (mut ours, theirs) = UnixStream::pair()?;
        let fds = (ours.as_raw_fd(), theirs.as_raw_fd());
        // SAFETY: the closure runs in the forked child before exec and only makes
        // async-signal-safe calls (close, getpid, write, read).
        unsafe {
            command.pre_exec(move || {
                let (ours, theirs) = fds;
                // Only the client may hold the other end, so its death reads as EOF here.
                libc::close(ours);
                let pid = libc::getpid().to_ne_bytes();
                // Four bytes into an empty socket buffer are written whole or not at all.
                if libc::write(theirs, pid.as_ptr().cast(), pid.len()) != 4 {
                    return Err(io::Error::last_os_error());
                }
                let mut byte = 0_u8;
                loop {
                    match libc::read(theirs, (&raw mut byte).cast(), 1) {
                        1 => return Ok(()),
                        -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                        -1 => return Err(io::Error::last_os_error()),
                        // The client went away before it could announce the command.
                        _ => return Err(io::Error::from_raw_os_error(libc::ECANCELED)),
                    }
                }
            });
        }
        let stop = Arc::clone(stop);
        let waiter = thread::spawn(move || {
            let mut pid = [0_u8; 4];
            // EOF: the fork failed, and nothing waits on the gate.
            if ours.read_exact(&mut pid).is_ok() {
                stop.announce_now(libc::pid_t::from_ne_bytes(pid), group);
                let _ = ours.write_all(&[1]);
            }
        });
        Ok(Self { theirs, waiter })
    }

    /// Once the spawn has returned: closes the parent's copy of the child's end (so a failed fork
    /// ends the thread's wait) and waits for the thread.
    fn close(self) {
        drop(self.theirs);
        let _ = self.waiter.join();
    }
}

/// Held from a gated command's fork until its gate is closed. A child holds every fd the client
/// had when it forked until it execs, so a gated command forked while another gate was open
/// (`taskslash moon` forks its targets on threads of their own) would hold that gate's sockets
/// while it waits on its own: the other child would miss the client's death, and the other gate's
/// thread could wait on this child's exec. Only gated forks take this lock. Another fork (the
/// `systemd-run --version` that `launch::expands` runs) can still copy an open gate's sockets, but
/// it waits on nothing before its exec, and the exec closes them (they are close-on-exec).
static FORKING: Mutex<()> = Mutex::new(());

/// Spawns `command` held behind a [`Gate`] until `stop` has announced its pid, one gated command
/// at a time in this process, so no held child holds a gate but its own. `group`: the command
/// leads a process group of its own (its pre-exec steps make it one), else it shares the client's.
pub(crate) fn spawn_gated(
    command: &mut Command,
    stop: &Arc<Stop>,
    group: bool,
) -> io::Result<Child> {
    let forking = FORKING.lock().unwrap_or_else(PoisonError::into_inner);
    let gate = Gate::hold(command, stop, group)?;
    let spawned = command.spawn();
    // Both of the gate's ends are closed here, so a fork after this inherits neither.
    gate.close();
    drop(forking);
    spawned
}

fn window_size(fd: RawFd) -> Option<libc::winsize> {
    // SAFETY: TIOCGWINSZ writes one winsize.
    unsafe {
        let mut size = std::mem::zeroed::<libc::winsize>();
        (libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size) == 0).then_some(size)
    }
}

fn termios(fd: RawFd) -> Option<libc::termios> {
    // SAFETY: tcgetattr writes one termios.
    unsafe {
        let mut termios = std::mem::zeroed::<libc::termios>();
        (libc::tcgetattr(fd, &raw mut termios) == 0).then_some(termios)
    }
}

/// The caller's terminal as the client found it, and what it changes while the command runs:
/// raw mode on stdin (the pseudo-terminal path, so each key goes to the command's terminal), or
/// its foreground, lent to the command's group when that asks for it (the pipe path with a terminal
/// on stdin, whose modes are left alone: a pager may save them or set its own). With a filter,
/// [`Caller::drain`] comes between the command's end and the filter's. `Drop` puts it back.
struct Caller {
    saved: Option<libc::termios>,
    raw: bool,
    lends: bool,
    group: Option<libc::pid_t>,
}

impl Caller {
    /// Whether the client's group is the terminal on stdin's foreground.
    fn in_foreground() -> bool {
        // SAFETY: tcgetpgrp and getpgrp only read.
        is_tty(libc::STDIN_FILENO)
            && unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) == libc::getpgrp() }
    }

    /// Whether the command's group is the foreground of a terminal the client may lend.
    fn lent(&self) -> bool {
        // SAFETY: tcgetpgrp only reads; a closed terminal is -1.
        self.lends && self.group == Some(unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) })
    }

    /// Raw mode, on the pseudo-terminal path.
    fn take(&self) {
        if self.raw
            && Self::in_foreground()
            && let Some(saved) = self.saved
        {
            let mut raw = saved;
            // SAFETY: cfmakeraw edits a local copy; tcsetattr applies it to stdin.
            unsafe {
                libc::cfmakeraw(&raw mut raw);
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const raw);
            }
        }
    }

    /// The command was stopped by `signal`. When that was for using the terminal from the
    /// background, and the client's group has it, the command's group gets it and goes on: true.
    fn lend(&self, signal: libc::c_int, stop: &Arc<Stop>) -> bool {
        let Some(group) = self.group else {
            return false;
        };
        if !self.lends || !matches!(signal, libc::SIGTTIN | libc::SIGTTOU) {
            return false;
        }
        // SAFETY: SIGTTOU is blocked, so this never stops the client.
        if Self::in_foreground() && unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, group) } < 0 {
            return false;
        }
        // Already lent when a second process of the command's asked just before it was.
        if !self.lent() {
            return false;
        }
        // SAFETY: continues the command's group.
        unsafe { libc::kill(-group, libc::SIGCONT) };
        // sudo and ssh catch the signal, tidy up and then stop themselves with it. Under a parent
        // that stopped at once, that can come after the SIGCONT, and nothing would tell the client.
        let stop = Arc::clone(stop);
        thread::spawn(move || {
            for nudge in NUDGES {
                thread::sleep(nudge);
                // SAFETY: tcgetpgrp only reads.
                if unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) } != group {
                    return;
                }
                let state = stop.state.lock().unwrap_or_else(PoisonError::into_inner);
                state.signal(libc::SIGCONT);
            }
        });
        true
    }

    /// Takes a lent terminal back for the client's group; false when the command does not have it.
    fn reclaim(&self) -> bool {
        // SAFETY: as in `lend`.
        self.lent() && unsafe { libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpgrp()) == 0 }
    }

    /// The command has ended and its filter has not: on the pseudo-terminal path, a typed Ctrl-C now
    /// signals the client, while Ctrl-Z and Ctrl-\ still do nothing. The rest of raw mode stays, for
    /// the output still to come.
    fn drain(&self) {
        if self.raw
            && Self::in_foreground()
            && let Some(mut modes) = termios(libc::STDIN_FILENO)
        {
            // NOFLSH: the Ctrl-C does not discard output the terminal has yet to show.
            modes.c_lflag |= libc::ISIG | libc::NOFLSH;
            for key in [libc::VSUSP, libc::VQUIT] {
                modes.c_cc[key] = libc::_POSIX_VDISABLE;
            }
            // SAFETY: as in `take`. Not TCSADRAIN, which would wait for a caller slow to read.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw const modes) };
        }
    }

    /// Puts the terminal back as it was found.
    fn give_back(&self) {
        self.reclaim();
        if self.raw
            && let Some(saved) = self.saved
        {
            // SAFETY: as in `take`; restoring a saved termios.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSADRAIN, &raw const saved) };
        }
    }
}

impl Drop for Caller {
    fn drop(&mut self) {
        self.give_back();
    }
}

/// Runs `command` to its end with its output copied to the caller and into `log`, forwarding
/// signals to it and restoring the caller's terminal after; `stop` cancels it. With a `filter`, each
/// output goes through one first. Returns how it ended and the CPU it used in microseconds, its
/// reaped descendants included; an `Err` means it never started. `phases` gets `launch`, `command`
/// and `drain`.
pub(crate) fn run(
    mut command: Command,
    mut log: Option<File>,
    stop: &Arc<Stop>,
    phases: Option<&Phases>,
    filter: Option<&Filter>,
) -> io::Result<(ExitStatus, u64)> {
    let pty = is_tty(libc::STDOUT_FILENO);
    let stdin_tty = is_tty(libc::STDIN_FILENO);
    let mut caller = Caller {
        saved: termios(libc::STDIN_FILENO),
        raw: pty && stdin_tty,
        lends: !pty && stdin_tty,
        group: None,
    };
    // On macOS the terminal call that triggers a stop can already have failed
    // with EINTR. Let the group leader request the loan before that call.
    if cfg!(target_os = "macos") && caller.lends {
        command.env("TASKSLASH_TTY_REQUEST", "SIGTTOU");
    } else {
        command.env_remove("TASKSLASH_TTY_REQUEST");
    }
    let mut sources = Vec::new();
    // Where each source's bytes go: an fd of the caller's, or the pseudo-terminal.
    let mut sinks = Vec::new();
    let master = if pty {
        let (master, slave) = open_pty()?;
        command.stdout(Stdio::from(slave.try_clone()?));
        if stdin_tty {
            command.stdin(Stdio::from(slave.try_clone()?));
        }
        if is_tty(libc::STDERR_FILENO) {
            command.stderr(Stdio::from(slave));
        } else {
            command.stderr(Stdio::piped());
        }
        Some(master)
    } else {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        None
    };
    // SAFETY: the closure runs in the forked child before exec and only makes async-signal-safe
    // calls.
    unsafe {
        command.pre_exec(move || {
            if pty {
                errno(libc::setsid(), ())?;
                errno(libc::ioctl(libc::STDOUT_FILENO, TIOCSCTTY, 0), ())?;
            } else {
                errno(libc::setpgid(0, 0), ())?;
                // Drops a Ctrl-Z from before the line above, which would stop the command here and
                // the client with it, waiting for the exec. The client has it too and forwards it.
                libc::kill(libc::getpid(), libc::SIGCONT);
            }
            clear_signal_mask()
        });
    }
    // One per output: a terminal's stdout and stderr are one unless stderr goes elsewhere.
    let outputs = if pty && is_tty(libc::STDERR_FILENO) {
        1
    } else {
        2
    };
    let filters = filter.map(|filter| filter.start(outputs)).transpose()?;
    if let Some(filters) = &filters {
        stop.filters(filters.iter().map(filter::Running::pid).collect());
    }
    // The stdin copy writes to a master of its own, which outlives the copy loop's.
    let to_master = master.as_ref().map(OwnedFd::try_clone).transpose()?;
    let forwarder = Forwarder::start(master.as_ref().map(OwnedFd::try_clone).transpose()?, stop);
    // After the forwarder, so the gate's thread inherits the held signals.
    let mut child = spawn_gated(&mut command, stop, true)?;
    phases::mark(phases, "launch");
    // The command's copies of the terminal's other end are closed with it, so reading the master
    // ends when the command and what it started are gone.
    drop(command);
    let pid = libc::pid_t::try_from(child.id()).unwrap_or(0);
    forwarder.started(pid);
    stop.started(pid, true);
    caller.group = Some(pid);
    caller.take();

    // A client in the terminal's background would be stopped (SIGTTIN) for reading it.
    if let Some(to_master) = to_master
        && stdin_tty
        && Caller::in_foreground()
    {
        forward_input(to_master);
    }
    if let Some(master) = master {
        sinks.push(libc::STDOUT_FILENO);
        sources.push(master);
    } else if let Some(stdout) = child.stdout.take() {
        sinks.push(libc::STDOUT_FILENO);
        sources.push(stdout.into());
    }
    if let Some(stderr) = child.stderr.take() {
        sinks.push(libc::STDERR_FILENO);
        sources.push(stderr.into());
    }

    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        let done = &done;
        let log = log.as_mut();
        let sinks = &sinks;
        let forwarder = &*forwarder;
        // Nothing is sent: the copy's end closes it.
        let (copying, copied) = mpsc::channel::<()>();
        let pumping = scope.spawn(move || {
            let _copying = copying;
            let deliver = |i: usize, chunk: &[u8]| forwarder.deliver(sinks[i], chunk);
            let Some(filters) = filters else {
                return pump(sources, log, done, deliver);
            };
            let streams = sources.into_iter().zip(filters).enumerate();
            let streams = streams.map(|(i, (source, filter))| {
                let newline = if pty && i == 0 { "\r\n" } else { "\n" };
                filter::Stream::new(source, filter, newline)
            });
            let gone = |i: usize| unread(sinks[i]);
            filter::pump(streams.collect(), log, done, stop, |_, _| {}, deliver, gone);
        });
        let status = wait(pid, &caller, forwarder);
        phases::mark(phases, "command");
        stop.ended();
        forwarder.state().ended = true;
        if caller.reclaim() {
            resume_pipeline();
        }
        done.store(true, Ordering::Release);
        // Only for a filter that is late: until then the keys do nothing.
        if filter.is_some() && copied.recv_timeout(DRAIN * 2) == Err(RecvTimeoutError::Timeout) {
            caller.drain();
        }
        if let Err(panic) = pumping.join() {
            std::panic::resume_unwind(panic);
        }
        phases::mark(phases, "drain");
        status
    })
}

/// Copies the caller's stdin to the command's terminal on a thread of its own, so input the command
/// does not read waits there (as it would on a terminal) without holding up the copy of its
/// output. The thread ends at stdin's end or when the terminal is gone, else with the process.
fn forward_input(to_master: OwnedFd) {
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: `buf` is valid for `buf.len()` bytes.
            let got = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
            match usize::try_from(got) {
                Ok(0) => return,
                Ok(n) => {
                    if write_fd(to_master.as_raw_fd(), &buf[..n]).is_err() {
                        return;
                    }
                }
                Err(_) if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
}

/// Continue the client's group after taking the terminal back from the command.
fn resume_pipeline() {
    #[cfg(target_os = "macos")]
    let waiting = waiting_shell();
    // SAFETY: signals our own group, including any pager stopped for terminal input.
    if unsafe { libc::kill(0, libc::SIGCONT) } == 0 {
        #[cfg(target_os = "macos")]
        if let Some((parent, peers)) = waiting {
            wake_shell(parent, &peers);
        }
    }
}

/// XNU records a continued child for waitpid but does not wake a parent waiting
/// for it. If the shell sees our exit first, it can report the whole pipeline
/// stopped even though the pager is running. Only wake a job-control parent with
/// a stopped child in this pipeline. Bash blocks SIGCHLD while waiting.
#[cfg(target_os = "macos")]
fn waiting_shell() -> Option<(libc::pid_t, Vec<libc::pid_t>)> {
    // SAFETY: these calls only read process IDs.
    let (parent, session, group) = unsafe { (libc::getppid(), libc::getsid(0), libc::getpgrp()) };
    if parent <= 1 || session <= 0 {
        return None;
    }
    // A nested interactive shell leads its own group within the outer session.
    let shell = Process::read(parent)?;
    if shell.session != session || shell.group == group || shell.dead {
        return None;
    }
    let peers: Vec<_> = crate::proc::group_members(group)
        .into_iter()
        .filter(|&pid| {
            crate::proc::info(pid).is_some_and(|peer| {
                peer.ppid == parent
                    && peer.pgid == group
                    && peer.state == crate::proc::State::Stopped
            })
        })
        .collect();
    (!peers.is_empty()).then_some((parent, peers))
}

/// Give the shell a chance to collect the continuation before our exit can
/// overtake it. A parent may ignore SIGWINCH or never request WCONTINUED.
#[cfg(target_os = "macos")]
fn wake_shell(parent: libc::pid_t, peers: &[libc::pid_t]) {
    // SAFETY: only notify the same parent that owns the stopped pipeline.
    if unsafe { libc::getppid() != parent || libc::kill(parent, libc::SIGWINCH) != 0 } {
        return;
    }
    let start = std::time::Instant::now();
    while peers.iter().copied().any(continuation_pending) && start.elapsed() < DRAIN {
        thread::park_timeout(Duration::from_micros(250));
    }
}

/// XNU clears P_CONTINUED when waitpid reports the continuation. libproc's
/// BSD info omits this flag, so read the sysctl record from <sys/proc.h>.
#[cfg(target_os = "macos")]
fn continuation_pending(pid: libc::pid_t) -> bool {
    const P_CONTINUED: libc::c_int = 0x80;
    // kinfo_proc starts with extern_proc. Only its prefix through p_pid is
    // needed. Leave room for the rest and fail open on a layout mismatch.
    #[repr(C)]
    struct Record {
        start: libc::timeval,
        vmspace: usize,
        sigacts: usize,
        flags: libc::c_int,
        status: libc::c_char,
        pid: libc::pid_t,
        rest: [u8; 1024],
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    // SAFETY: Record contains only integers, and sysctl receives its full size
    // and the four elements of mib. A vanished process returns zero bytes.
    unsafe {
        let mut record = std::mem::zeroed::<Record>();
        let mut size = size_of::<Record>();
        let result = libc::sysctl(
            mib.as_mut_ptr(),
            4,
            (&raw mut record).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        );
        result == 0
            && size >= std::mem::offset_of!(Record, rest)
            && record.pid == pid
            && record.flags & P_CONTINUED != 0
    }
}

/// A process, as `/proc/<pid>/stat` tells it on Linux and libproc with `getsid` on macOS.
struct Process {
    stopped: bool,
    /// Over, and only waiting to be reaped.
    dead: bool,
    parent: libc::pid_t,
    group: libc::pid_t,
    session: libc::pid_t,
}

impl Process {
    #[cfg(target_os = "linux")]
    fn read(pid: libc::pid_t) -> Option<Self> {
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        let stat = String::from_utf8_lossy(&stat);
        // The name before the last ")" may hold anything.
        let fields: Vec<_> = stat.rsplit_once(") ")?.1.split_whitespace().collect();
        let number = |i: usize| fields.get(i)?.parse::<libc::pid_t>().ok();
        Some(Self {
            // A dead main thread with others still running is not the process's end.
            dead: matches!(fields[..], ["Z" | "X", ..]) && number(17)? <= 1,
            stopped: fields[0] == "T",
            parent: number(1)?,
            group: number(2)?,
            session: number(3)?,
        })
    }

    /// macOS has no form of Linux's thread check: it makes a process a zombie only once every
    /// thread has ended, so a main thread that ended while others run reads as live on both.
    /// `getsid` fails on a zombie there, so a zombie's session is its group's, else its parent's.
    #[cfg(target_os = "macos")]
    fn read(pid: libc::pid_t) -> Option<Self> {
        let info = crate::proc::info(pid)?;
        let dead = info.state == crate::proc::State::Zombie;
        let candidates = if dead {
            [pid, info.pgid, info.ppid]
        } else {
            [pid; 3]
        };
        // SAFETY: getsid only reads; a process that is gone is -1.
        let session = candidates
            .into_iter()
            .map(|pid| unsafe { libc::getsid(pid) })
            .find(|&session| session >= 0)
            .unwrap_or(-1);
        if session < 0 && !dead {
            return None;
        }
        Some(Self {
            dead,
            stopped: info.state == crate::proc::State::Stopped,
            parent: info.ppid,
            group: info.pgid,
            session,
        })
    }
}

/// Whether the client's process group is orphaned, by the kernel's rule: no live member has a parent
/// in another group of the same session, which is where a shell that could continue it would be.
/// False when `/proc` does not tell.
#[cfg(target_os = "linux")]
fn orphaned() -> bool {
    // SAFETY: these only read.
    let (pid, own, session) = unsafe { (libc::getpid(), libc::getpgrp(), libc::getsid(0)) };
    // Either is 0 when its leader is outside this pid namespace; `/proc` may be another's.
    if own <= 0
        || session <= 0
        || std::fs::read_link("/proc/self").ok() != Some(pid.to_string().into())
    {
        return false;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    !held_by_a_shell(
        entries
            .flatten()
            .filter_map(|entry| Process::read(entry.file_name().to_str()?.parse().ok()?)),
        own,
        session,
    )
}

/// As on Linux, with the group's members from libproc. No pid namespace check: macOS has none.
#[cfg(target_os = "macos")]
fn orphaned() -> bool {
    // SAFETY: these only read.
    let (own, session) = unsafe { (libc::getpgrp(), libc::getsid(0)) };
    if own <= 0 || session <= 0 {
        return false;
    }
    !held_by_a_shell(
        crate::proc::group_members(own)
            .into_iter()
            .filter_map(Process::read),
        own,
        session,
    )
}

/// Whether a live member of group `own` among `processes` has a parent in another group of
/// `session`.
fn held_by_a_shell(
    processes: impl Iterator<Item = Process>,
    own: libc::pid_t,
    session: libc::pid_t,
) -> bool {
    processes
        .filter(|member| member.group == own && !member.dead && member.parent > 0)
        // SAFETY: getsid and getpgid only read; a process that is gone is -1.
        .any(|member| unsafe {
            libc::getsid(member.parent) == session
                // A parent in the group that cannot be read may have one outside it.
                && (libc::getpgid(member.parent) != own || Process::read(member.parent).is_none())
        })
}

/// Whether the terminal may still come back to the client's group with no shell to hand it over: it
/// is with that group, or with one started from it (another run's command). True as well when the
/// foreground's leader is gone: the run that lent it the terminal may be taking it back.
fn foreground_may_return() -> bool {
    // SAFETY: these only read; a closed terminal is -1.
    let (mut pid, own, session) = unsafe {
        (
            libc::tcgetpgrp(libc::STDIN_FILENO),
            libc::getpgrp(),
            libc::getsid(0),
        )
    };
    if pid < 0 {
        return false;
    }
    loop {
        match Process::read(pid) {
            None => return true,
            Some(process) if process.group == own => return true,
            Some(process) if process.session != session || pid == session => return false,
            Some(process) => pid = process.parent,
        }
    }
}

/// Whether the leader of the terminal's foreground is stopped. After a Ctrl-Z in a nested run that can
/// be one under the client's own command, waiting for the client to continue it.
fn foreground_is_stopped() -> bool {
    // SAFETY: tcgetpgrp only reads; a closed terminal is -1.
    let leader = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
    Process::read(leader).is_some_and(|leader| leader.stopped)
}

/// Whether the child `pid` has one of the `changes` to report, which it keeps.
fn reports(pid: libc::pid_t, changes: libc::c_int) -> bool {
    // SAFETY: fills a local siginfo, whose pid stays 0 while there is nothing to report.
    unsafe {
        let mut info = std::mem::zeroed::<libc::siginfo_t>();
        let flags = changes | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid.cast_unsigned(), &raw mut info, flags) < 0
            || info.si_pid() != 0
    }
}

/// Whether the child `pid` has ended, leaving it to be reaped.
fn has_ended(pid: libc::pid_t) -> bool {
    reports(pid, libc::WEXITED)
}

/// The command `pid` stopped with `signal` for want of a terminal the client cannot lend now.
/// Returns when it is to be continued: after a stop of the client (its whole group when `group`),
/// or, in an orphaned group, where the kernel drops that stop, once the terminal may be free. False
/// when it will never be.
fn wait_for_terminal(
    pid: libc::pid_t,
    signal: libc::c_int,
    group: bool,
    forwarder: &Forwarder,
) -> bool {
    if !orphaned() {
        // An `fg` while `/proc` was read: the command asks again, and gets it.
        if Caller::in_foreground() {
            return true;
        }
        // Still asking for the terminal, so an outer `taskslash run` can lend it.
        suspend(signal, group);
        // A SIGHUP that came meanwhile reaches the command before it is continued and asks again.
        forwarder.settle();
        return true;
    }
    if !foreground_may_return() {
        return false;
    }
    loop {
        thread::sleep(DRAIN);
        if forwarder.stop.asked()
            || has_ended(pid)
            || Caller::in_foreground()
            || foreground_is_stopped()
            || !foreground_may_return()
        {
            return true;
        }
    }
}

/// Says why the command was hung up. It waits a moment for that to be written, not for ever: the
/// run has to end when nobody reads its stderr.
fn say_hung_up() {
    let (writing, written) = mpsc::channel::<()>();
    thread::spawn(move || {
        let _writing = writing;
        // Past std's lock on stderr, which a stuck write would keep from everyone else.
        let _ = write_fd(
            libc::STDERR_FILENO,
            b"taskslash: the command wanted the terminal, and nothing can bring this run to the foreground: hanging it up\n",
        );
    });
    let _ = written.recv_timeout(Duration::from_secs(1));
}

/// Waits for `pid` to end. When it stops for want of the terminal, it gets it if the client's group
/// has it. When it stops otherwise (Ctrl-Z), the client gives the terminal back and stops its own
/// group the same way; when continued, it continues the command. When it wants a terminal that
/// nothing can bring to the client's group, it is hung up, and killed if it asks again. Also returns
/// the CPU the command used in microseconds, from its rusage at the reap, which counts the children
/// it reaped.
fn wait(pid: libc::pid_t, caller: &Caller, forwarder: &Forwarder) -> io::Result<(ExitStatus, u64)> {
    let mut hung_up = false;
    let mut late_hangups = LATE_HANGUPS;
    loop {
        let mut status = 0;
        // SAFETY: an all-zero rusage is valid.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: waits for our own child; `status` and `usage` are written.
        let reaped = unsafe { libc::wait4(pid, &raw mut status, libc::WUNTRACED, &raw mut usage) };
        if reaped < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        if libc::WIFSTOPPED(status) {
            let signal = libc::WSTOPSIG(status);
            if caller.lend(signal, &forwarder.stop) {
                continue;
            }
            let tty = is_tty(libc::STDIN_FILENO);
            let piped = forwarder.master.is_none();
            let asks = piped && tty && matches!(signal, libc::SIGTTIN | libc::SIGTTOU);
            if asks && hung_up {
                if late_hangups > 0 {
                    late_hangups -= 1;
                    forwarder.forward(libc::SIGHUP);
                    // SAFETY: continues the command's group.
                    unsafe { libc::kill(-pid, libc::SIGCONT) };
                    continue;
                }
                // SAFETY: kills the command's group.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                continue;
            }
            // With the terminal lent, the keys go to the command alone, and so does what continues it.
            let shared = piped && !caller.lent();
            caller.give_back();
            if shared {
                forwarder.settle();
            }
            let mut state = forwarder.state();
            // The command went on (and may have ended) before the client stopped: the shell continued
            // the job, and a stop now would come after that.
            if shared && reports(pid, libc::WCONTINUED | libc::WEXITED) {
                continue;
            }
            // After a Ctrl-Z that came to the client the rest of its group has had it too. A second
            // SIGTSTP while less handles the first would stop less again after `fg`.
            let told = std::mem::take(&mut state.suspended);
            drop(state);
            // Stops the client the way the command was stopped: its whole group (a shell's job)
            // under job control, else itself. It returns once continued.
            let mut hang_up = false;
            if asks {
                hang_up = !wait_for_terminal(pid, signal, !told, forwarder);
            } else if piped && (tty || signal == libc::SIGTSTP) {
                suspend(libc::SIGTSTP, tty && !told);
            } else {
                // SAFETY: signals the client's own group, or the client.
                unsafe {
                    if tty {
                        libc::kill(0, libc::SIGTSTP);
                    } else {
                        libc::kill(libc::getpid(), libc::SIGSTOP);
                    }
                }
            }
            // On macOS the SIGCONT that continued the client goes to a thread of its own. It is passed
            // on before the command goes on, or it could come after the next Ctrl-Z and undo it.
            #[cfg(target_os = "macos")]
            forwarder.catch_up();
            caller.take();
            if hang_up {
                hung_up = true;
                forwarder.forward(libc::SIGHUP);
            }
            // SAFETY: continues the command's group.
            unsafe { libc::kill(-pid, libc::SIGCONT) };
            if hang_up {
                say_hung_up();
            }
            continue;
        }
        return Ok((ExitStatus::from_raw(status), cpu_usec(&usage)));
    }
}

/// The user and system CPU of `usage`, in microseconds.
fn cpu_usec(usage: &libc::rusage) -> u64 {
    let usec = |t: libc::timeval| {
        u64::try_from(t.tv_sec).unwrap_or(0) * 1_000_000 + u64::try_from(t.tv_usec).unwrap_or(0)
    };
    usec(usage.ru_utime) + usec(usage.ru_stime)
}

/// How many times a hung-up command that asks for the terminal again is hung up once more before it
/// is killed. macOS can hand a stopped process a SIGHUP after the SIGCONT sent after it, so a nested
/// `taskslash run` may continue its own command before it has the SIGHUP to pass on; that command
/// then asks once more, and dies of the second SIGHUP. Linux hands them over in order.
#[cfg(target_os = "linux")]
const LATE_HANGUPS: u8 = 0;
#[cfg(target_os = "macos")]
const LATE_HANGUPS: u8 = 1;

/// A pseudo-terminal with the caller's stdout's settings and window size: (master, slave), both
/// close-on-exec.
fn open_pty() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut master = -1;
    let mut slave = -1;
    let mut settings = termios(libc::STDOUT_FILENO);
    let mut size = window_size(libc::STDOUT_FILENO);
    // `*mut`: macOS takes them so, and Linux takes `*const`, which a `*mut` becomes.
    let settings: *mut libc::termios = settings
        .as_mut()
        .map_or(std::ptr::null_mut(), std::ptr::from_mut);
    let size: *mut libc::winsize = size
        .as_mut()
        .map_or(std::ptr::null_mut(), std::ptr::from_mut);
    // SAFETY: openpty writes two fds; the settings and size are valid or null.
    let opened = unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            settings,
            size,
        )
    };
    errno(opened, ())?;
    // SAFETY: openpty returned two open fds that nothing else owns.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        // SAFETY: sets a flag on an fd we own.
        let set = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        errno(set, ())?;
    }
    Ok((master, slave))
}

#[cfg(test)]
mod tests {
    use super::{Stop, pump, spawn_gated};
    use std::io::{BufRead, BufReader};
    use std::os::fd::{FromRawFd, OwnedFd};
    use std::process::{Command, Stdio};
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    #[cfg(target_os = "macos")]
    #[test]
    fn a_full_wake_pipe_keeps_the_continue_and_latest_barrier() {
        use std::fs::File;
        use std::io::Write;
        use std::os::fd::AsRawFd;

        let mut ends = [0; 2];
        // SAFETY: pipe initializes both descriptors, each taken once, and fcntl sets flags.
        let (mut read, mut write) = unsafe {
            assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
            assert_eq!(libc::fcntl(ends[1], libc::F_SETFL, libc::O_NONBLOCK), 0);
            (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1]))
        };
        while write.write_all(b"x").is_ok() {}
        assert_eq!(
            write.write_all(b"x").unwrap_err().raw_os_error(),
            Some(libc::EAGAIN)
        );
        let events = super::Continues::new();
        events.notify(write.as_raw_fd(), None);
        events.notify(write.as_raw_fd(), Some(7));
        events.notify(write.as_raw_fd(), Some(8));
        assert_eq!(events.take(&mut read).unwrap(), (true, 8));
        assert_eq!(events.take(&mut read).unwrap(), (false, 0));
    }

    /// Whether `pid` is gone, or a zombie nobody has reaped yet.
    fn gone(pid: &str) -> bool {
        crate::proc::info(pid.parse().unwrap())
            .is_none_or(|info| info.state == crate::proc::State::Zombie)
    }

    /// A pipe with `bytes` written into it and its write end closed: its read end.
    fn ended_pipe(bytes: &[u8]) -> OwnedFd {
        let mut fds = [0; 2];
        // SAFETY: pipe writes two fds into `fds`.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: both fds are open and ours alone.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let mut write = std::fs::File::from(write);
        std::io::Write::write_all(&mut write, bytes).unwrap();
        read
    }

    #[test]
    fn the_copy_ends_when_every_output_has_ended_before_the_command_is_reaped() {
        // `done` is never set: the waiter has not seen the exit yet. Before, this polled no fds
        // for 100 ms at a time until `done`, so it never returned here.
        let (sent, got) = mpsc::channel();
        thread::spawn(move || {
            let done = AtomicBool::new(false);
            let mut copied = vec![Vec::new(), Vec::new()];
            pump(
                vec![ended_pipe(b"out"), ended_pipe(b"err")],
                None,
                &done,
                |i, chunk| {
                    copied[i].extend_from_slice(chunk);
                    true
                },
            );
            let _ = sent.send(copied);
        });
        let copied = got
            .recv_timeout(Duration::from_secs(5))
            .expect("the copy waited for done with every output at its end");
        assert_eq!(copied, [b"out".to_vec(), b"err".to_vec()]);
    }

    #[test]
    fn the_command_does_not_run_until_its_pid_is_announced() {
        // Before, the pid was announced after the spawn returned, so the command could already have
        // run (and its client have died) by then; a client killed there left a command nobody knew.
        let dir = std::env::temp_dir().join(format!("tk-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("ran");
        let stop = Arc::new(Stop::default());
        let ran_first = Arc::new(Mutex::new(None));
        {
            let (ran_first, marker) = (Arc::clone(&ran_first), marker.clone());
            stop.announce(move |pid, group, _| {
                assert!(group);
                assert!(pid > 1);
                thread::sleep(Duration::from_millis(300));
                *ran_first.lock().unwrap() = Some(marker.exists());
            });
        }
        let mut command = Command::new("touch");
        command
            .arg(&marker)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let spawned = spawn_gated(&mut command, &stop, true);
        assert!(spawned.unwrap().wait().unwrap().success());
        assert_eq!(
            *ran_first.lock().unwrap(),
            Some(false),
            "the command ran before it was announced, or was never announced"
        );
        assert!(marker.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gated_commands_forked_on_threads_of_their_own_are_forked_one_at_a_time() {
        // A command forked while another's gate is open holds that gate's sockets until it execs,
        // so the other could miss its client's death. Each announce here takes 200 ms; when the
        // second fork waited for the first gate to close, the two never overlap.
        let spans = Arc::new(Mutex::new(Vec::new()));
        let spawn = |delay: Duration| {
            let spans = Arc::clone(&spans);
            thread::spawn(move || {
                thread::sleep(delay);
                let stop = Arc::new(Stop::default());
                let held = Arc::clone(&spans);
                stop.announce(move |_, group, _| {
                    assert!(!group);
                    let from = Instant::now();
                    thread::sleep(Duration::from_millis(200));
                    held.lock().unwrap().push((from, Instant::now()));
                });
                let mut command = Command::new("true");
                command.stdin(Stdio::null());
                let child = spawn_gated(&mut command, &stop, false);
                assert!(child.unwrap().wait().unwrap().success());
            })
        };
        let first = spawn(Duration::ZERO);
        let second = spawn(Duration::from_millis(50));
        first.join().unwrap();
        second.join().unwrap();
        let mut spans = spans.lock().unwrap().clone();
        spans.sort();
        assert_eq!(spans.len(), 2, "both commands were announced");
        assert!(
            spans[1].0 >= spans[0].1,
            "the second command was forked while the first one's gate was open"
        );
    }

    #[test]
    fn a_stop_without_a_group_kills_the_process_and_what_it_started() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 600 & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild = line.trim().to_owned();
        let stop = Arc::new(Stop::default());
        stop.started(libc::pid_t::try_from(child.id()).unwrap(), false);
        stop.stop(Duration::ZERO);
        let status = child.wait().unwrap();
        stop.ended();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9)
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(&grandchild) {
            assert!(
                Instant::now() < deadline,
                "sleep {grandchild} outlived the stop"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}
