//! The runs: each one through `$TASKSLASH_BIN run`, read back with `$TASKSLASH_BIN history`, in
//! interleaved rounds until every side has its calm runs.

use crate::interrupt;
use serde::Deserialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::Duration;

/// The highest CPU `some avg10` a calm run may have seen: the README's calm, the line the
/// daemon's own estimates use.
const CALM_CPU_SOME: f64 = 40.0;

/// One thing being compared.
#[derive(Debug, Clone)]
pub struct Side {
    pub label: String,
    /// The key its runs are recorded under, fresh per call.
    pub key: String,
    pub argv: Vec<String>,
    /// The one variable this side adds to the environment it inherits.
    pub env: Option<(String, String)>,
    /// Where it runs; the caller's directory when `None`.
    pub cwd: Option<PathBuf>,
}

/// Why a benchmark stopped early.
#[derive(Debug)]
pub enum Stop {
    /// A run failed, was not measured, or could not be read back: exit 1.
    Failed(String),
    /// SIGINT or SIGTERM: exit 128+N.
    Interrupted(i32),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(message) => f.write_str(message),
            Self::Interrupted(_) => f.write_str("interrupted"),
        }
    }
}

/// A run as `history --json` records it; only the fields the benchmark reads.
#[derive(Debug, Clone, Deserialize)]
struct Row {
    id: i64,
    wall_ms: i64,
    cpu_usec: Option<i64>,
    peak_mem_bytes: Option<i64>,
    exit_code: Option<i32>,
    machine_cpu_some: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct History {
    runs: Vec<Row>,
}

/// What one measured run cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub wall_s: f64,
    pub cpu_s: f64,
    pub peak_mib: f64,
    /// The machine's CPU `some avg10` while it ran, when the daemon sampled it.
    pub cpu_some: Option<f64>,
}

impl Sample {
    /// A calm run: the machine's CPU pressure during it is known and at most 40.
    pub fn calm(&self) -> bool {
        self.cpu_some.is_some_and(|some| some <= CALM_CPU_SOME)
    }
}

/// A side's calm runs and how many of its runs were dropped.
#[derive(Debug, Clone, Default)]
pub struct Tally {
    pub calm: Vec<Sample>,
    pub dropped: usize,
}

/// `$TASKSLASH_BIN`, the way back into TaskSlash.
#[derive(Debug)]
pub struct Taskslash {
    bin: PathBuf,
    /// The id of the newest run read back per key, so a run that was not recorded is never
    /// mistaken for the one before it.
    last: std::collections::HashMap<String, i64>,
}

impl Taskslash {
    pub fn new(bin: PathBuf) -> Self {
        Self {
            bin,
            last: std::collections::HashMap::new(),
        }
    }

    /// Runs `argv` once through `taskslash run --name <key>`, unmeasured by the benchmark, and
    /// returns its exit code (128+N when signal N ended it).
    pub fn build(&self, key: &str, argv: &[String], cwd: &Path) -> Result<i32, Stop> {
        let mut command = self.run_command(key, Some("build"), argv);
        command.current_dir(cwd);
        let status = wait(command)?;
        Ok(code(status))
    }

    /// Runs `side` once and reads back what it cost. A run that exits non-zero, or that the
    /// daemon could not measure, stops the benchmark.
    pub fn sample(&mut self, side: &Side) -> Result<Sample, Stop> {
        let mut command = self.run_command(&side.key, None, &side.argv);
        if let Some((name, value)) = &side.env {
            command.env(name, value);
        }
        if let Some(cwd) = &side.cwd {
            command.current_dir(cwd);
        }
        let status = wait(command)?;
        let row = self.newest(&side.key).map_err(|why| {
            Stop::Failed(format!(
                "side {}: {why} (taskslash run exited {}; is the daemon running?)",
                side.label,
                code(status)
            ))
        })?;
        match row.exit_code {
            Some(0) => {}
            Some(exit) => {
                return Err(Stop::Failed(format!(
                    "side {} failed: exit {exit} (taskslash logs --run {})",
                    side.label, row.id
                )));
            }
            None => {
                return Err(Stop::Failed(format!(
                    "side {} ended without an exit code (taskslash logs --run {})",
                    side.label, row.id
                )));
            }
        }
        let (Some(cpu_usec), Some(peak)) = (row.cpu_usec, row.peak_mem_bytes) else {
            return Err(Stop::Failed(
                "taskslash benchmark needs measured runs (a systemd user session)".to_owned(),
            ));
        };
        Ok(Sample {
            wall_s: row.wall_ms as f64 / 1000.0,
            cpu_s: cpu_usec as f64 / 1e6,
            peak_mib: peak as f64 / (1024.0 * 1024.0),
            cpu_some: row.machine_cpu_some,
        })
    }

