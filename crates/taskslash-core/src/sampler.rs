//! The machine sampler: what the whole machine is doing, read once a second by the daemon and
//! answered to `taskslash status`. Behind a trait so admission can be tested against a fake.

use crate::cores::Weight;
use crate::procfs::{self, CpuTimes, DiskCounters, Pressure};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// How often the watched mounts' free space is read (the rest is read every sample).
const MOUNTS_EVERY: Duration = Duration::from_secs(30);
const MIB: f64 = (1u64 << 20) as f64;

mod file;
pub use file::FileSampler;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::MacSampler;
#[cfg(target_os = "macos")]
pub(crate) use mac::{
    busy_over, busy_share as mac_busy_share, chip as mac_chip, core_kinds, cpu_ticks,
};

/// Something that can say what the machine is doing now.
pub trait MachineSampler: Send {
    fn sample(&mut self) -> MachineSnapshot;
}

/// One reading of the machine. A share is 0 to 1; a pressure is the kernel's percent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineSnapshot {
    /// RFC 3339, UTC.
    pub sampled_at: String,
    pub cpu: Cpu,
    pub memory: Memory,
    pub io: Io,
    pub mounts: Vec<Mount>,
    pub load: [f64; 3],
}

/// What one efficiency core counts for against one performance core when the budget is weighed,
/// until `taskslash cores --measure` has stored this machine's own weight (see [`crate::cores`]).
pub const DEFAULT_EFFICIENCY_WEIGHT: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "CpuFields")]
pub struct Cpu {
    /// The CPUs this daemon may run on (its `Cpus_allowed_list`): the budget jobs can use.
    pub threads: usize,
    /// Every CPU the kernel has online.
    pub threads_online: usize,
    /// The busy share of the `threads` CPUs since the last sample.
    pub busy: f64,
    pub pressure: Pressure,
    /// The work the CPUs can do, in performance threads: what admission budgets against.
    /// `threads` where every core is alike; see [`capacity`].
    pub capacity: f64,
    /// The logical CPUs of each kind among `threads`, on a machine that has both kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_cores: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub efficiency_cores: Option<usize>,
    /// The busy share of each kind's CPUs since the last sample, on a machine that has both kinds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub performance_busy: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub efficiency_busy: Option<f64>,
    /// What one efficiency core counts for, on a machine that has both kinds: the measured weight,
    /// or [`DEFAULT_EFFICIENCY_WEIGHT`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub efficiency_weight: Option<f64>,
    /// When the weight was measured (RFC 3339); `None` when it is the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub efficiency_weight_measured: Option<String>,
}

impl Cpu {
    /// The weight of one efficiency core: the one this snapshot carries, else the default.
    #[must_use]
    pub fn weight(&self) -> f64 {
        self.efficiency_weight.unwrap_or(DEFAULT_EFFICIENCY_WEIGHT)
    }
}

/// How a snapshot is read: one written before `capacity` existed reads as `threads`.
#[derive(Deserialize)]
struct CpuFields {
    threads: usize,
    threads_online: usize,
    busy: f64,
    pressure: Pressure,
    capacity: Option<f64>,
    performance_cores: Option<usize>,
    efficiency_cores: Option<usize>,
    performance_busy: Option<f64>,
    efficiency_busy: Option<f64>,
    efficiency_weight: Option<f64>,
    efficiency_weight_measured: Option<String>,
}

impl From<CpuFields> for Cpu {
    fn from(f: CpuFields) -> Self {
        Self {
            threads: f.threads,
            threads_online: f.threads_online,
            busy: f.busy,
            pressure: f.pressure,
            capacity: f.capacity.unwrap_or_else(|| {
                capacity(
                    f.threads,
                    f.performance_cores,
                    f.efficiency_cores,
                    f.efficiency_weight.unwrap_or(DEFAULT_EFFICIENCY_WEIGHT),
                )
            }),
            performance_cores: f.performance_cores,
            efficiency_cores: f.efficiency_cores,
            performance_busy: f.performance_busy,
            efficiency_busy: f.efficiency_busy,
            efficiency_weight: f.efficiency_weight,
            efficiency_weight_measured: f.efficiency_weight_measured,
        }
    }
}

