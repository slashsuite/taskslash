//! The real sampler on macOS, over `sysctl` and the Mach host calls. macOS has no pressure stall
//! figures and no per-disk counters to read without privileges. CPU pressure is a stand-in from the
//! load average over capacity ([`load_pressure`]: `some avg10` from the 1 minute load, `some avg60`
//! from the 5 minute load, `full` 0); it lags a burst, since the 1 minute load is a decaying average,
//! and it counts runnable threads, not stalled time. IO pressure is 0, the disk list is empty, and
//! memory pressure is the kernel's own level, mapped onto `some avg10`.

use super::{
    Cpu, Io, MOUNTS_EVERY, MachineSampler, MachineSnapshot, Memory, Mount, capacity, load_pressure,
    one_per_device, round, statvfs,
};
use crate::procfs::{self, Pressure};
use std::ffi::CStr;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

/// The sampler over `sysctl`, `host_processor_info` and `host_statistics64`.
#[derive(Debug)]
pub struct MacSampler {
    threads: usize,
    performance: Option<usize>,
    efficiency: Option<usize>,
    total_mib: u64,
    mount_paths: Vec<PathBuf>,
    /// Each CPU's busy and total ticks at the last sample.
    previous: Option<Vec<(u64, u64)>>,
    mounts: Vec<Mount>,
    mounts_read: Option<Instant>,
}

impl MacSampler {
    /// Reads the CPU counts, which core kinds there are, the memory size, and which mounts to
    /// watch (`$HOME`, `$TMPDIR` and `/tmp`, one per file system).
    #[must_use]
    pub fn new() -> Self {
        let count = |name: &CStr| sysctl::<i32>(name).and_then(|n| usize::try_from(n).ok());
        // `hw.perflevel0` is the fastest kind; a chip with one kind has `hw.nperflevels` 1.
        let (performance, efficiency) = if count(c"hw.nperflevels").is_some_and(|n| n >= 2) {
            (
                count(c"hw.perflevel0.physicalcpu"),
                count(c"hw.perflevel1.physicalcpu"),
            )
        } else {
            (None, None)
        };
        let wanted = ["HOME", "TMPDIR"]
            .iter()
            .filter_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .chain([PathBuf::from("/tmp")]);
        Self {
            threads: count(c"hw.logicalcpu").unwrap_or(1),
            performance,
            efficiency,
            total_mib: sysctl::<u64>(c"hw.memsize").unwrap_or(0) >> 20,
            mount_paths: one_per_device(wanted),
            previous: None,
            mounts: Vec::new(),
            mounts_read: None,
        }
    }
}

impl Default for MacSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl MachineSampler for MacSampler {
    fn sample(&mut self) -> MachineSnapshot {
        let now = Instant::now();
        let ticks = cpu_ticks();
        let busy = match (&self.previous, &ticks) {
            (Some(before), Some(after)) => busy_share(before, after),
            _ => 0.0,
        };
        if ticks.is_some() {
            self.previous = ticks;
        }
        if self
            .mounts_read
            .is_none_or(|at| now.duration_since(at) >= MOUNTS_EVERY)
        {
            self.mounts = self.mount_paths.iter().filter_map(|p| statvfs(p)).collect();
            self.mounts_read = Some(now);
        }
        let (swap_total_mib, swap_free_mib) = sysctl::<libc::xsw_usage>(c"vm.swapusage")
            .map_or((0, 0), |s| (s.xsu_total >> 20, s.xsu_avail >> 20));
        let load = load();
        let capacity = capacity(self.threads, self.performance, self.efficiency);
        MachineSnapshot {
            sampled_at: procfs::rfc3339(SystemTime::now()),
            cpu: Cpu {
                threads: self.threads,
                threads_online: self.threads,
                busy: round(busy, 3),
                pressure: Pressure {
                    some_avg10: load_pressure(load[0], capacity),
                    some_avg60: load_pressure(load[1], capacity),
                    ..Pressure::default()
                },
                capacity,
                performance_cores: self.performance,
                efficiency_cores: self.efficiency,
            },
            memory: Memory {
                total_mib: self.total_mib,
                available_mib: available_mib().unwrap_or(self.total_mib),
                swap_total_mib,
                swap_free_mib,
                pressure: Pressure {
                    some_avg10: pressure(sysctl::<i32>(c"kern.memorystatus_vm_pressure_level")),
                    ..Pressure::default()
                },
            },
            io: Io {
                pressure: Pressure::default(),
                disks: Vec::new(),
            },
            mounts: self.mounts.clone(),
            load,
        }
    }
}

/// The kernel's memory pressure level as `some avg10`: normal 0, warn 10, critical 50. Admission
/// holds at warn; an unknown level reads as normal.
fn pressure(level: Option<i32>) -> f64 {
    match level {
        Some(2) => 10.0,
        Some(4) => 50.0,
        _ => 0.0,
    }
}

