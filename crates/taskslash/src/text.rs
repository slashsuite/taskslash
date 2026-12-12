//! The plain text forms of `status` and `history`.

/// How wide the `where` column of the run table is.
const WHERE_WIDTH: usize = 12;

/// `name` in at most `width` characters: a longer one cut from the left to `..` and its last
/// `width - 2`.
fn cut_left(name: &str, width: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= width {
        return name.to_owned();
    }
    let tail: String = chars[chars.len() - (width - 2)..].iter().collect();
    format!("..{tail}")
}

/// One header line and one line per key: when it last ran, how many runs, the last exit code (`-`
/// when its client went away), the worktree it last ran in, and the key, whole, last.
pub fn keys_text(keys: &[KeySummary]) -> String {
    let mut out = format!(
        "{:<24}  {:>6}  {:>4}  {:<12}  key\n",
        "last_run", "runs", "exit", "where"
    );
    for k in keys {
        out.push_str(&format!(
            "{:<24}  {:>6}  {:>4}  {:<12}  {}\n",
            k.last_started_at,
            k.runs,
            k.last_exit_code.map_or("-".to_owned(), |c| c.to_string()),
            cut_left(worktree(&k.last_submitter), WHERE_WIDTH),
            k.key
        ));
    }
    out
}

use std::time::{SystemTime, UNIX_EPOCH};
use taskslash_core::Cancelled;
use taskslash_core::admission::ordinal;
use taskslash_core::cores::{Machine, Measure, Weight};
use taskslash_core::estimate::{Estimate, Source};
use taskslash_core::procfs::{epoch_secs, local_time};
use taskslash_core::protocol::{
    DaemonInfo, KeySummary, Quiet, Run, Status, WaitingStatus, Was, worktree,
};

