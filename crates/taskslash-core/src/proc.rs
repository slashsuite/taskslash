//! Reading processes: one process's state, parent, group and start time, and on macOS the pids
//! under a process or in a process group. Linux reads `/proc`; macOS asks libproc.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;

#[cfg(target_os = "linux")]
pub(crate) use linux::{group_members, info, tree};
#[cfg(target_os = "macos")]
pub(crate) use mac::{group_members, info, list, tree};

/// What a process is doing, as far as stopping it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Running,
    /// Stopped by a signal (SIGSTOP, SIGTSTP) or a tracer.
    Stopped,
    /// Ended, its parent yet to reap it.
    Zombie,
}

/// One process, read now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Info {
    pub state: State,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the tests read the parent")
    )]
    pub ppid: libc::pid_t,
    pub pgid: libc::pid_t,
    /// When it started, to tell it from a later process given the same pid: clock ticks after boot
    /// on Linux, microseconds after the epoch on macOS.
    pub since: Option<u64>,
}

#[cfg(test)]
mod tests;
