//! The efficiency-core weight: what one efficiency core counts for against one performance core.
//!
//! `taskslash cores --measure` runs a fixed integer loop on one core of each kind and stores the
//! ratio of the two rates in `cores.json`, beside the database. The daemon reads the file once at
//! start and uses the stored weight only when the chip and both core counts match this machine;
//! else it uses [`DEFAULT_EFFICIENCY_WEIGHT`].
//!
//! The loop is one thread, so it does not see two threads sharing one core (SMT on Intel
//! performance cores), and it runs at single-core clocks, which can differ from the clocks with
//! every core busy.

use crate::Error;
use crate::sampler::{CoreKinds, DEFAULT_EFFICIENCY_WEIGHT};
use serde::{Deserialize, Serialize};
use std::fs;
use std::hint::black_box;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The file's name, in the database's directory.
const FILE: &str = "cores.json";
/// How long the loop runs on each kind in one round, in thread CPU time.
const RUN: Duration = Duration::from_secs(1);
/// Rounds per kind; each kind's rate is the median.
const ROUNDS: usize = 3;
/// Tries of one macOS run before the round is refused for running on the wrong kind.
#[cfg(target_os = "macos")]
const TRIES: usize = 3;
/// The busiest the machine may be over the second before the measure.
const MAX_BUSY: f64 = 0.15;
/// The share of a run's busy ticks that must land on its own kind (macOS).
#[cfg(any(target_os = "macos", test))]
const OWN_KIND: f64 = 0.8;
/// Loop steps in one batch.
const BATCH: u32 = 100_000;
/// Fewer busy ticks than this past other work (half a run at 100 Hz) mean the run was not seen.
#[cfg(any(target_os = "macos", test))]
const MIN_TICKS: f64 = 50.0;

/// What `cores.json` holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    pub efficiency_weight: f64,
    /// Loop batches per second of the measuring thread's own CPU time.
    pub performance_rate: f64,
    pub efficiency_rate: f64,
    pub chip: String,
    pub performance_cores: usize,
    pub efficiency_cores: usize,
    /// RFC 3339, UTC.
    pub measured_at: String,
}

/// What the stored weight is matched against: this machine's chip and the allowed CPUs of each kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Machine {
    pub chip: String,
    pub performance_cores: usize,
    pub efficiency_cores: usize,
}

/// The weight in use, and where it came from.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Weight {
    pub value: f64,
    /// When the stored weight was measured; `None` for the default.
    pub measured_at: Option<String>,
    /// Why the default is used, when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why_default: Option<String>,
}

impl Default for Weight {
    fn default() -> Self {
        Self {
            value: DEFAULT_EFFICIENCY_WEIGHT,
            measured_at: None,
            why_default: Some("not measured".into()),
        }
    }
}

impl Weight {
    fn default_because(why: impl Into<String>) -> Self {
        Self {
            why_default: Some(why.into()),
            ..Self::default()
        }
    }
}

/// `cores.json` in the directory of the database (`TASKSLASH_DB`'s, else the state directory).
pub fn path() -> Result<PathBuf, Error> {
    let db = crate::db_path()?;
    Ok(db.parent().unwrap_or_else(|| Path::new(".")).join(FILE))
}

/// The stored measurement; `Ok(None)` when there is no file, `Err` when it cannot be read or parsed.
pub fn read(path: &Path) -> Result<Option<Stored>, String> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{} does not parse: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Writes `stored` to `path` whole or not at all: a temp file beside it, then a rename.
pub fn write(path: &Path, stored: &Stored) -> Result<(), Error> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)
        .map_err(|e| Error::new(format!("cannot create {}: {e}", dir.display())))?;
    let temp = dir.join(format!(".{FILE}.{}", std::process::id()));
    let fail = |e: std::io::Error| Error::new(format!("cannot write {}: {e}", path.display()));
    let mut json = serde_json::to_string_pretty(stored).map_err(|e| Error::new(e.to_string()))?;
    json.push('\n');
    let mut file = fs::File::create(&temp).map_err(fail)?;
    file.write_all(json.as_bytes()).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    fs::rename(&temp, path).map_err(|e| {
        let _ = fs::remove_file(&temp);
        fail(e)
    })
}

