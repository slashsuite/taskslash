//! Reading a process group on macOS: its pids from `proc_listpgrppids`, each one's counters from
//! `proc_pid_rusage(RUSAGE_INFO_V2)`.

use super::group::Usage;
use std::mem::MaybeUninit;

/// The Mach timebase, ticks to nanoseconds as `(numer, denom)`; 1/1 if the call fails.
pub fn timebase() -> (u32, u32) {
    let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: `info` is a valid local the kernel fills in.
    let status = unsafe {
        #[expect(
            deprecated,
            reason = "libc points at the mach2 crate; this one call is enough"
        )]
        libc::mach_timebase_info(&raw mut info)
    };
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
    let mut pids: Vec<libc::pid_t> = vec![0; 256];
    loop {
        let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(0);
        // SAFETY: `pids` has room for `bytes` bytes; the call returns how many pids it wrote.
        let n = unsafe { libc::proc_listpgrppids(pgid, pids.as_mut_ptr().cast(), bytes) };
        let Ok(n) = usize::try_from(n) else {
            return Vec::new();
        };
        if n < pids.len() {
            pids.truncate(n);
            break;
        }
        // Full: there may be more, so ask again with twice the room.
        pids.resize(pids.len() * 2, 0);
    }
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