/// The busy share of every CPU between two readings of (busy, total) ticks.
fn busy_share(before: &[(u64, u64)], after: &[(u64, u64)]) -> f64 {
    let (busy, total) = before.iter().zip(after).fold((0, 0), |(b, t), (old, new)| {
        (
            b + new.0.saturating_sub(old.0),
            t + new.1.saturating_sub(old.1),
        )
    });
    if total == 0 {
        0.0
    } else {
        (busy as f64 / total as f64).clamp(0.0, 1.0)
    }
}

/// Each CPU's (busy, total) ticks since boot, from `host_processor_info`.
fn cpu_ticks() -> Option<Vec<(u64, u64)>> {
    let mut cpus: libc::natural_t = 0;
    let mut info: libc::processor_info_array_t = std::ptr::null_mut();
    let mut words: libc::mach_msg_type_number_t = 0;
    // SAFETY: the out-pointers are valid locals; on success the kernel hands us `words` integers at
    // `info`, read as `cpus` load records and then given back with vm_deallocate.
    unsafe {
        #[expect(
            deprecated,
            reason = "libc points at the mach2 crate; this one call is enough"
        )]
        let host = libc::mach_host_self();
        let status = libc::host_processor_info(
            host,
            libc::PROCESSOR_CPU_LOAD_INFO,
            &raw mut cpus,
            &raw mut info,
            &raw mut words,
        );
        if status != libc::KERN_SUCCESS || info.is_null() {
            return None;
        }
        let loads =
            std::slice::from_raw_parts(info.cast::<libc::processor_cpu_load_info>(), cpus as usize);
        let ticks = loads
            .iter()
            .map(|load| {
                let t = load.cpu_ticks.map(u64::from);
                let idle = t[libc::CPU_STATE_IDLE as usize];
                let total: u64 = t.iter().sum();
                (total - idle, total)
            })
            .collect();
        #[expect(
            deprecated,
            reason = "libc points at the mach2 crate; this one call is enough"
        )]
        let task = libc::mach_task_self();
        libc::vm_deallocate(
            task,
            info as libc::vm_address_t,
            words as usize * size_of::<libc::integer_t>(),
        );
        Some(ticks)
    }
}

/// The memory that can be had without swapping: free, inactive, purgeable and speculative pages.
fn available_mib() -> Option<u64> {
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` holds HOST_VM_INFO64_COUNT integers, which `count` tells the kernel; the
    // page size is a plain query.
    let (status, stats, page) = unsafe {
        #[expect(
            deprecated,
            reason = "libc points at the mach2 crate; this one call is enough"
        )]
        let host = libc::mach_host_self();
        let status = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &raw mut count,
        );
        (
            status,
            stats.assume_init(),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if status != libc::KERN_SUCCESS {
        return None;
    }
    let pages = u64::from(stats.free_count)
        + u64::from(stats.inactive_count)
        + u64::from(stats.purgeable_count)
        + u64::from(stats.speculative_count);
    Some((pages * u64::try_from(page).ok()?) >> 20)
}

/// The three load averages.
fn load() -> [f64; 3] {
    let mut load = [0.0; 3];
    // SAFETY: `load` has room for the 3 it asks for.
    let got = unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    if got == 3 {
        load.map(|l| round(l, 2))
    } else {
        [0.0; 3]
    }
}

/// One `sysctl` value of type `T`, `None` when the name is unknown or its size is not `T`'s.
fn sysctl<T: Copy>(name: &CStr) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut len = size_of::<T>();
    // SAFETY: `value` has room for `len` bytes; the value is read only when the kernel wrote
    // exactly that many.
    unsafe {
        let status = libc::sysctlbyname(
            name.as_ptr(),
            value.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        );
        (status == 0 && len == size_of::<T>()).then(|| value.assume_init())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pressure_level_maps_to_some_avg10() {
        assert_eq!(pressure(Some(1)), 0.0);
        assert_eq!(pressure(Some(2)), 10.0);
        assert_eq!(pressure(Some(4)), 50.0);
        assert_eq!(pressure(None), 0.0);
    }

    #[test]
    fn busy_is_the_busy_ticks_over_all_of_them() {
        assert_eq!(busy_share(&[(0, 0), (0, 0)], &[(30, 100), (10, 100)]), 0.2);
        assert_eq!(busy_share(&[(5, 5)], &[(5, 5)]), 0.0);
    }

    #[test]
    fn a_sample_of_this_mac_has_threads_memory_and_capacity() {
        let mut sampler = MacSampler::new();
        sampler.sample();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let s = sampler.sample();
        assert!(s.cpu.threads > 0, "{s:?}");
        assert!(
            s.cpu.capacity > 0.0 && s.cpu.capacity <= s.cpu.threads as f64,
            "{s:?}"
        );
        assert!(s.memory.total_mib > 0, "{s:?}");
        assert!(s.memory.available_mib <= s.memory.total_mib, "{s:?}");
        assert!((0.0..=1.0).contains(&s.cpu.busy), "{s:?}");
        assert!(!s.mounts.is_empty(), "{s:?}");
    }
}
