//! The macOS half: `proc_pidinfo(PROC_PIDTBSDINFO)`, `proc_listchildpids` and
//! `proc_listpgrppids`.

use super::{Info, State};
use std::mem::MaybeUninit;

/// `pid` read from its `proc_bsdinfo`; `None` when there is no such process or the kernel wrote
/// less than the whole record.
pub(crate) fn info(pid: libc::pid_t) -> Option<Info> {
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    let mut bsd = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    // A non-zero arg asks for a zombie too, which the kernel otherwise reports as no process.
    // SAFETY: `bsd` has room for `size` bytes; it is read only when the kernel wrote all of them.
    let bsd = unsafe {
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            1,
            bsd.as_mut_ptr().cast(),
            size,
        );
        if written != size {
            return None;
        }
        bsd.assume_init()
    };
    let state = match bsd.pbi_status {
        libc::SZOMB => State::Zombie,
        libc::SSTOP => State::Stopped,
        _ => State::Running,
    };
    Some(Info {
        state,
        ppid: libc::pid_t::try_from(bsd.pbi_ppid).ok()?,
        pgid: libc::pid_t::try_from(bsd.pbi_pgid).ok()?,
        since: bsd
            .pbi_start_tvsec
            .checked_mul(1_000_000)
            .and_then(|us| us.checked_add(bsd.pbi_start_tvusec)),
    })
}

/// Every process in process group `pgid` now, zombies included.
pub(crate) fn group_members(pgid: libc::pid_t) -> Vec<libc::pid_t> {
    // SAFETY: `buffer` has room for `bytes` bytes; the call returns how many pids it wrote.
    list(|buffer, bytes| unsafe { libc::proc_listpgrppids(pgid, buffer, bytes) })
}

/// `pid` and every process under it, children found with `proc_listchildpids` from `pid` down,
/// each once. A process reparented out of the tree (a double fork) is not under it.
pub(crate) fn tree(pid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut pids = vec![pid];
    let mut next = 0;
    while let Some(&parent) = pids.get(next) {
        next += 1;
        // SAFETY: `buffer` has room for `bytes` bytes; the call returns how many pids it wrote.
        let children =
            list(|buffer, bytes| unsafe { libc::proc_listchildpids(parent, buffer, bytes) });
        // A pid already listed is a reused pid seen twice mid-walk; it is walked once.
        for child in children {
            if child > 0 && !pids.contains(&child) {
                pids.push(child);
            }
        }
    }
    pids
}

/// The pids a `proc_list*pids` call writes, given the buffer and its size in bytes; empty on an
/// error.
fn list(call: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int) -> Vec<libc::pid_t> {
    let mut pids: Vec<libc::pid_t> = vec![0; 256];
    loop {
        let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(0);
        let Ok(n) = usize::try_from(call(pids.as_mut_ptr().cast(), bytes)) else {
            return Vec::new();
        };
        if n < pids.len() {
            pids.truncate(n);
            return pids;
        }
        // Full: there may be more, so ask again with twice the room.
        pids.resize(pids.len() * 2, 0);
    }
}
