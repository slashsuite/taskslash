//! The figures of a job measured by its process group (macOS): per-sample readings of each process
//! in the group, turned into the same `Cost` and `Live` a cgroup gives.
//!
//! Each process's counters are kept at their last value once it leaves the group, so a process
//! that exits keeps its CPU and writes; one that exits inside one interval is never seen. The
//! memory peak is the largest summed footprint at a sample, so a spike between two samples is
//! missed.

use super::{Cost, Live, LiveReading, MIB, PEAK_WINDOW, peak_cpu, recent_rate};
use std::collections::BTreeMap;
use std::sync::PoisonError;

/// One process's counters at one sample. Times are in Mach absolute ticks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// When the process started, in ticks: with the pid, which process this is.
    pub start: u64,
    /// User plus system time.
    pub cpu_ticks: u64,
    /// User plus system time of the children it has reaped.
    pub child_ticks: u64,
    /// Its physical footprint now, in bytes.
    pub footprint: u64,
    /// Bytes it has written to disk.
    pub written: u64,
}

/// Mach absolute ticks to microseconds, by the timebase `numer / denom` (ticks to nanoseconds).
pub fn ticks_to_usec(ticks: u64, (numer, denom): (u32, u32)) -> u64 {
    let nanos = u128::from(ticks) * u128::from(numer) / u128::from(denom.max(1));
    u64::try_from(nanos / 1000).unwrap_or(u64::MAX)
}

/// The readings of one group so far.
#[derive(Debug, Default)]
pub struct Group {
    timebase: (u32, u32),
    /// Each pid seen: its start and its last `(cpu_ticks, written)`.
    procs: BTreeMap<u32, (u64, u64, u64)>,
    /// The leader's own time plus its reaped children's, the largest seen.
    leader_ticks: u64,
    /// `(seconds since sampling began, cpu usec)`, from `(0, 0)` like a cgroup's.
    cpu: Vec<(f64, u64)>,
    /// `(seconds since sampling began, bytes written)`.
    writes: Vec<(f64, u64)>,
    mem_now: Option<u64>,
    peak_mem: Option<u64>,
    live: LiveReading,
}

impl Group {
    pub fn new(timebase: (u32, u32), live: LiveReading) -> Self {
        Self {
            timebase,
            live,
            ..Self::default()
        }
    }

    /// Takes one sample of the group whose leader is `leader`: `(pid, usage)` of each process in it
    /// now. An empty sample is skipped. A pid seen before with another start time is a different
    /// process that reused the pid, and is dropped.
    pub fn take(&mut self, leader: u32, sample: &[(u32, Usage)], t: f64) {
        if sample.is_empty() {
            return;
        }
        let mut mem = 0u64;
        for &(pid, usage) in sample {
            let entry =
                self.procs
                    .entry(pid)
                    .or_insert((usage.start, usage.cpu_ticks, usage.written));
            if entry.0 != usage.start {
                continue;
            }
            entry.1 = entry.1.max(usage.cpu_ticks);
            entry.2 = entry.2.max(usage.written);
            mem = mem.saturating_add(usage.footprint);
            if pid == leader {
                self.leader_ticks = self
                    .leader_ticks
                    .max(usage.cpu_ticks.saturating_add(usage.child_ticks));
            }
        }
        // Each sum is a lower bound: the processes seen miss those that lived less than an
        // interval, the leader's total misses what it did not reap. The larger is the better one.
        let seen: u64 = self.procs.values().map(|&(_, cpu, _)| cpu).sum();
        let usec = ticks_to_usec(seen.max(self.leader_ticks), self.timebase);
        let written: u64 = self.procs.values().map(|&(_, _, w)| w).sum();
        if self.cpu.is_empty() {
            self.cpu.push((0.0, 0));
            self.writes.push((0.0, 0));
        }
        self.cpu.push((t, usec));
        self.writes.push((t, written));
        self.mem_now = Some(mem);
        self.peak_mem = self.peak_mem.max(Some(mem));
        self.publish();
    }

    fn publish(&self) {
        let (Some(now), Some(peak)) = (self.mem_now, self.peak_mem) else {
            return;
        };
        *self.live.lock().unwrap_or_else(PoisonError::into_inner) = Some(Live {
            cpu_threads: recent_rate(&self.cpu, PEAK_WINDOW) / 1e6,
            mem_mib: now >> 20,
            peak_mem_mib: peak >> 20,
            write_mib_s: recent_rate(&self.writes, PEAK_WINDOW) / MIB,
        });
    }

    pub fn cost(&self) -> Cost {
        Cost {
            cpu_usec: self.cpu.last().map(|&(_, usec)| usec),
            peak_cpu_5s: peak_cpu(&self.cpu, PEAK_WINDOW),
            peak_mem_bytes: self.peak_mem,
            written_bytes: self.writes.last().map(|&(_, w)| w),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(start: u64, cpu_ticks: u64, written: u64) -> Usage {
        Usage {
            start,
            cpu_ticks,
            footprint: 1 << 20,
            written,
            ..Usage::default()
        }
    }

    #[test]
    fn apple_silicon_ticks_scale_to_microseconds() {
        // The M-series timebase is 125/3: 24 ticks are 1000 ns.
        assert_eq!(ticks_to_usec(24, (125, 3)), 1);
        assert_eq!(ticks_to_usec(24_000_000, (125, 3)), 1_000_000);
        assert_eq!(ticks_to_usec(5000, (1, 1)), 5);
    }

    #[test]
    fn a_process_that_exits_keeps_its_cpu_and_writes() {
        let mut group = Group::new((1, 1), LiveReading::default());
        group.take(1, &[(1, usage(7, 1000, 0)), (2, usage(8, 2000, 50))], 0.25);
        group.take(1, &[(1, usage(7, 3000, 10))], 0.5);
        let cost = group.cost();
        assert_eq!(cost.cpu_usec, Some(5)); // (3000 + 2000) ns
        assert_eq!(cost.written_bytes, Some(60));
        assert_eq!(cost.peak_mem_bytes, Some(2 << 20));
        assert!(group.live.lock().unwrap().is_some());
    }

    #[test]
    fn the_leaders_reaped_children_count_when_larger() {
        let mut group = Group::new((1, 1), LiveReading::default());
        let leader = Usage {
            child_ticks: 9000,
            ..usage(7, 1000, 0)
        };
        group.take(1, &[(1, leader)], 0.25);
        assert_eq!(group.cost().cpu_usec, Some(10));
    }

    #[test]
    fn a_reused_pid_is_dropped_and_an_empty_sample_skipped() {
        let mut group = Group::new((1, 1), LiveReading::default());
        group.take(1, &[(2, usage(8, 2000, 50))], 0.25);
        group.take(1, &[], 0.5);
        group.take(1, &[(2, usage(99, 7000, 900))], 0.75);
        let cost = group.cost();
        assert_eq!(cost.cpu_usec, Some(2));
        assert_eq!(cost.written_bytes, Some(50));
        assert_eq!(group.cpu.len(), 3);
    }

    #[test]
    fn no_sample_leaves_the_cost_unknown() {
        assert_eq!(Group::default().cost(), Cost::default());
    }
}
