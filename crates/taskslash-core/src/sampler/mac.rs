//! The real sampler on macOS, over `sysctl`, the Mach host calls and IOKit. macOS has no pressure
//! stall figures. CPU pressure is a stand-in from the load average over capacity
//! ([`load_pressure`]: `some avg10` from the 1 minute load, `some avg60` from the 5 minute load,
//! `full` 0); it lags a burst, since the 1 minute load is a decaying average, and it counts runnable
//! threads, not stalled time. IO pressure is 0, and memory pressure is the kernel's own level, mapped
//! onto `some avg10`.
//!
//! The disks come from IOKit, as `iostat` reads them, with no privileges: the `Statistics` of each
//! `IOBlockStorageDriver`, named by the BSD name of the whole disk under it (`disk0`). APFS volumes
//! and synthesized containers have no driver of their own, so only physical disks show. A disk image
//! (a mounted .dmg: an `AppleDiskImageDevice` or `IODiskImageBlockStorageDeviceInKernel`, or a device
//! whose `Physical Interconnect` is `Virtual Interface` or whose `Physical Interconnect Location` is
//! `File`) is skipped, as Linux skips loop devices. A virtual machine's own disk is kept: a GitHub
//! macOS runner's `disk0` is an `AppleVirtIODiskStorageDevice` at location `Internal`, its only disk.
//!
//! `write_mib_s` is `Bytes (Write)` over the time between samples. `busy` is an estimate: the growth of
//! `Total Time (Read)` plus `Total Time (Write)`, which sum each I/O's latency, over the elapsed time,
//! clamped to 0..1. Parallel I/O counts once per request, so on an NVMe disk a modest queue reads as
//! fully busy; it is not Linux `io_ticks`. Nothing gates on it.
//!
//! The write budget compares these device bytes with the bytes the managed jobs wrote. APFS caches
//! and copies on write, so a cached burst can read as no machine writes (unmanaged floors at 0) and a
//! later flush as unmanaged. Linux has the same mismatch.

use super::{
    CoreKinds, Cpu, Disk, Io, KindShares, MIB, MOUNTS_EVERY, MachineSampler, MachineSnapshot,
    Memory, Mount, capacity, load_pressure, one_per_device, round, statvfs,
};
use crate::cores::Weight;
use crate::procfs::{self, Pressure};
use std::ffi::CStr;
use std::path::PathBuf;
use std::time::{Instant, SystemTime};

/// The sampler over `sysctl`, `host_processor_info` and `host_statistics64`.
#[derive(Debug)]
pub struct MacSampler {
    threads: usize,
    weight: Weight,
    /// Which logical CPUs are performance and which efficiency cores, on a chip with both.
    kinds: Option<CoreKinds>,
    total_mib: u64,
    mount_paths: Vec<PathBuf>,
    /// Each CPU's busy and total ticks at the last sample.
    previous: Option<Vec<(u64, u64)>>,
    mounts: Vec<Mount>,
    mounts_read: Option<Instant>,
    /// Each disk's counters at the last sample, and when they were read.
    disks: Option<(Instant, Vec<DiskCounters>)>,
}

impl MacSampler {
    /// Reads the CPU counts, which core kinds there are, the memory size, and which mounts to
    /// watch (`$HOME`, `$TMPDIR` and `/tmp`, one per file system). `weight` is what one
    /// efficiency core counts for, on a chip with both kinds.
    #[must_use]
    pub fn new(weight: Weight) -> Self {
        let wanted = ["HOME", "TMPDIR"]
            .iter()
            .filter_map(|name| std::env::var_os(name).filter(|v| !v.is_empty()))
            .map(PathBuf::from)
            .chain([PathBuf::from("/tmp")]);
        Self {
            threads: count(c"hw.logicalcpu").unwrap_or(1),
            weight,
            kinds: core_kinds(),
            total_mib: sysctl::<u64>(c"hw.memsize").unwrap_or(0) >> 20,
            mount_paths: one_per_device(wanted),
            previous: None,
            mounts: Vec::new(),
            mounts_read: None,
            disks: None,
        }
    }
}

impl Default for MacSampler {
    fn default() -> Self {
        Self::new(Weight::default())
    }
}