/// The weight to use on `machine` given what was read from the file: the stored weight when its
/// chip and both counts match, else the default with the reason.
#[must_use]
pub fn resolve(stored: &Result<Option<Stored>, String>, machine: &Machine) -> Weight {
    match stored {
        Err(e) => Weight::default_because(e.clone()),
        Ok(None) => Weight::default(),
        Ok(Some(s)) if s.chip != machine.chip => {
            Weight::default_because(format!("measured on {}, this is {}", s.chip, machine.chip))
        }
        Ok(Some(s))
            if (s.performance_cores, s.efficiency_cores)
                != (machine.performance_cores, machine.efficiency_cores) =>
        {
            Weight::default_because(format!(
                "measured with {} performance and {} efficiency cores, this has {} and {}",
                s.performance_cores,
                s.efficiency_cores,
                machine.performance_cores,
                machine.efficiency_cores
            ))
        }
        Ok(Some(s)) => Weight {
            value: s.efficiency_weight,
            measured_at: Some(s.measured_at.clone()),
            why_default: None,
        },
    }
}

/// This machine, from its chip and core kinds; `None` on a one-kind machine.
#[must_use]
pub fn this_machine() -> Option<Machine> {
    Some(machine_of(&core_kinds()?))
}

fn machine_of(kinds: &CoreKinds) -> Machine {
    Machine {
        chip: chip().unwrap_or_else(|| "unknown".into()),
        performance_cores: kinds.performance.len(),
        efficiency_cores: kinds.efficiency.len(),
    }
}

/// The weight the daemon uses, read once at its start; `None` on a one-kind machine. Says on
/// stderr which weight it is, and why when it is the default.
#[must_use]
pub fn for_daemon() -> Option<Weight> {
    let machine = this_machine()?;
    let weight = match path() {
        Ok(path) => resolve(&read(&path), &machine),
        Err(e) => Weight::default_because(e.to_string()),
    };
    match &weight.why_default {
        None => eprintln!(
            "taskslash: efficiency core = {:.2}, measured {}",
            weight.value,
            weight.measured_at.as_deref().unwrap_or("")
        ),
        Some(why) => eprintln!(
            "taskslash: efficiency core = {:.2} (default): {why}",
            weight.value
        ),
    }
    Some(weight)
}

/// What `cores --measure` did.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Measure {
    /// One kind of core: nothing to weigh, nothing stored.
    OneKind,
    Stored {
        stored: Stored,
        path: PathBuf,
    },
}

/// Measures this machine and stores the weight. Refuses (an `Err`, nothing stored) when the machine
/// was over 15% busy in the second before, a macOS round ran on the wrong kind 3 times, or the
/// weight is outside 0.1 to 1.0.
pub fn measure() -> Result<Measure, Error> {
    let Some(kinds) = core_kinds() else {
        return Ok(Measure::OneKind);
    };
    let machine = machine_of(&kinds);
    let path = path()?;
    let busy = busy_over(Duration::from_secs(1));
    if busy > MAX_BUSY {
        return Err(Error::new(format!(
            "the machine is {:.0}% busy (over {:.0}%): measure on an idle machine",
            busy * 100.0,
            MAX_BUSY * 100.0
        )));
    }
    let (mut performance, mut efficiency) = (Vec::new(), Vec::new());
    for _ in 0..ROUNDS {
        performance.push(run_on(Kind::Performance, &kinds).map_err(Error::new)?);
        efficiency.push(run_on(Kind::Efficiency, &kinds).map_err(Error::new)?);
    }
    let (performance_rate, efficiency_rate) = (median(&mut performance), median(&mut efficiency));
    let weight = weight_of(efficiency_rate, performance_rate);
    if !(0.1..=1.0).contains(&weight) {
        return Err(Error::new(format!(
            "the measured weight {weight:.2} is outside 0.1 to 1.0 (performance {performance_rate:.0}, efficiency {efficiency_rate:.0} batches/s)"
        )));
    }
    let stored = Stored {
        efficiency_weight: weight,
        performance_rate: (performance_rate * 10.0).round() / 10.0,
        efficiency_rate: (efficiency_rate * 10.0).round() / 10.0,
        chip: machine.chip,
        performance_cores: machine.performance_cores,
        efficiency_cores: machine.efficiency_cores,
        measured_at: crate::procfs::rfc3339(std::time::SystemTime::now()),
    };
    write(&path, &stored)?;
    Ok(Measure::Stored { stored, path })
}