/// How long, read at a glance: `45s`, `1m05s` past a minute, `2h03m` past an hour.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "clamped to 0 first; past u64::MAX seconds saturates, which a display can take"
)]
pub fn duration(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// How long a job that started `started_at` (RFC 3339) has run at `now`; `-` when it cannot be read.
fn running_for(started_at: &str, now: SystemTime) -> String {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    epoch_secs(started_at)
        .and_then(|at| u64::try_from(at).ok())
        .map_or("-".to_owned(), |at| duration(now.saturating_sub(at) as f64))
}

/// What `taskslash why <job>` prints for a running job: `running`, and a second line when it is
/// marked possibly stuck.
pub fn running_text(quiet: &Quiet) -> String {
    let mut out = "running\n".to_owned();
    if quiet.possibly_stuck {
        out.push_str(&format!(
            "possibly stuck: no output and no CPU for {}",
            duration(quiet.quiet_s.unwrap_or(0) as f64)
        ));
        if let (Some(after), Some(kind)) = (quiet.stuck_after_s, quiet.kind) {
            out.push_str(&format!(
                " (marked after {} for {kind} jobs)",
                duration(after as f64)
            ));
        }
        out.push('\n');
    }
    out
}

/// One line per waiting job, as `taskslash why` with no job prints it, or `nothing is waiting`.
pub fn waiting_text(waiting: &[WaitingStatus]) -> String {
    if waiting.is_empty() {
        return "nothing is waiting\n".to_owned();
    }
    let mut out = String::new();
    for w in waiting {
        let reason = if w.reason.is_empty() {
            "not considered yet"
        } else {
            &w.reason
        };
        out.push_str(&format!(
            "job {} {} {}: {reason}\n",
            w.job,
            worktree(&w.submitter),
            w.key
        ));
    }
    out
}

/// The daemon's build, pid and how long it has run at `now` (since when, local time), and when its
/// build is not this one's, that this one differs: after an install, the daemon still running the
/// old build shows here.
fn daemon_line(daemon: Option<&DaemonInfo>, now: SystemTime) -> String {
    let Some(d) = daemon else {
        return format!(
            "daemon    older than this taskslash ({}), which names its build\n",
            taskslash_core::VERSION
        );
    };
    let mut line = format!(
        "daemon    {}, pid {}, up {}",
        d.version,
        d.pid,
        running_for(&d.started_at, now)
    );
    if let Some((date, time)) = local_time(&d.started_at) {
        line.push_str(&format!(" (since {date} {time})"));
    }
    if d.version != taskslash_core::VERSION {
        line.push_str(&format!(
            "; this taskslash is {}, a different build",
            taskslash_core::VERSION
        ));
    }
    line.push('\n');
    line
}

/// What `cores` prints: each kind's count and the weight with where it came from; a one-kind
/// machine needs none. `daemon` is the weight a running daemon uses, when one answers.
pub fn cores_text(
    machine: Option<&Machine>,
    weight: Option<&Weight>,
    daemon: Option<f64>,
) -> String {
    let (Some(m), Some(w)) = (machine, weight) else {
        return "one kind of core: no weight needed\n".to_owned();
    };
    let source = match (&w.measured_at, &w.why_default) {
        (Some(at), _) => format!("measured {at}"),
        (None, Some(why)) => format!("default: {why}"),
        (None, None) => "default".to_owned(),
    };
    let mut out = format!(
        "{} performance cores, {} efficiency cores ({})\nefficiency core = {:.2}, {source}\n",
        m.performance_cores, m.efficiency_cores, m.chip, w.value
    );
    if let Some(d) = daemon.filter(|d| (d - w.value).abs() > 1e-9) {
        out.push_str(&format!(
            "the daemon uses {d:.2}; restart it to use the new weight\n"
        ));
    }
    out
}

/// `cores --json`: `{"machine":null}` on a one-kind machine.
pub fn cores_json(
    machine: Option<&Machine>,
    weight: Option<&Weight>,
    daemon: Option<f64>,
) -> String {
    let value = serde_json::json!({
        "machine": machine,
        "efficiency_weight": weight.map(|w| w.value),
        "measured_at": weight.and_then(|w| w.measured_at.as_deref()),
        "why_default": weight.and_then(|w| w.why_default.as_deref()),
        "daemon_weight": daemon,
    });
    format!("{value}\n")
}

/// What `cores --measure` prints: both rates and the new weight, or that none is needed.
pub fn measure_text(measured: &Measure) -> String {
    match measured {
        Measure::OneKind => "one kind of core: no weight needed\n".to_owned(),
        Measure::Stored { stored, path } => format!(
            "performance {:.0} batches/s, efficiency {:.0} batches/s ({})\n\
             efficiency core = {:.2}, stored in {}\n\
             the daemon uses it after a restart\n",
            stored.performance_rate,
            stored.efficiency_rate,
            stored.chip,
            stored.efficiency_weight,
            path.display()
        ),
    }
}

/// A few lines: the daemon, CPU, the three `some avg10` pressures, memory, each disk, each mount, each job
/// (how long it has run at `now`, and its worktree), or that no job runs or waits.
pub fn status_text(status: &Status, now: SystemTime) -> String {
    let m = &status.machine;
    let pct = |share: f64| format!("{:.0}%", share * 100.0);
    let mut out = daemon_line(status.daemon.as_ref(), now);
    let kinds = match (
        m.cpu.performance_cores,
        m.cpu.performance_busy,
        m.cpu.efficiency_cores,
        m.cpu.efficiency_busy,
    ) {
        (Some(p), Some(p_busy), Some(e), Some(e_busy)) => format!(
            ", {p} performance {}, {e} efficiency {}, efficiency core = {:.2}{}",
            pct(p_busy),
            pct(e_busy),
            m.cpu.weight(),
            if m.cpu.efficiency_weight_measured.is_some() {
                ""
            } else {
                " (default)"
            }
        ),
        _ => String::new(),
    };
    out.push_str(&format!(
        "cpu       {} busy on {} threads ({} online){kinds}, load {:.2} {:.2} {:.2}\n",
        pct(m.cpu.busy),
        m.cpu.threads,
        m.cpu.threads_online,
        m.load[0],
        m.load[1],
        m.load[2]
    ));
    out.push_str(&format!(
        "pressure  cpu {:.2}  memory {:.2}  io {:.2}  (some avg10, %)\n",
        m.cpu.pressure.some_avg10, m.memory.pressure.some_avg10, m.io.pressure.some_avg10
    ));
    out.push_str(&format!(
        "memory    {} MiB available of {} MiB, swap {} of {} MiB free\n",
        m.memory.available_mib, m.memory.total_mib, m.memory.swap_free_mib, m.memory.swap_total_mib
    ));
    for disk in &m.io.disks {
        out.push_str(&format!(
            "disk      {} {} busy, {:.1} MiB/s written\n",
            disk.name,
            pct(disk.busy),
            disk.write_mib_s
        ));
    }
    for mount in &m.mounts {
        out.push_str(&format!(
            "mount     {} {} MiB free of {} MiB ({} used)\n",
            mount.path,
            mount.free_mib,
            mount.total_mib,
            pct(mount.used)
        ));
    }
    for job in &status.jobs {
        let cpu = job
            .cpu_threads
            .map_or("-".to_owned(), |t| format!("{t:.2}"));
        let mem = job.mem_mib.map_or("-".to_owned(), |m| m.to_string());
        out.push_str(&format!(
            "job {}  {}  {}  {} ({}) {cpu} threads {mem} MiB",
            job.job,
            running_for(&job.started_at, now),
            worktree(&job.submitter),
            job.key,
            job.class
        ));
        if job.possibly_stuck {
            out.push_str(&format!(
                "  possibly stuck, quiet {}",
                duration(job.quiet_s.unwrap_or(0) as f64)
            ));
        }
        out.push('\n');
    }
    for w in &status.waiting {
        let class = match w.effective_class {
            Some(raised) => format!("{}, as {raised}", w.class),
            None => w.class.to_string(),
        };
        out.push_str(&format!(
            "waiting {}  {}  {} ({}, {class}) {:.0}s ({} in line): {}\n",
            w.job,
            worktree(&w.submitter),
            w.key,
            w.kind,
            w.waited_s,
            ordinal(w.position),
            w.reason
        ));
    }
    if status.jobs.is_empty() && status.waiting.is_empty() {
        out.push_str("no jobs running or waiting\n");
    }
    out
}

/// Two lines: each figure with where it came from, then how many runs fed it.
pub fn estimate_text(e: &Estimate) -> String {
    let from = |source: Source| match source {
        Source::History => "history",
        Source::Default => "default",
        Source::Given => "given",
    };
    let peak = e
        .cpu_peak_5s
        .map_or(String::new(), |p| format!(", peak {p:.2} over 5s"));
    let duration = e.duration_s.map_or("-".to_owned(), |d| format!("{d:.1}s"));
    format!(
        "estimate  cpu {:.2} threads{peak} ({}), memory {} MiB ({}), write {:.2} MiB/s ({}), \
         duration {duration} ({})\nsamples   {} measured, {} calm\n",
        e.cpu_threads,
        from(e.source.cpu),
        e.mem_mib,
        from(e.source.mem),
        e.write_mib_s,
        from(e.source.io),
        from(e.source.duration),
        e.samples.measured,
        e.samples.calm,
    )
}

/// One header line and one line per run, `-` for a cost that was not measured, and the worktree
/// it ran in (cut to 12 characters), so no line is over 120 columns.
pub fn table(runs: &[Run]) -> String {
    const MIB: f64 = (1u64 << 20) as f64;
    let mut out = format!(
        "{:>6}  {:<24}  {:>8}  {:>8}  {:>11}  {:>12}  {:>11}  {:>4}  {:>6}  {}\n",
        "id",
        "started_at",
        "wall",
        "cpu_s",
        "peak_cpu_5s",
        "peak_mem_mib",
        "written_mib",
        "exit",
        "cached",
        "where"
    );
    for run in runs {
        let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_owned());
        let mib = |v: Option<i64>| or_dash(v.map(|b| format!("{:.1}", b as f64 / MIB)));
        out.push_str(&format!(
            "{:>6}  {:<24}  {:>8}  {:>8}  {:>11}  {:>12}  {:>11}  {:>4}  {:>6}  {}\n",
            run.id,
            run.started_at,
            format!("{:.1}s", run.wall_ms as f64 / 1000.0),
            or_dash(run.cpu_usec.map(|u| format!("{:.2}", u as f64 / 1e6))),
            or_dash(run.peak_cpu_5s.map(|p| format!("{p:.2}"))),
            mib(run.peak_mem_bytes),
            mib(run.written_bytes),
            or_dash(run.exit_code.map(|c| c.to_string())),
            or_dash(run.cached.map(|c| if c { "yes" } else { "no" }.to_owned())),
            cut_left(worktree(&run.submitter), WHERE_WIDTH),
        ));
    }
    out
}

