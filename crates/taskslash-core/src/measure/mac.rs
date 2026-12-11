//! Reading a process group, or the process tree under a pid, on macOS: pids from
//! `proc_listpgrppids` or `proc_listchildpids`, each one's counters from
//! `proc_pid_rusage(RUSAGE_INFO_V2)`.

use super::group::Usage;
use std::mem::MaybeUninit;

/// The Mach timebase, ticks to nanoseconds as `(numer, denom)`; 1/1 if the call fails.
#[expect(
    deprecated,
    reason = "libc points at the mach2 crate; this one call is enough"
)]
pub fn timebase() -> (u32, u32) {
    let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: `info` is a valid local the kernel fills in.
    let status = unsafe { libc::mach_timebase_info(&raw mut info) };
    if status != 0 || info.numer == 0 || info.denom == 0 {
        return (1, 1);
    }
    (info.numer, info.denom)
}

/// `(pid, usage)` of each process in group `pgid` now. Empty when the group is gone; a process
/// that exits between the listing and its reading is left out.
pub fn read_group(pgid: u32) -> Vec<(u32, Usage)> {
    let Ok(pgid) = libc::pid_t::try_from(pgid) else {
        return Vec::new();
    };
    // SAFETY: `buffer` has room for `bytes` bytes; the call returns how many pids it wrote.
    let pids = list(|buffer, bytes| unsafe { libc::proc_listpgrppids(pgid, buffer, bytes) });
    read_all(pids)
}

/// `(pid, usage)` of `root` and every process under it now, children found with
/// `proc_listchildpids` from `root` down. Empty when `root` is gone; a process reparented out of
/// the tree (a double fork) is not under it, and one that exits mid-walk is left out.
pub fn read_tree(root: u32) -> Vec<(u32, Usage)> {
    let Ok(root) = libc::pid_t::try_from(root) else {
        return Vec::new();
    };
    let mut pids = vec![root];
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
    read_all(pids)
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

fn read_all(pids: Vec<libc::pid_t>) -> Vec<(u32, Usage)> {
    pids.into_iter()
        .filter_map(|pid| Some((u32::try_from(pid).ok()?, usage(pid)?)))
        .collect()
}

fn usage(pid: libc::pid_t) -> Option<Usage> {
    let mut info = MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: `info` has room for the V2 record the flavour asks for; it is read only on success.
    let info = unsafe {
        let status = libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast());
        if status != 0 {
            return None;
        }
        info.assume_init()
    };
    Some(Usage {
        start: info.ri_proc_start_abstime,
        cpu_ticks: info.ri_user_time.saturating_add(info.ri_system_time),
        child_ticks: info
            .ri_child_user_time
            .saturating_add(info.ri_child_system_time),
        footprint: info.ri_phys_footprint,
        written: info.ri_diskio_byteswritten,
    })
}

#[cfg(test)]
mod tests {
    use super::read_tree;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn the_tree_reading_sees_a_busy_child_of_its_root() {
        // A shell whose child spins; the shell prints the child's pid and only waits.
        let mut parent = Command::new("/bin/sh")
            .args(["-c", "yes > /dev/null & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("start sh");
        let root = parent.id();
        let mut line = String::new();
        BufReader::new(parent.stdout.take().expect("stdout"))
            .read_line(&mut line)
            .expect("read the child's pid");
        let child: u32 = line.trim().parse().expect("a pid");
        thread::sleep(Duration::from_millis(500));
        let sample = read_tree(root);
        // Killed whatever the reading found, so a failing test leaves nothing spinning.
        // SAFETY: a plain kill of a pid this test started.
        unsafe { libc::kill(libc::pid_t::try_from(child).unwrap_or(0), libc::SIGKILL) };
        parent.kill().ok();
        parent.wait().ok();
        assert!(sample.iter().any(|&(pid, _)| pid == root), "{sample:?}");
        let (_, usage) = sample
            .iter()
            .find(|&&(pid, _)| pid == child)
            .unwrap_or_else(|| panic!("no child {child} in {sample:?}"));
        assert!(usage.cpu_ticks > 0, "{sample:?}");
        // The test process (the root's parent) is not in its tree.
        assert!(sample.iter().all(|&(pid, _)| pid != std::process::id()));
    }
}