/// The capacity of `threads` CPUs: performance cores plus `weight` of each efficiency core when
/// both counts are known, else `threads`.
#[must_use]
pub fn capacity(
    threads: usize,
    performance: Option<usize>,
    efficiency: Option<usize>,
    weight: f64,
) -> f64 {
    match (performance, efficiency) {
        (Some(p), Some(e)) => p as f64 + weight * e as f64,
        _ => threads as f64,
    }
}

/// Which CPUs are performance cores and which efficiency cores.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CoreKinds {
    pub(crate) performance: Vec<usize>,
    pub(crate) efficiency: Vec<usize>,
}

impl CoreKinds {
    /// The kinds among `allowed`; `None` when either kind has no allowed CPU, a one-kind machine.
    #[must_use]
    pub(crate) fn among(&self, allowed: &[usize]) -> Option<Self> {
        let keep = |cpus: &[usize]| -> Vec<usize> {
            cpus.iter()
                .copied()
                .filter(|c| allowed.contains(c))
                .collect()
        };
        let (performance, efficiency) = (keep(&self.performance), keep(&self.efficiency));
        (!performance.is_empty() && !efficiency.is_empty()).then_some(Self {
            performance,
            efficiency,
        })
    }
}

/// The per-kind part of a [`Cpu`]: each kind's count and busy share, all `None` on a one-kind
/// machine.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct KindShares {
    pub(crate) performance_cores: Option<usize>,
    pub(crate) efficiency_cores: Option<usize>,
    pub(crate) performance_busy: Option<f64>,
    pub(crate) efficiency_busy: Option<f64>,
}

impl KindShares {
    /// The counts of `kinds` and the busy share `busy` gives for each kind's CPUs.
    pub(crate) fn of(kinds: Option<&CoreKinds>, busy: impl Fn(&[usize]) -> f64) -> Self {
        kinds.map_or_else(Self::default, |k| Self {
            performance_cores: Some(k.performance.len()),
            efficiency_cores: Some(k.efficiency.len()),
            performance_busy: Some(round(busy(&k.performance), 3)),
            efficiency_busy: Some(round(busy(&k.efficiency), 3)),
        })
    }
}

/// The kinds of a Linux hybrid CPU, from `<sysfs>/devices/cpu_core/cpus` (performance) and
/// `<sysfs>/devices/cpu_atom/cpus` (efficiency). `None` when either is missing or empty.
fn hybrid_kinds(sysfs: &Path) -> Option<CoreKinds> {
    let list = |name: &str| {
        let text = fs::read_to_string(sysfs.join("devices").join(name).join("cpus")).ok()?;
        let cpus = procfs::cpu_list(text.trim());
        (!cpus.is_empty()).then_some(cpus)
    };
    Some(CoreKinds {
        performance: list("cpu_core")?,
        efficiency: list("cpu_atom")?,
    })
}

/// The online CPUs this process may run on: its `Cpus_allowed_list`, or every online CPU when it
/// has none.
#[cfg(target_os = "linux")]
pub(crate) fn linux_allowed() -> Vec<usize> {
    let allowed = procfs::allowed_cpus(&read("/proc/self/status"));
    procfs::cpu_times(&read("/proc/stat"))
        .iter()
        .map(|t| t.cpu)
        .filter(|cpu| allowed.is_empty() || allowed.contains(cpu))
        .collect()
}

/// This machine's core kinds among the CPUs this process may run on; `None` on a one-kind
/// machine. The same definition the sampler counts by.
#[cfg(target_os = "linux")]
pub(crate) fn core_kinds() -> Option<CoreKinds> {
    hybrid_kinds(Path::new("/sys"))?.among(&linux_allowed())
}