/// Batches per second of CPU time; 0 when no CPU time passed.
#[must_use]
pub fn rate(batches: u64, cpu_secs: f64) -> f64 {
    if cpu_secs > 0.0 {
        batches as f64 / cpu_secs
    } else {
        0.0
    }
}

/// The middle value (the mean of the two middle ones for an even count); 0 for none.
#[must_use]
pub fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    match values.len() {
        0 => 0.0,
        n if n % 2 == 1 => values[n / 2],
        n => f64::midpoint(values[n / 2 - 1], values[n / 2]),
    }
}

/// The efficiency rate over the performance rate, rounded to 2 places; 0 with no performance rate.
#[must_use]
pub fn weight_of(efficiency_rate: f64, performance_rate: f64) -> f64 {
    if performance_rate > 0.0 {
        (efficiency_rate / performance_rate * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// The share of a run's busy ticks that fell on `own` CPUs. `base` to `before` is a quiet
/// stretch just before the run; its busy ticks times `scale` (the run's length over the
/// stretch's) are other work, taken off each CPU before the shares are counted. Under a run's
/// worth of ticks left in all (`min`) reads as 0, so a run hidden by other work never passes.
#[cfg(any(target_os = "macos", test))]
#[expect(clippy::cast_precision_loss, reason = "tick counts are far below 2^52")]
fn own_share(
    base: &[(u64, u64)],
    before: &[(u64, u64)],
    after: &[(u64, u64)],
    scale: f64,
    own: &[usize],
) -> f64 {
    let (mut mine, mut all) = (0.0, 0.0);
    for (cpu, ((b, old), new)) in base.iter().zip(before).zip(after).enumerate() {
        let other = old.0.saturating_sub(b.0) as f64 * scale;
        let added = (new.0.saturating_sub(old.0) as f64 - other).max(0.0);
        all += added;
        if own.contains(&cpu) {
            mine += added;
        }
    }
    if all < MIN_TICKS { 0.0 } else { mine / all }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Performance,
    Efficiency,
}

impl Kind {
    fn cpus(self, kinds: &CoreKinds) -> &[usize] {
        match self {
            Self::Performance => &kinds.performance,
            Self::Efficiency => &kinds.efficiency,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Performance => "performance",
            Self::Efficiency => "efficiency",
        }
    }
}

/// This thread's own CPU time, in seconds.
fn thread_cpu() -> f64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid out-pointer for the one timespec the call writes.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut now) };
    now.tv_sec as f64 + now.tv_nsec as f64 * 1e-9
}

/// Runs the fixed loop for `RUN` of this thread's CPU time; batches per CPU second.
fn spin() -> f64 {
    let start = thread_cpu();
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut batches = 0u64;
    let mut elapsed = 0.0;
    while elapsed < RUN.as_secs_f64() {
        for _ in 0..BATCH {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
        }
        black_box(x);
        batches += 1;
        elapsed = thread_cpu() - start;
    }
    rate(batches, elapsed)
}