/// What `taskslash cancel <job>` prints on stdout (`Ok`), or its error message (`Err`, exit 1).
pub fn cancel_text(cancelled: &Cancelled, job: u64, grace_s: u64) -> Result<String, String> {
    match cancelled {
        Cancelled::Now { was, already: true } => Ok(format!(
            "job {job} is already being cancelled (it was {})\n",
            was.as_str()
        )),
        Cancelled::Now {
            was: Was::Waiting, ..
        } => Ok(format!("job {job} cancelled (was waiting)\n")),
        Cancelled::Now { .. } if grace_s == 0 => {
            Ok(format!("job {job} cancelled (was running; SIGKILL sent)\n"))
        }
        Cancelled::Now { .. } => Ok(format!(
            "job {job} cancelled (was running; SIGTERM sent, SIGKILL in {grace_s}s if it has not ended)\n"
        )),
        Cancelled::NotHeld(ended) => {
            let how = ended
                .as_ref()
                .map(|ended| format!("\n  {}", ended.sentence(job)))
                .unwrap_or_default();
            Err(format!(
                "job {job} is not waiting or running{how}\n  (taskslash status lists jobs)"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use taskslash_core::cores::Stored;
    use taskslash_core::estimate::estimate;
    use taskslash_core::protocol::{Class, JobEnded, JobStatus, Kind, Launch};
    use taskslash_core::sampler::MachineSnapshot;

    fn machine() -> MachineSnapshot {
        let calm = r#"{"some_avg10":0.0,"some_avg60":0.0,"full_avg10":0.0,"full_avg60":0.0}"#;
        serde_json::from_str(&format!(
            r#"{{"sampled_at":"2026-11-17T00:00:00.000Z",
"cpu":{{"threads":16,"threads_online":16,"busy":0.42,"pressure":{calm}}},
"memory":{{"total_mib":65536,"available_mib":49152,"swap_total_mib":0,"swap_free_mib":0,"pressure":{calm}}},
"io":{{"pressure":{calm},"disks":[]}},
"mounts":[],
"load":[3.5,2.0,1.0]}}"#
        ))
        .unwrap()
    }

    fn waiting(job: u64, key: &str, reason: &str) -> WaitingStatus {
        WaitingStatus {
            job,
            key: key.into(),
            kind: Kind::Build,
            class: Class::Normal,
            effective_class: None,
            submitter: "/home/me/dev/shop.wt-2".into(),
            waited_s: 65.0,
            position: 1,
            reason: reason.into(),
            why: None,
            estimate: estimate(&[], Kind::Build),
        }
    }

    /// 2026-11-17T00:00:00Z.
    fn midnight() -> SystemTime {
        UNIX_EPOCH
            + Duration::from_secs(
                epoch_secs("2026-11-17T00:00:00.000Z")
                    .unwrap()
                    .unsigned_abs(),
            )
    }

    fn run() -> Run {
        Run {
            id: 1,
            key: "t1".into(),
            kind: Kind::Command,
            argv: vec!["sh".into(), "-c".into(), "exit 4".into()],
            cwd: "/work".into(),
            class: Class::Normal,
            submitter: "/work".into(),
            launch: Launch::Plain,
            started_at: "2026-11-16T02:17:44.464Z".into(),
            wall_ms: 1234,
            cpu_usec: None,
            peak_cpu_5s: None,
            peak_mem_bytes: None,
            written_bytes: None,
            exit_code: Some(4),
            machine_cpu_some: None,
            machine_mem_some: None,
            machine_io_some: None,
            cached: None,
            moon_hash: None,
            log_path: None,
        }
    }

    fn cpu_line(machine: MachineSnapshot) -> String {
        let status = Status {
            daemon: None,
            machine,
            jobs: vec![],
            waiting: vec![],
        };
        status_text(&status, midnight())
            .lines()
            .find(|line| line.starts_with("cpu"))
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_one_kind_machine_shows_its_cpu_line_as_before() {
        assert_eq!(
            cpu_line(machine()),
            "cpu       42% busy on 16 threads (16 online), load 3.50 2.00 1.00"
        );
    }

    #[test]
    fn a_two_kind_machine_shows_each_kind_and_its_busy_share() {
        let mut m = machine();
        m.cpu.threads = 10;
        m.cpu.threads_online = 10;
        m.cpu.performance_cores = Some(4);
        m.cpu.efficiency_cores = Some(6);
        m.cpu.performance_busy = Some(0.6);
        m.cpu.efficiency_busy = Some(0.2);
        assert_eq!(
            cpu_line(m),
            "cpu       42% busy on 10 threads (10 online), 4 performance 60%, 6 efficiency 20%, \
             efficiency core = 0.50 (default), load 3.50 2.00 1.00"
        );
    }

    #[test]
    fn a_two_kind_machine_with_a_measured_weight_shows_it() {
        let mut m = machine();
        m.cpu.threads = 10;
        m.cpu.threads_online = 10;
        m.cpu.performance_cores = Some(4);
        m.cpu.efficiency_cores = Some(6);
        m.cpu.performance_busy = Some(0.6);
        m.cpu.efficiency_busy = Some(0.2);
        m.cpu.efficiency_weight = Some(0.42);
        m.cpu.efficiency_weight_measured = Some("2026-12-12T20:00:00.000Z".into());
        assert_eq!(
            cpu_line(m),
            "cpu       42% busy on 10 threads (10 online), 4 performance 60%, 6 efficiency 20%, \
             efficiency core = 0.42, load 3.50 2.00 1.00"
        );
    }

    fn m5() -> Machine {
        Machine {
            chip: "Apple M5".into(),
            performance_cores: 4,
            efficiency_cores: 6,
        }
    }

    #[test]
    fn cores_says_the_weight_and_where_it_came_from() {
        let measured = Weight {
            value: 0.42,
            measured_at: Some("2026-12-12T20:00:00.000Z".into()),
            why_default: None,
        };
        assert_eq!(
            cores_text(Some(&m5()), Some(&measured), Some(0.42)),
            "4 performance cores, 6 efficiency cores (Apple M5)\n\
             efficiency core = 0.42, measured 2026-12-12T20:00:00.000Z\n"
        );
        assert_eq!(
            cores_text(Some(&m5()), Some(&measured), Some(0.5))
                .lines()
                .last(),
            Some("the daemon uses 0.50; restart it to use the new weight")
        );
        let default = Weight {
            value: 0.5,
            measured_at: None,
            why_default: Some("measured on Apple M4, this is Apple M5".into()),
        };
        assert_eq!(
            cores_text(Some(&m5()), Some(&default), None).lines().nth(1),
            Some("efficiency core = 0.50, default: measured on Apple M4, this is Apple M5")
        );
        assert_eq!(
            cores_text(None, None, None),
            "one kind of core: no weight needed\n"
        );
        assert_eq!(
            cores_json(None, None, None),
            "{\"daemon_weight\":null,\"efficiency_weight\":null,\"machine\":null,\"measured_at\":null,\"why_default\":null}\n"
        );
    }

    #[test]
    fn measure_prints_both_rates_and_the_new_weight() {
        let stored = Stored {
            efficiency_weight: 0.42,
            performance_rate: 6512.0,
            efficiency_rate: 2735.0,
            chip: "Apple M5".into(),
            performance_cores: 4,
            efficiency_cores: 6,
            measured_at: "2026-12-12T20:00:00.000Z".into(),
        };
        let text = measure_text(&Measure::Stored {
            stored,
            path: "/s/cores.json".into(),
        });
        assert_eq!(
            text,
            "performance 6512 batches/s, efficiency 2735 batches/s (Apple M5)\n\
             efficiency core = 0.42, stored in /s/cores.json\n\
             the daemon uses it after a restart\n"
        );
        assert_eq!(
            measure_text(&Measure::OneKind),
            "one kind of core: no weight needed\n"
        );
    }

    #[test]
    fn a_plain_run_shows_a_dash_for_each_cost() {
        let text = table(&[run()]);
        let line: Vec<&str> = text.lines().nth(1).unwrap().split_whitespace().collect();
        assert_eq!(
            line,
            [
                "1",
                "2026-11-16T02:17:44.464Z",
                "1.2s",
                "-",
                "-",
                "-",
                "-",
                "4",
                "-",
                "work"
            ]
        );
    }

    #[test]
    fn an_estimate_with_no_history_says_default_for_each_figure() {
        let text = estimate_text(&estimate(&[], Kind::Typecheck));
        assert_eq!(
            text,
            "estimate  cpu 2.00 threads (default), memory 3072 MiB (default), \
             write 0.00 MiB/s (default), duration - (default)\n\
             samples   0 measured, 0 calm\n"
        );
    }

    #[test]
    fn a_run_table_line_stays_within_120_columns_for_long_values() {
        let long = Run {
            id: 999_999,
            key: "a-very-long-repository-name/with-a-project:and-a-long-task-name".into(),
            submitter: "/home/someone/dev/a-very-long-worktree-directory-name".into(),
            wall_ms: 9_999_999,
            cpu_usec: Some(99_999_000_000),
            peak_cpu_5s: Some(64.0),
            peak_mem_bytes: Some(99_999 << 20),
            written_bytes: Some(99_999 << 20),
            exit_code: Some(255),
            cached: Some(false),
            ..run()
        };
        let text = table(&[long]);
        for line in text.lines() {
            assert!(
                line.chars().count() <= 120,
                "{} columns: {line}",
                line.len()
            );
        }
        assert!(
            text.lines().nth(1).unwrap().ends_with("  ..ctory-name"),
            "{text}"
        );
    }

    #[test]
    fn a_short_name_is_kept_and_a_long_one_cut_from_the_left() {
        assert_eq!(cut_left("shop", 12), "shop");
        assert_eq!(cut_left("taskslash.tk", 12), "taskslash.tk");
        assert_eq!(cut_left("taskslash.tk-35", 12), "..lash.tk-35");
    }

    #[test]
    fn keys_text_puts_the_key_last_and_whole() {
        let keys = [KeySummary {
            key: "shop/web:test with a long name past every column".into(),
            runs: 12,
            last_started_at: "2026-11-17T09:00:00.000Z".into(),
            last_exit_code: None,
            last_submitter: "/dev/shop".into(),
        }];
        let text = keys_text(&keys);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["last_run", "runs", "exit", "where", "key"]
        );
        assert_eq!(
            lines[1],
            "2026-11-17T09:00:00.000Z      12     -  shop          \
             shop/web:test with a long name past every column"
        );
    }

    #[test]
    fn status_names_the_daemons_build_and_how_long_it_has_run() {
        let daemon = |version: &str| DaemonInfo {
            version: version.into(),
            started_at: "2026-11-16T22:55:00.000Z".into(),
            pid: 4242,
        };
        let same = daemon_line(Some(&daemon(taskslash_core::VERSION)), midnight());
        assert!(
            same.starts_with(&format!(
                "daemon    {}, pid 4242, up 1h05m (since ",
                taskslash_core::VERSION
            )),
            "{same}"
        );
        assert!(!same.contains("different"), "{same}");
        let old = daemon_line(Some(&daemon("0.0.9 (0000000)")), midnight());
        assert!(
            old.starts_with("daemon    0.0.9 (0000000), pid 4242, up 1h05m"),
            "{old}"
        );
        assert!(
            old.ends_with(&format!(
                "; this taskslash is {}, a different build\n",
                taskslash_core::VERSION
            )),
            "{old}"
        );
        let older = daemon_line(None, midnight());
        assert!(
            older.starts_with("daemon    older than this taskslash"),
            "{older}"
        );
    }

    #[test]
    fn status_says_when_nothing_runs_or_waits() {
        let status = Status {
            daemon: None,
            machine: machine(),
            jobs: vec![],
            waiting: vec![],
        };
        let text = status_text(&status, midnight());
        assert!(text.ends_with("\nno jobs running or waiting\n"), "{text}");
    }

    #[test]
    fn a_running_job_shows_how_long_it_has_run_and_its_worktree() {
        let job = JobStatus {
            job: 3,
            key: "shop/web:test".into(),
            kind: Kind::Test,
            class: Class::Normal,
            submitter: "/home/me/dev/shop.wt-1".into(),
            started_at: "2026-11-16T23:59:48.000Z".into(),
            cpu_threads: Some(1.31),
            mem_mib: Some(706),
            estimate: estimate(&[], Kind::Test),
            log_path: "/logs/3.log".into(),
            quiet_s: None,
            possibly_stuck: false,
        };
        let status = Status {
            daemon: None,
            machine: machine(),
            jobs: vec![job],
            waiting: vec![waiting(
                4,
                "shop/web:build",
                "cpu pressure 90% over the 40% gate",
            )],
        };
        let text = status_text(&status, midnight());
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines.contains(&"job 3  12s  shop.wt-1  shop/web:test (normal) 1.31 threads 706 MiB"),
            "{text}"
        );
        assert!(
            lines.contains(
                &"waiting 4  shop.wt-2  shop/web:build (build, normal) 65s (1st in line): \
                  cpu pressure 90% over the 40% gate"
            ),
            "{text}"
        );
        assert!(!text.contains("no jobs running"), "{text}");
    }

    #[test]
    fn cancel_says_where_the_job_was_and_what_was_sent() {
        let now = |was, already| Cancelled::Now { was, already };
        assert_eq!(
            cancel_text(&now(Was::Running, false), 12, 0).unwrap(),
            "job 12 cancelled (was running; SIGKILL sent)\n"
        );
        assert_eq!(
            cancel_text(&now(Was::Running, true), 12, 10).unwrap(),
            "job 12 is already being cancelled (it was running)\n"
        );
        assert_eq!(
            cancel_text(&Cancelled::NotHeld(Some(JobEnded::NeverRan)), 12, 10).unwrap_err(),
            "job 12 is not waiting or running\n  job 12 ended without running (it left the queue, \
             or its client went before it started)\n  (taskslash status lists jobs)"
        );
    }

    #[test]
    fn a_possibly_stuck_job_says_so_on_its_status_line() {
        let job = |quiet_s, possibly_stuck| JobStatus {
            job: 3,
            key: "shop/web:build".into(),
            kind: Kind::Build,
            class: Class::Normal,
            submitter: "/home/me/dev/shop.wt-1".into(),
            started_at: "2026-11-16T23:40:00.000Z".into(),
            cpu_threads: Some(0.0),
            mem_mib: Some(80),
            estimate: estimate(&[], Kind::Build),
            log_path: "/logs/3.log".into(),
            quiet_s,
            possibly_stuck,
        };
        let text = |job| {
            status_text(
                &Status {
                    daemon: None,
                    machine: machine(),
                    jobs: vec![job],
                    waiting: vec![],
                },
                midnight(),
            )
        };
        let stuck = text(job(Some(720), true));
        assert!(
            stuck.lines().any(|l| l
                == "job 3  20m00s  shop.wt-1  shop/web:build (normal) 0.00 threads 80 MiB  \
                    possibly stuck, quiet 12m00s"),
            "{stuck}"
        );
        let quiet = text(job(Some(300), false));
        assert!(
            quiet
                .lines()
                .any(|l| l
                    == "job 3  20m00s  shop.wt-1  shop/web:build (normal) 0.00 threads 80 MiB"),
            "{quiet}"
        );
    }

    #[test]
    fn why_says_a_running_job_is_possibly_stuck_and_after_how_long() {
        assert_eq!(running_text(&Quiet::default()), "running\n");
        let calm = Quiet {
            kind: Some(Kind::Build),
            quiet_s: Some(300),
            possibly_stuck: false,
            stuck_after_s: Some(600),
        };
        assert_eq!(running_text(&calm), "running\n");
        let stuck = Quiet {
            quiet_s: Some(720),
            possibly_stuck: true,
            ..calm
        };
        assert_eq!(
            running_text(&stuck),
            "running\npossibly stuck: no output and no CPU for 12m00s (marked after 10m00s for build jobs)\n"
        );
    }

    #[test]
    fn durations_read_in_seconds_then_minutes_then_hours() {
        assert_eq!(duration(12.0), "12s");
        assert_eq!(duration(65.0), "1m05s");
        assert_eq!(duration(3720.0), "1h02m");
        assert_eq!(running_for("not a time", midnight()), "-");
    }

    #[test]
    fn why_with_no_job_lists_each_waiting_job_or_says_none_waits() {
        assert_eq!(waiting_text(&[]), "nothing is waiting\n");
        let text = waiting_text(&[
            waiting(
                18,
                "shop/web:test",
                "cpu needs 4.0, free 1.5; held by build (job 3)",
            ),
            waiting(19, "lint", ""),
        ]);
        assert_eq!(
            text,
            "job 18 shop.wt-2 shop/web:test: cpu needs 4.0, free 1.5; held by build (job 3)\n\
             job 19 shop.wt-2 lint: not considered yet\n"
        );
    }
}