/// The busy share of the CPUs this process may run on over `over`.
#[cfg(target_os = "linux")]
pub(crate) fn busy_over(over: Duration) -> f64 {
    let before = procfs::cpu_times(&read("/proc/stat"));
    std::thread::sleep(over);
    let after = procfs::cpu_times(&read("/proc/stat"));
    procfs::busy_share(&before, &after, &linux_allowed())
}

/// Each kind's count and busy share on Linux: `kinds` among the `allowed` CPUs, busy between two
/// `/proc/stat` readings (0 with no earlier reading).
fn linux_kind_shares(
    kinds: Option<&CoreKinds>,
    allowed: &[usize],
    before: Option<&[CpuTimes]>,
    after: &[CpuTimes],
) -> KindShares {
    let kinds = kinds.and_then(|k| k.among(allowed));
    KindShares::of(kinds.as_ref(), |cpus| {
        before.map_or(0.0, |before| procfs::busy_share(before, after, cpus))
    })
}

/// A CPU pressure stand-in from a load average, for a machine with no pressure stall figures
/// (macOS): the share, in percent, of runnable work with no CPU to run on. 0 while `load` is at
/// or under `capacity`, and always under 100.
#[must_use]
pub fn load_pressure(load: f64, capacity: f64) -> f64 {
    if capacity <= 0.0 || load <= capacity {
        0.0
    } else {
        100.0 * (load - capacity) / load
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub total_mib: u64,
    pub available_mib: u64,
    pub swap_total_mib: u64,
    pub swap_free_mib: u64,
    pub pressure: Pressure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Io {
    pub pressure: Pressure,
    pub disks: Vec<Disk>,
}

/// A physical disk, since the last sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    pub name: String,
    /// The share of the time the device had I/O in flight.
    pub busy: f64,
    pub write_mib_s: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mount {
    pub path: String,
    pub total_mib: u64,
    /// What an unprivileged user can still write.
    pub free_mib: u64,
    pub used: f64,
}

/// The real sampler, over `/proc`, `/sys/block` and `statvfs`.
#[derive(Debug)]
pub struct ProcSampler {
    allowed: Vec<usize>,
    weight: Weight,
    kinds: Option<CoreKinds>,
    disks: Vec<String>,
    mount_paths: Vec<PathBuf>,
    previous: Option<(Instant, Vec<CpuTimes>, Vec<DiskCounters>)>,
    mounts: Vec<Mount>,
    mounts_read: Option<Instant>,
}

impl ProcSampler {
    /// Reads which CPUs this process may use, which disks are physical, and which mounts to watch
    /// (`$HOME`, `$TMPDIR` and `/tmp`, one per file system). `weight` is what one efficiency
    /// core counts for, on a machine with both kinds.
    pub fn new(weight: Weight) -> Self {
        let allowed = procfs::allowed_cpus(&read("/proc/self/status"));
        let mut disks: Vec<String> = fs::read_dir("/sys/block")
            .map(|dir| {
                dir.filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .filter(|name| procfs::is_physical_disk(name))
                    .collect()
            })
            .unwrap_or_default();
        disks.sort();
        let wanted = ["HOME", "TMPDIR"]
            .iter()
            .filter_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .chain([PathBuf::from("/tmp")]);
        Self {
            allowed,
            weight,
            kinds: hybrid_kinds(Path::new("/sys")),
            disks,
            mount_paths: one_per_device(wanted),
            previous: None,
            mounts: Vec::new(),
            mounts_read: None,
        }
    }
}

impl Default for ProcSampler {
    fn default() -> Self {
        Self::new(Weight::default())
    }
}

impl MachineSampler for ProcSampler {
    fn sample(&mut self) -> MachineSnapshot {
        let now = Instant::now();
        let times = procfs::cpu_times(&read("/proc/stat"));
        let counters = procfs::diskstats(&read("/proc/diskstats"), &self.disks);
        // The allowed list can name CPUs that are possible but not online; only online ones count.
        // A process with no affinity line is allowed every online CPU.
        let allowed: Vec<usize> = times
            .iter()
            .map(|t| t.cpu)
            .filter(|cpu| self.allowed.is_empty() || self.allowed.contains(cpu))
            .collect();
        let (busy, disks) = match &self.previous {
            Some((then, old_times, old_counters)) => {
                let secs = now.duration_since(*then).as_secs_f64();
                let busy = procfs::busy_share(old_times, &times, &allowed);
                (busy, disk_rates(old_counters, &counters, secs))
            }
            None => (0.0, disk_rates(&counters, &counters, 0.0)),
        };
        if self
            .mounts_read
            .is_none_or(|at| now.duration_since(at) >= MOUNTS_EVERY)
        {
            self.mounts = self.mount_paths.iter().filter_map(|p| statvfs(p)).collect();
            self.mounts_read = Some(now);
        }
        let kinds = linux_kind_shares(
            self.kinds.as_ref(),
            &allowed,
            self.previous.as_ref().map(|(_, t, _)| t.as_slice()),
            &times,
        );
        let memory = procfs::meminfo(&read("/proc/meminfo"));
        let pressure = |name: &str| procfs::pressure(&read(&format!("/proc/pressure/{name}")));
        let snapshot = MachineSnapshot {
            sampled_at: procfs::rfc3339(SystemTime::now()),
            cpu: Cpu {
                threads: allowed.len(),
                threads_online: times.len(),
                busy: round(busy, 3),
                pressure: pressure("cpu"),
                capacity: capacity(
                    allowed.len(),
                    kinds.performance_cores,
                    kinds.efficiency_cores,
                    self.weight.value,
                ),
                performance_cores: kinds.performance_cores,
                efficiency_cores: kinds.efficiency_cores,
                performance_busy: kinds.performance_busy,
                efficiency_busy: kinds.efficiency_busy,
                efficiency_weight: kinds.efficiency_cores.map(|_| self.weight.value),
                efficiency_weight_measured: kinds
                    .efficiency_cores
                    .and(self.weight.measured_at.clone()),
            },
            memory: Memory {
                total_mib: memory.total_mib,
                available_mib: memory.available_mib,
                swap_total_mib: memory.swap_total_mib,
                swap_free_mib: memory.swap_free_mib,
                pressure: pressure("memory"),
            },
            io: Io {
                pressure: pressure("io"),
                disks,
            },
            mounts: self.mounts.clone(),
            load: procfs::loadavg(&read("/proc/loadavg")),
        };
        self.previous = Some((now, times, counters));
        snapshot
    }
}

/// Each disk's busy share and write rate over `secs` seconds; 0 for a disk with no earlier reading
/// or when no time passed.
fn disk_rates(before: &[DiskCounters], after: &[DiskCounters], secs: f64) -> Vec<Disk> {
    after
        .iter()
        .map(|now| {
            let then = before.iter().find(|c| c.name == now.name);
            let (busy, write_mib_s) = match then {
                Some(then) if secs > 0.0 => {
                    let ticks = now.io_ticks_ms.saturating_sub(then.io_ticks_ms) as f64;
                    let sectors = now.sectors_written.saturating_sub(then.sectors_written) as f64;
                    (
                        (ticks / (secs * 1000.0)).clamp(0.0, 1.0),
                        sectors * 512.0 / MIB / secs,
                    )
                }
                _ => (0.0, 0.0),
            };
            Disk {
                name: now.name.clone(),
                busy: round(busy, 3),
                write_mib_s: round(write_mib_s, 2),
            }
        })
        .collect()
}

/// The paths that exist, keeping the first of those on one device.
fn one_per_device(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = Vec::new();
    let mut kept = Vec::new();
    for path in paths {
        if let Ok(meta) = fs::metadata(&path)
            && !seen.contains(&meta.dev())
        {
            seen.push(meta.dev());
            kept.push(path);
        }
    }
    kept
}

/// The size and free space of the file system holding `path`. `None` when it cannot be read.
fn statvfs(path: &Path) -> Option<Mount> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: an all zero `statvfs` is a valid value of the plain C struct, `c_path` is a valid
    // NUL terminated string, and `buf` outlives the call.
    let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::statvfs(c_path.as_ptr(), &raw mut buf) } != 0 {
        return None;
    }
    let block = buf.f_frsize;
    // The block counts are u64 on Linux and u32 on macOS.
    #[cfg(target_os = "linux")]
    let (blocks, available) = (buf.f_blocks, buf.f_bavail);
    #[cfg(target_os = "macos")]
    let (blocks, available) = (u64::from(buf.f_blocks), u64::from(buf.f_bavail));
    let total = blocks * block;
    let free = available * block;
    let used = if total == 0 {
        0.0
    } else {
        1.0 - free as f64 / total as f64
    };
    Some(Mount {
        path: path.to_string_lossy().into_owned(),
        total_mib: total >> 20,
        free_mib: free >> 20,
        used: round(used.clamp(0.0, 1.0), 3),
    })
}

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_weighs_efficiency_cores_and_old_snapshots_read_as_threads() {
        assert_eq!(capacity(8, Some(4), Some(4), 0.5), 6.0);
        assert_eq!(capacity(8, Some(4), Some(4), 0.75), 7.0);
        assert_eq!(capacity(8, None, None, 0.75), 8.0);
        let old = r#"{"threads":10,"threads_online":12,"busy":0.5,
            "pressure":{"some_avg10":0.0,"some_avg60":0.0,"full_avg10":0.0,"full_avg60":0.0}}"#;
        let cpu: Cpu = serde_json::from_str(old).unwrap();
        assert_eq!(cpu.capacity, 10.0);
        assert_eq!(cpu.performance_cores, None);
        assert_eq!(cpu.performance_busy, None);
        let json = serde_json::to_string(&cpu).unwrap();
        assert!(json.contains(r#""capacity":10.0"#), "{json}");
        assert!(!json.contains("performance_cores"), "{json}");
        assert!(!json.contains("performance_busy"), "{json}");
        assert!(!json.contains("efficiency_weight"), "{json}");
        assert_eq!(cpu.weight(), DEFAULT_EFFICIENCY_WEIGHT);
        // A two-kind snapshot with no capacity is weighed at its own weight.
        let two = r#"{"threads":10,"threads_online":10,"busy":0.5,
            "pressure":{"some_avg10":0.0,"some_avg60":0.0,"full_avg10":0.0,"full_avg60":0.0},
            "performance_cores":4,"efficiency_cores":6,"efficiency_weight":0.4}"#;
        let cpu: Cpu = serde_json::from_str(two).unwrap();
        assert!((cpu.capacity - 6.4).abs() < 1e-9, "{cpu:?}");
    }

    /// Fake `/proc/stat` ticks: each CPU's (busy, total) jiffies.
    fn times(ticks: &[(usize, u64, u64)]) -> Vec<CpuTimes> {
        ticks
            .iter()
            .map(|&(cpu, busy, total)| CpuTimes {
                cpu,
                idle: total - busy,
                total,
            })
            .collect()
    }

    #[test]
    fn a_linux_hybrid_cpu_counts_each_kind_and_its_busy_share() {
        let root = std::env::temp_dir().join(format!("taskslash-sysfs-{}", std::process::id()));
        for (name, cpus) in [("cpu_core", "0-7\n"), ("cpu_atom", "8-15\n")] {
            let dir = root.join("devices").join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cpus"), cpus).unwrap();
        }
        let kinds = hybrid_kinds(&root).unwrap();
        assert_eq!(kinds.performance, (0..8).collect::<Vec<_>>());
        assert_eq!(kinds.efficiency, (8..16).collect::<Vec<_>>());
        fs::remove_dir_all(&root).unwrap();

        let allowed: Vec<usize> = (0..16).collect();
        let before = times(&(0..16).map(|cpu| (cpu, 0, 0)).collect::<Vec<_>>());
        // Performance CPUs 60 of 100 busy, efficiency CPUs 20 of 100.
        let after = times(
            &(0..16)
                .map(|cpu| (cpu, if cpu < 8 { 60 } else { 20 }, 100))
                .collect::<Vec<_>>(),
        );
        let shares = linux_kind_shares(Some(&kinds), &allowed, Some(&before), &after);
        assert_eq!(
            shares,
            KindShares {
                performance_cores: Some(8),
                efficiency_cores: Some(8),
                performance_busy: Some(0.6),
                efficiency_busy: Some(0.2),
            }
        );
        assert_eq!(
            capacity(16, shares.performance_cores, shares.efficiency_cores, 0.5),
            12.0
        );
        // No earlier reading: the counts, and no busy time yet.
        let first = linux_kind_shares(Some(&kinds), &allowed, None, &after);
        assert_eq!(first.performance_busy, Some(0.0));
        assert_eq!(first.efficiency_cores, Some(8));
        // Only some CPUs allowed: the counts are the allowed CPUs of each kind.
        let some = linux_kind_shares(Some(&kinds), &[0, 1, 8], Some(&before), &after);
        assert_eq!(
            (some.performance_cores, some.efficiency_cores),
            (Some(2), Some(1))
        );
    }

    #[test]
    fn a_one_kind_linux_machine_has_no_kind_shares() {
        let root = std::env::temp_dir().join(format!("taskslash-sysfs1-{}", std::process::id()));
        let dir = root.join("devices").join("cpu_core");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cpus"), "0-7\n").unwrap();
        assert_eq!(hybrid_kinds(&root), None);
        fs::remove_dir_all(&root).unwrap();
        let kinds = CoreKinds {
            performance: vec![0, 1],
            efficiency: vec![2, 3],
        };
        let after = times(&[(0, 1, 2), (1, 1, 2)]);
        let shares = linux_kind_shares(Some(&kinds), &[0, 1], None, &after);
        assert_eq!(shares, KindShares::default());
    }

    #[test]
    fn load_pressure_is_the_share_of_load_over_capacity() {
        assert_eq!(load_pressure(0.0, 7.0), 0.0);
        assert_eq!(load_pressure(3.5, 7.0), 0.0);
        assert_eq!(load_pressure(7.0, 7.0), 0.0);
        assert_eq!(load_pressure(12.0, 0.0), 0.0);
        assert!((load_pressure(10.0, 7.0) - 30.0).abs() < 0.05);
        assert!((load_pressure(35.0 / 3.0, 7.0) - 40.0).abs() < 1e-9);
        for load in [7.01, 20.0, 1e3, 1e9] {
            let p = load_pressure(load, 7.0);
            assert!(p > 0.0 && p < 100.0, "{load}: {p}");
        }
    }

    #[test]
    fn the_first_sample_has_no_rates() {
        let mut sampler = ProcSampler::default();
        let first = sampler.sample();
        assert_eq!(first.cpu.busy, 0.0);
        assert!(
            first
                .io
                .disks
                .iter()
                .all(|d| d.busy == 0.0 && d.write_mib_s == 0.0)
        );
    }

    #[test]
    fn one_mount_is_kept_per_device_first_path_first() {
        let dir = std::env::temp_dir();
        let kept = one_per_device([dir.clone(), dir.join("."), PathBuf::from("/no/such/path")]);
        assert_eq!(kept, [dir]);
    }
}