/// A `sysctl` count as a `usize`.
fn count(name: &CStr) -> Option<usize> {
    sysctl::<i32>(name).and_then(|n| usize::try_from(n).ok())
}

/// Which logical CPUs are performance and which efficiency cores; `None` on a chip with one kind.
/// `hw.perflevel0` is the fastest kind; a chip with one kind has `hw.nperflevels` 1. Which CPU is
/// which kind comes from the device tree, checked against these counts. A process may run on every
/// CPU on macOS, so these are also the allowed CPUs of each kind.
pub(crate) fn core_kinds() -> Option<CoreKinds> {
    if !count(c"hw.nperflevels").is_some_and(|n| n >= 2) {
        return None;
    }
    let (p, e) = (
        count(c"hw.perflevel0.logicalcpu")?,
        count(c"hw.perflevel1.logicalcpu")?,
    );
    kinds_of(&iokit::cpu_clusters(), p, e)
}

/// The chip's name, `machdep.cpu.brand_string` (`Apple M5`).
pub(crate) fn chip() -> Option<String> {
    let name = c"machdep.cpu.brand_string";
    let mut len = 0usize;
    // SAFETY: a null buffer asks only for the length, written to `len`.
    let sized = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            std::ptr::null_mut(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has room for the `len` bytes the kernel just said it needs.
    let read = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 {
        return None;
    }
    buf.truncate(len);
    let text = CStr::from_bytes_until_nul(&buf)
        .ok()?
        .to_str()
        .ok()?
        .trim()
        .to_owned();
    (!text.is_empty()).then_some(text)
}

/// The busy share of every CPU over `over`.
pub(crate) fn busy_over(over: std::time::Duration) -> f64 {
    let before = cpu_ticks();
    std::thread::sleep(over);
    match (before, cpu_ticks()) {
        (Some(before), Some(after)) => busy_share(&before, &after, &|_| true),
        _ => 0.0,
    }
}

impl MachineSampler for MacSampler {
    fn sample(&mut self) -> MachineSnapshot {
        let now = Instant::now();
        let ticks = cpu_ticks();
        let share = |cpus: &dyn Fn(usize) -> bool| match (&self.previous, &ticks) {
            (Some(before), Some(after)) => busy_share(before, after, cpus),
            _ => 0.0,
        };
        let busy = share(&|_| true);
        let kinds = KindShares::of(self.kinds.as_ref(), |cpus| {
            share(&|cpu| cpus.contains(&cpu))
        });
        if ticks.is_some() {
            self.previous = ticks;
        }
        let counters = iokit::disk_counters();
        let disks = match &self.disks {
            Some((then, before)) => {
                disk_rates(before, &counters, now.duration_since(*then).as_secs_f64())
            }
            None => disk_rates(&counters, &counters, 0.0),
        };
        self.disks = Some((now, counters));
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
        let capacity = capacity(
            self.threads,
            kinds.performance_cores,
            kinds.efficiency_cores,
            self.weight.value,
        );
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
                disks,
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

/// One disk's counters since boot, from its driver's `Statistics`.
#[derive(Debug, Clone, PartialEq)]
struct DiskCounters {
    name: String,
    bytes_written: u64,
    /// `Total Time (Read)` plus `Total Time (Write)`: the summed latency of every I/O.
    io_time_ns: u64,
}

/// Each disk's busy estimate and write rate over `secs` seconds; 0 for a disk with no earlier
/// reading or when no time passed. A disk that went away is dropped.
fn disk_rates(before: &[DiskCounters], after: &[DiskCounters], secs: f64) -> Vec<Disk> {
    after
        .iter()
        .map(|now| {
            let then = before.iter().find(|c| c.name == now.name);
            let (busy, write_mib_s) = match then {
                Some(then) if secs > 0.0 => {
                    let time = now.io_time_ns.saturating_sub(then.io_time_ns) as f64;
                    let bytes = now.bytes_written.saturating_sub(then.bytes_written) as f64;
                    ((time / (secs * 1e9)).clamp(0.0, 1.0), bytes / MIB / secs)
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

/// Which logical CPUs are performance cores and which efficiency cores, from each CPU's
/// `logical-cpu-id` and `cluster-type` (`P` or `E`). `None` unless the kinds count exactly
/// `performance` and `efficiency` CPUs, each named once.
fn kinds_of(clusters: &[(usize, u8)], performance: usize, efficiency: usize) -> Option<CoreKinds> {
    let pick = |kind: u8| -> Vec<usize> {
        let mut cpus: Vec<usize> = clusters
            .iter()
            .filter(|(_, k)| *k == kind)
            .map(|(cpu, _)| *cpu)
            .collect();
        cpus.sort_unstable();
        cpus.dedup();
        cpus
    };
    let kinds = CoreKinds {
        performance: pick(b'P'),
        efficiency: pick(b'E'),
    };
    (kinds.performance.len() == performance
        && kinds.efficiency.len() == efficiency
        && performance + efficiency == clusters.len()
        && performance > 0
        && efficiency > 0)
        .then_some(kinds)
}

/// The busy share of the CPUs `cpus` keeps between two readings of (busy, total) ticks, each
/// indexed by logical CPU.
pub(crate) fn busy_share(
    before: &[(u64, u64)],
    after: &[(u64, u64)],
    cpus: &dyn Fn(usize) -> bool,
) -> f64 {
    let pairs = before
        .iter()
        .zip(after)
        .enumerate()
        .filter(|(cpu, _)| cpus(*cpu));
    let (busy, total) = pairs.fold((0, 0), |(b, t), (_, (old, new))| {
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
pub(crate) fn cpu_ticks() -> Option<Vec<(u64, u64)>> {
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

/// The IOKit and `CoreFoundation` calls behind the disk counters.
mod iokit {
    use super::DiskCounters;
    use std::ffi::{CStr, c_char, c_void};

    type IoObject = u32;
    type CfRef = *const c_void;

    const CF_NUMBER_SINT64: isize = 4;
    const CF_STRING_UTF8: u32 = 0x0800_0100;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOServiceMatching(name: *const c_char) -> CfRef;
        fn IOServiceGetMatchingServices(main: u32, matching: CfRef, iter: *mut IoObject) -> i32;
        fn IOIteratorNext(iter: IoObject) -> IoObject;
        fn IOObjectRelease(object: IoObject) -> i32;
        fn IOObjectConformsTo(object: IoObject, class: *const c_char) -> i32;
        fn IORegistryEntryCreateCFProperty(
            entry: IoObject,
            key: CfRef,
            allocator: CfRef,
            options: u32,
        ) -> CfRef;
        fn IORegistryEntryGetParentEntry(
            entry: IoObject,
            plane: *const c_char,
            parent: *mut IoObject,
        ) -> i32;
        fn IORegistryEntryGetChildEntry(
            entry: IoObject,
            plane: *const c_char,
            child: *mut IoObject,
        ) -> i32;
        fn IORegistryEntryFromPath(main: u32, path: *const c_char) -> IoObject;
        fn IORegistryEntryGetChildIterator(
            entry: IoObject,
            plane: *const c_char,
            iter: *mut IoObject,
        ) -> i32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(allocator: CfRef, text: *const c_char, encoding: u32)
        -> CfRef;
        fn CFStringGetCString(string: CfRef, buffer: *mut c_char, size: isize, encoding: u32)
        -> u8;
        fn CFDictionaryGetValue(dict: CfRef, key: CfRef) -> CfRef;
        fn CFNumberGetValue(number: CfRef, kind: isize, value: *mut c_void) -> u8;
        fn CFGetTypeID(object: CfRef) -> usize;
        fn CFDictionaryGetTypeID() -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFNumberGetTypeID() -> usize;
        fn CFDataGetTypeID() -> usize;
        fn CFDataGetLength(data: CfRef) -> isize;
        fn CFDataGetBytePtr(data: CfRef) -> *const u8;
        fn CFRelease(object: CfRef);
    }

    const PLANE: &CStr = c"IOService";

    /// A `CoreFoundation` object we own, released on drop.
    struct Owned(CfRef);

    impl Owned {
        fn new(object: CfRef) -> Option<Self> {
            (!object.is_null()).then_some(Self(object))
        }

        fn string(text: &CStr) -> Option<Self> {
            // SAFETY: `text` is a valid C string; a null allocator is the default one.
            Self::new(unsafe {
                CFStringCreateWithCString(std::ptr::null(), text.as_ptr(), CF_STRING_UTF8)
            })
        }
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a non-null object from a Create call, released once.
            unsafe { CFRelease(self.0) };
        }
    }

    /// An IOKit object we own, released on drop.
    struct Object(IoObject);

    impl Drop for Object {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a live object handed to us with a reference, released once.
            unsafe { IOObjectRelease(self.0) };
        }
    }

    /// Whether `object` is of the `CoreFoundation` type `type_id`.
    fn is(object: CfRef, type_id: usize) -> bool {
        // SAFETY: `object` is a non-null `CoreFoundation` object.
        !object.is_null() && unsafe { CFGetTypeID(object) } == type_id
    }

    /// The registry property `key` of `entry`, owned.
    fn property(entry: IoObject, key: &CStr) -> Option<Owned> {
        let key = Owned::string(key)?;
        // SAFETY: `entry` is a live registry entry and `key` a live string; the result is ours.
        Owned::new(unsafe { IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0) })
    }

    /// The value at `key` in `dict`, borrowed from it.
    fn get(dict: &Owned, key: &CStr) -> Option<CfRef> {
        // SAFETY: called with a live object.
        if !is(dict.0, unsafe { CFDictionaryGetTypeID() }) {
            return None;
        }
        let key = Owned::string(key)?;
        // SAFETY: `dict` is a live dictionary and `key` a live string; the value is borrowed.
        let value = unsafe { CFDictionaryGetValue(dict.0, key.0) };
        (!value.is_null()).then_some(value)
    }

    fn number(dict: &Owned, key: &CStr) -> Option<u64> {
        let value = get(dict, key)?;
        // SAFETY: called with a live object.
        if !is(value, unsafe { CFNumberGetTypeID() }) {
            return None;
        }
        let mut n: i64 = 0;
        // SAFETY: `value` is a live number and `n` has room for the 64 bit integer asked for.
        let ok = unsafe { CFNumberGetValue(value, CF_NUMBER_SINT64, (&raw mut n).cast()) };
        (ok != 0).then(|| u64::try_from(n).ok()).flatten()
    }

    fn string(object: CfRef) -> Option<String> {
        // SAFETY: called with a live object.
        if !is(object, unsafe { CFStringGetTypeID() }) {
            return None;
        }
        let mut buffer = [0 as c_char; 256];
        // SAFETY: `object` is a live string and `buffer` holds the size given.
        let ok = unsafe {
            CFStringGetCString(
                object,
                buffer.as_mut_ptr(),
                buffer.len().cast_signed(),
                CF_STRING_UTF8,
            )
        };
        (ok != 0).then(|| {
            // SAFETY: on success the buffer holds a NUL terminated string.
            unsafe { CStr::from_ptr(buffer.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        })
    }

    /// Whether the device under `driver` is a disk image: one of the two disk image device classes,
    /// or one whose interconnect is a `Virtual Interface` or whose location is a `File`.
    fn is_disk_image(driver: IoObject) -> bool {
        let mut parent: IoObject = 0;
        // SAFETY: `driver` is live and `parent` a valid out-pointer.
        if unsafe { IORegistryEntryGetParentEntry(driver, PLANE.as_ptr(), &raw mut parent) } != 0 {
            return false;
        }
        let parent = Object(parent);
        for class in [
            c"AppleDiskImageDevice",
            c"IODiskImageBlockStorageDeviceInKernel",
        ] {
            // SAFETY: `parent` is live and the class name a valid C string.
            if unsafe { IOObjectConformsTo(parent.0, class.as_ptr()) } != 0 {
                return true;
            }
        }
        let Some(protocol) = property(parent.0, c"Protocol Characteristics") else {
            return false;
        };
        let text = |key| get(&protocol, key).and_then(string);
        text(c"Physical Interconnect").is_some_and(|i| i == "Virtual Interface")
            || text(c"Physical Interconnect Location").is_some_and(|l| l == "File")
    }

    /// The BSD name of the whole disk the driver serves: its first child, the disk's `IOMedia`.
    fn bsd_name(driver: IoObject) -> Option<String> {
        let mut child: IoObject = 0;
        // SAFETY: `driver` is live and `child` a valid out-pointer.
        if unsafe { IORegistryEntryGetChildEntry(driver, PLANE.as_ptr(), &raw mut child) } != 0 {
            return None;
        }
        let child = Object(child);
        string(property(child.0, c"BSD Name")?.0)
    }

    /// One driver's counters, or `None` for a disk image or a driver without statistics or a name.
    fn counters(driver: IoObject) -> Option<DiskCounters> {
        if is_disk_image(driver) {
            return None;
        }
        let stats = property(driver, c"Statistics")?;
        let time = number(&stats, c"Total Time (Read)")?
            .saturating_add(number(&stats, c"Total Time (Write)")?);
        Some(DiskCounters {
            name: bsd_name(driver)?,
            bytes_written: number(&stats, c"Bytes (Write)")?,
            io_time_ns: time,
        })
    }

    /// The bytes of the data property `key` of `entry`.
    fn data(entry: IoObject, key: &CStr) -> Option<Vec<u8>> {
        let value = property(entry, key)?;
        // SAFETY: called with a live object.
        if !is(value.0, unsafe { CFDataGetTypeID() }) {
            return None;
        }
        // SAFETY: `value` is live data; its bytes are copied out before it is released.
        unsafe {
            let len = usize::try_from(CFDataGetLength(value.0)).ok()?;
            let ptr = CFDataGetBytePtr(value.0);
            (!ptr.is_null()).then(|| std::slice::from_raw_parts(ptr, len).to_vec())
        }
    }

    /// A CPU's `logical-cpu-id`, a number (`ioreg` shows `"logical-cpu-id" = 0`).
    fn cpu_id(entry: IoObject) -> Option<usize> {
        let value = property(entry, c"logical-cpu-id")?;
        // SAFETY: called with a live object.
        if !is(value.0, unsafe { CFNumberGetTypeID() }) {
            return None;
        }
        let mut n: i64 = 0;
        // SAFETY: `value` is a live number and `n` has room for the 64 bit integer asked for.
        let ok = unsafe { CFNumberGetValue(value.0, CF_NUMBER_SINT64, (&raw mut n).cast()) };
        (ok != 0).then(|| usize::try_from(n).ok()).flatten()
    }

    /// Each CPU's `logical-cpu-id` and the first byte of its `cluster-type` (`P` or `E`), from the
    /// device tree's `cpus` node; empty when it cannot be read.
    pub(super) fn cpu_clusters() -> Vec<(usize, u8)> {
        const TREE: &CStr = c"IODeviceTree";
        // SAFETY: the path is a valid C string; 0 is the default main port.
        let cpus = unsafe { IORegistryEntryFromPath(0, c"IODeviceTree:/cpus".as_ptr()) };
        if cpus == 0 {
            return Vec::new();
        }
        let cpus = Object(cpus);
        let mut iter: IoObject = 0;
        // SAFETY: `cpus` is live and `iter` a valid out-pointer.
        if unsafe { IORegistryEntryGetChildIterator(cpus.0, TREE.as_ptr(), &raw mut iter) } != 0 {
            return Vec::new();
        }
        let iter = Object(iter);
        let mut out = Vec::new();
        loop {
            // SAFETY: `iter` is a live iterator; each object it gives is ours to release.
            let next = unsafe { IOIteratorNext(iter.0) };
            if next == 0 {
                break;
            }
            let cpu = Object(next);
            let id = cpu_id(cpu.0);
            let kind = data(cpu.0, c"cluster-type").and_then(|b| b.first().copied());
            if let (Some(id), Some(kind)) = (id, kind) {
                out.push((id, kind));
            }
        }
        out
    }

    /// Every physical disk's counters, sorted by name; empty when IOKit cannot be read.
    pub(super) fn disk_counters() -> Vec<DiskCounters> {
        let mut iter: IoObject = 0;
        // SAFETY: the class name is a valid C string; the matching dictionary is consumed by
        // IOServiceGetMatchingServices, so it is not released here. 0 is the default main port.
        let status = unsafe {
            let matching = IOServiceMatching(c"IOBlockStorageDriver".as_ptr());
            if matching.is_null() {
                return Vec::new();
            }
            IOServiceGetMatchingServices(0, matching, &raw mut iter)
        };
        if status != 0 {
            return Vec::new();
        }
        let iter = Object(iter);
        let mut disks = Vec::new();
        loop {
            // SAFETY: `iter` is a live iterator; each object it gives is ours to release.
            let next = unsafe { IOIteratorNext(iter.0) };
            if next == 0 {
                break;
            }
            let driver = Object(next);
            disks.extend(counters(driver.0));
        }
        disks.sort_by(|a, b| a.name.cmp(&b.name));
        disks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(name: &str, mib_written: u64, io_time_ms: u64) -> DiskCounters {
        DiskCounters {
            name: name.into(),
            bytes_written: mib_written << 20,
            io_time_ns: io_time_ms * 1_000_000,
        }
    }

    #[test]
    fn the_first_reading_has_no_rates() {
        let now = [counters("disk0", 500, 9_000)];
        let rows = disk_rates(&now, &now, 0.0);
        assert_eq!(
            rows,
            [Disk {
                name: "disk0".into(),
                busy: 0.0,
                write_mib_s: 0.0
            }]
        );
    }

    #[test]
    fn a_known_delta_gives_its_rate_and_busy_share() {
        // 200 MiB and 500 ms of I/O time in 2 s.
        let rows = disk_rates(
            &[counters("disk0", 100, 1_000)],
            &[counters("disk0", 300, 1_500)],
            2.0,
        );
        assert_eq!(
            rows,
            [Disk {
                name: "disk0".into(),
                busy: 0.25,
                write_mib_s: 100.0
            }]
        );
    }

    #[test]
    fn busy_is_clamped_and_a_counter_going_back_reads_0() {
        // 4 s of summed latency in 1 s: parallel I/O, capped at 1.
        let rows = disk_rates(
            &[counters("disk0", 10, 0)],
            &[counters("disk0", 5, 4_000)],
            1.0,
        );
        assert_eq!(
            rows,
            [Disk {
                name: "disk0".into(),
                busy: 1.0,
                write_mib_s: 0.0
            }]
        );
    }

    #[test]
    fn a_disk_that_appears_reads_0_and_one_that_goes_away_is_dropped() {
        let before = [counters("disk0", 0, 0), counters("disk4", 0, 0)];
        let after = [counters("disk0", 10, 0), counters("disk6", 900, 900)];
        let rows = disk_rates(&before, &after, 1.0);
        assert_eq!(
            rows,
            [
                Disk {
                    name: "disk0".into(),
                    busy: 0.0,
                    write_mib_s: 10.0
                },
                Disk {
                    name: "disk6".into(),
                    busy: 0.0,
                    write_mib_s: 0.0
                },
            ]
        );
    }

    #[test]
    fn the_pressure_level_maps_to_some_avg10() {
        assert_eq!(pressure(Some(1)), 0.0);
        assert_eq!(pressure(Some(2)), 10.0);
        assert_eq!(pressure(Some(4)), 50.0);
        assert_eq!(pressure(None), 0.0);
    }

    #[test]
    fn busy_is_the_busy_ticks_over_all_of_them() {
        let all = |_| true;
        assert_eq!(
            busy_share(&[(0, 0), (0, 0)], &[(30, 100), (10, 100)], &all),
            0.2
        );
        assert_eq!(busy_share(&[(5, 5)], &[(5, 5)], &all), 0.0);
        assert_eq!(
            busy_share(&[(0, 0), (0, 0)], &[(30, 100), (10, 100)], &|cpu| cpu == 1),
            0.1
        );
    }

    #[test]
    fn the_kinds_come_from_the_cluster_types_in_any_order() {
        // The M5 order: cpu0 to cpu5 efficiency, cpu6 to cpu9 performance, listed out of order.
        let clusters: Vec<(usize, u8)> = [7, 0, 9, 1, 2, 6, 3, 4, 8, 5]
            .into_iter()
            .map(|cpu| (cpu, if cpu < 6 { b'E' } else { b'P' }))
            .collect();
        let kinds = kinds_of(&clusters, 4, 6).unwrap();
        assert_eq!(kinds.performance, [6, 7, 8, 9]);
        assert_eq!(kinds.efficiency, [0, 1, 2, 3, 4, 5]);
        assert_eq!(kinds_of(&clusters, 6, 4), None);
        assert_eq!(kinds_of(&[], 4, 6), None);
        assert_eq!(kinds_of(&[(0, b'P'), (1, b'P')], 2, 0), None);
    }

    #[test]
    fn a_sample_of_this_mac_has_threads_memory_and_capacity() {
        let mut sampler = MacSampler::default();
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