    fn run_command(&self, key: &str, kind: Option<&str>, argv: &[String]) -> Command {
        let mut command = Command::new(&self.bin);
        command.args(["run", "--name", key]);
        if let Some(kind) = kind {
            command.args(["--kind", kind]);
        }
        command
            .arg("--")
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    /// The newest run of `key`, which must be newer than the one read before it.
    fn newest(&mut self, key: &str) -> Result<Row, String> {
        let out = Command::new(&self.bin)
            .args(["history", key, "--limit", "1", "--json"])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {} history: {e}", self.bin.display()))?;
        if !out.status.success() {
            return Err(format!("no run of {key} recorded"));
        }
        let history: History = serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("cannot read taskslash history --json for {key}: {e}"))?;
        let row = history
            .runs
            .into_iter()
            .next()
            .ok_or_else(|| format!("no run of {key} recorded"))?;
        if self.last.get(key).is_some_and(|&last| last >= row.id) {
            return Err(format!("the newest run of {key} was not recorded"));
        }
        self.last.insert(key.to_owned(), row.id);
        Ok(row)
    }
}

/// Spawns `command` and waits for it. A caught SIGINT or SIGTERM is passed on to it (a
/// `taskslash run` passes it on to its command), and once it has ended the benchmark stops.
fn wait(mut command: Command) -> Result<ExitStatus, Stop> {
    if let Some(signal) = interrupt::caught() {
        return Err(Stop::Interrupted(signal));
    }
    let mut child = command.spawn().map_err(|e| {
        Stop::Failed(format!(
            "cannot run {}: {e}",
            command.get_program().to_string_lossy()
        ))
    })?;
    let mut passed_on = false;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| Stop::Failed(format!("cannot wait for a run: {e}")))?
        {
            return match interrupt::caught() {
                Some(signal) => Err(Stop::Interrupted(signal)),
                None => Ok(status),
            };
        }
        if let Some(signal) = interrupt::caught()
            && !passed_on
        {
            pass_on(&child, signal);
            passed_on = true;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn pass_on(child: &Child, signal: i32) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: kill has no memory effects; `pid` is our own child, not yet reaped.
        unsafe { libc::kill(pid, signal) };
    }
}

/// A shell's exit code for `status`: the code, or 128+N when signal N ended it.
fn code(status: ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(1)
}

/// How a benchmark's rounds went.
#[derive(Debug)]
pub struct Rounds {
    pub tallies: Vec<Tally>,
    /// Whether every side reached the fewest calm runs a verdict needs.
    pub enough: bool,
}

/// One warm-up run per side (discarded, not checked for calm), then rounds of one run per side
/// that still needs calm runs, in order, until each has `runs` or `4 * runs` rounds have run. A
/// run that is not calm is dropped, and the next round runs that side again.
pub fn rounds(
    taskslash: &mut Taskslash,
    sides: &[Side],
    runs: usize,
    min: usize,
    progress: &mut dyn FnMut(&str),
) -> Result<Rounds, Stop> {
    for side in sides {
        progress(&format!("warm-up {}", side.label));
        taskslash.sample(side)?;
    }
    let mut tallies = vec![Tally::default(); sides.len()];
    let cap = 4 * runs;
    let mut round = 0;
    while round < cap && tallies.iter().any(|t| t.calm.len() < runs) {
        round += 1;
        for (side, tally) in sides.iter().zip(tallies.iter_mut()) {
            if tally.calm.len() >= runs {
                continue;
            }
            let sample = taskslash.sample(side)?;
            if sample.calm() {
                tally.calm.push(sample);
                progress(&format!(
                    "round {round}: {} {:.3} s ({}/{runs} calm)",
                    side.label,
                    sample.wall_s,
                    tally.calm.len()
                ));
            } else {
                tally.dropped += 1;
                let why = sample.cpu_some.map_or_else(
                    || "no machine sample fell inside it".to_owned(),
                    |some| format!(
                        "cpu pressure (load stand-in on macOS) {some:.1} (calm is at most {CALM_CPU_SOME})"
                    ),
                );
                progress(&format!("round {round}: {} dropped, {why}", side.label));
            }
        }
    }
    let enough = tallies.iter().all(|t| t.calm.len() >= min);
    Ok(Rounds { tallies, enough })
}