/// One run on `kind`, on a thread of its own pinned to that kind.
#[cfg(target_os = "linux")]
fn run_on(kind: Kind, kinds: &CoreKinds) -> Result<f64, String> {
    let cpu = kind.cpus(kinds)[0];
    std::thread::spawn(move || {
        // SAFETY: an all-zero cpu_set_t is the empty set; CPU_SET writes one bit inside it, and
        // sched_setaffinity(0) pins only this thread.
        let pinned = unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            libc::CPU_SET(cpu, &mut set);
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &raw const set)
        };
        if pinned != 0 {
            return Err(format!(
                "cannot pin to CPU {cpu}: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(spin())
    })
    .join()
    .map_err(|_| format!("the {} run failed", kind.name()))?
}

/// One run on `kind`. macOS has no pinning, so the thread's QoS class steers it: user interactive
/// for the performance cores; for the efficiency cores, utility while user interactive helpers
/// keep every performance core busy (a background thread alone runs on an idle performance core).
/// The per-CPU ticks prove where it ran: the busy ticks of a quarter second just before, scaled
/// to the run, are taken off as other work, and under 80% of what is left on its own kind is
/// tried again, and refused after 3 tries.
#[cfg(target_os = "macos")]
fn run_on(kind: Kind, kinds: &CoreKinds) -> Result<f64, String> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;
    const BASE: Duration = Duration::from_millis(250);
    let own = kind.cpus(kinds).to_vec();
    let stop = Arc::new(AtomicBool::new(false));
    let helpers: Vec<_> = if kind == Kind::Efficiency {
        (0..kinds.performance.len())
            .map(|_| {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    // SAFETY: sets this thread's own QoS class; no pointers.
                    unsafe {
                        libc::pthread_set_qos_class_self_np(
                            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
                            0,
                        )
                    };
                    let mut x = 1u64;
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..10_000 {
                            x ^= x << 13;
                            x ^= x >> 7;
                            x ^= x << 17;
                        }
                        std::hint::black_box(x);
                    }
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let class = match kind {
        Kind::Performance => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        Kind::Efficiency => libc::qos_class_t::QOS_CLASS_UTILITY,
    };
    let mut outcome = Err(String::new());
    let mut last = 0.0;
    for _ in 0..TRIES {
        let own = own.clone();
        let run = std::thread::spawn(move || {
            // SAFETY: sets this thread's own QoS class; no pointers.
            unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
            let base = crate::sampler::cpu_ticks();
            std::thread::sleep(BASE);
            let before = crate::sampler::cpu_ticks();
            let started = Instant::now();
            let rate = spin();
            let scale = started.elapsed().as_secs_f64() / BASE.as_secs_f64();
            let share = match (base, before, crate::sampler::cpu_ticks()) {
                (Some(base), Some(before), Some(after)) => {
                    own_share(&base, &before, &after, scale, &own)
                }
                _ => 0.0,
            };
            (rate, share)
        })
        .join();
        match run {
            Err(_) => {
                outcome = Err(format!("the {} run failed", kind.name()));
                break;
            }
            Ok((rate, share)) if share >= OWN_KIND => {
                outcome = Ok(rate);
                break;
            }
            Ok((_, share)) => last = share,
        }
    }
    stop.store(true, Ordering::Relaxed);
    for helper in helpers {
        let _ = helper.join();
    }
    outcome.map_err(|e| {
        if e.is_empty() {
            format!(
                "the {} run kept off its own cores ({:.0}% of its ticks on them, under {:.0}%)",
                kind.name(),
                last * 100.0,
                OWN_KIND * 100.0
            )
        } else {
            e
        }
    })
}

#[cfg(target_os = "linux")]
fn core_kinds() -> Option<CoreKinds> {
    crate::sampler::core_kinds()
}

#[cfg(target_os = "macos")]
fn core_kinds() -> Option<CoreKinds> {
    crate::sampler::core_kinds()
}

#[cfg(target_os = "linux")]
fn busy_over(over: Duration) -> f64 {
    crate::sampler::busy_over(over)
}

#[cfg(target_os = "macos")]
fn busy_over(over: Duration) -> f64 {
    crate::sampler::busy_over(over)
}

/// Linux: the first `model name` in /proc/cpuinfo.
#[cfg(target_os = "linux")]
fn chip() -> Option<String> {
    chip_of(&fs::read_to_string("/proc/cpuinfo").ok()?)
}

#[cfg(target_os = "macos")]
fn chip() -> Option<String> {
    crate::sampler::mac_chip()
}

/// The first `model name` of a /proc/cpuinfo.
#[cfg(any(target_os = "linux", test))]
fn chip_of(cpuinfo: &str) -> Option<String> {
    cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == "model name").then(|| value.trim().to_owned())
    })
}

#[cfg(test)]
mod tests;
