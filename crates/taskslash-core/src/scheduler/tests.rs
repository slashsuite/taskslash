//! The queue and `admit` against a fake `seen`.

use super::*;
use crate::admission::tests::machine;
use crate::estimate::estimate;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

fn submit(s: &mut Scheduler, id: u64, key: &str) -> Receiver<Admitted> {
    let (start, started) = mpsc::channel();
    let job = Job {
        id,
        key: key.to_owned(),
        kind: Kind::Command,
        estimate: estimate(&[], Kind::Command),
        vouched: false,
        class: Class::Normal,
        submitter: "/work".into(),
        log: format!("/logs/{id}.log").into(),
    };
    s.submit(job, start);
    started
}

#[test]
fn one_never_seen_job_runs_at_a_time_and_seen_ones_pass_it() {
    let seen = |key: &str| key.starts_with("seen");
    let mut s = Scheduler::new(Limits::default(), machine());
    let a = submit(&mut s, 1, "new-a");
    let b = submit(&mut s, 2, "new-b");
    let c = submit(&mut s, 3, "seen-c");
    s.admit(seen);
    assert!(a.try_recv().is_ok());
    assert!(b.try_recv().is_err());
    assert!(
        c.try_recv().is_ok(),
        "a seen job behind a waiting one starts"
    );
    let (reason, _, position) = s.waiting(2).unwrap();
    assert_eq!(
        reason.to_string(),
        "another never-seen job is running: new-a (job 1)"
    );
    assert_eq!(position, 1);
    assert!(s.waiting(1).is_none());

    let (_, waiting) = s.status();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].key, "new-b");

    assert!(s.finish(1).is_some());
    s.admit(seen);
    assert!(b.try_recv().is_ok());
    assert!(!s.leave(2), "a started job is not on the queue");
}

#[test]
fn a_job_that_leaves_the_queue_never_starts() {
    let mut s = Scheduler::new(Limits::default(), machine());
    let _a = submit(&mut s, 1, "new-a");
    let b = submit(&mut s, 2, "new-b");
    s.admit(|_| false);
    assert!(s.leave(2));
    s.finish(1);
    s.admit(|_| false);
    assert!(b.try_recv().is_err());
    assert!(s.status().1.is_empty());
}

#[test]
fn a_run_keeps_the_mean_of_the_samples_taken_while_it_ran() {
    let mut s = Scheduler::new(Limits::default(), machine());
    let _a = submit(&mut s, 1, "a");
    let mut machine = machine();
    s.sample(&machine); // before it started: not counted
    s.admit(|_| true);
    for (cpu, mem) in [(10.0, 1.0), (50.0, 0.0), (0.0, 0.5)] {
        machine.cpu.pressure.some_avg10 = cpu;
        machine.memory.pressure.some_avg10 = mem;
        machine.io.pressure.some_avg10 = 3.0;
        s.sample(&machine);
    }
    let pressure = s.finish(1).unwrap().pressure();
    assert_eq!(
        pressure,
        RunPressure {
            cpu: Some(20.0),
            mem: Some(0.5),
            io: Some(3.0)
        }
    );

    let _b = submit(&mut s, 2, "b");
    s.admit(|_| true);
    assert_eq!(s.finish(2).unwrap().pressure(), RunPressure::default());
}

#[test]
fn an_unmeasured_job_is_not_counted_again_as_unmanaged() {
    // 10 threads, an 8.5 thread budget. A plain job estimated at 4 threads really uses 4, so the
    // machine shows 4 busy threads; a second 4 thread job still fits (4 + 4 = 8).
    let mut s = Scheduler::new(Limits::default(), machine());
    let submit4 = |s: &mut Scheduler, id: u64| {
        let (start, started) = mpsc::channel();
        let mut estimate = estimate(&[], Kind::Command);
        estimate.cpu_threads = 4.0;
        let job = Job {
            id,
            key: format!("k{id}"),
            kind: Kind::Command,
            estimate,
            vouched: true,
            class: Class::Normal,
            submitter: "/work".into(),
            log: format!("/logs/{id}.log").into(),
        };
        s.submit(job, start);
        started
    };
    let first = submit4(&mut s, 1);
    s.admit(|_| true);
    assert!(first.try_recv().is_ok());
    let mut busy = machine();
    busy.cpu.busy = 0.4;
    for _ in 0..30 {
        s.sample(&busy);
    }
    let second = submit4(&mut s, 2);
    s.admit(|_| true);
    assert!(
        second.try_recv().is_ok(),
        "{:?}",
        s.waiting(2).map(|w| w.0.to_string())
    );
}

#[test]
fn a_measured_job_below_its_estimate_does_not_hide_outside_load() {
    // A measured job estimated at 4 uses 0.5 now; outside work uses 3.5, so the machine shows 4.
    // Unmanaged is 3.5, committed 4 + 3.5 = 7.5, and a 4 thread job must wait (11.5 > 8.5).
    let mut s = Scheduler::new(Limits::default(), machine());
    let mut estimate = estimate(&[], Kind::Command);
    estimate.cpu_threads = 4.0;
    let job = |id: u64| Job {
        id,
        key: format!("k{id}"),
        kind: Kind::Command,
        estimate: estimate.clone(),
        vouched: true,
        class: Class::Normal,
        submitter: "/work".into(),
        log: format!("/logs/{id}.log").into(),
    };
    let (start, _first) = mpsc::channel();
    s.submit(job(1), start);
    s.admit(|_| true);
    let live = LiveReading::default();
    *lock(&live) = Some(Live {
        cpu_threads: 0.5,
        mem_mib: 10,
        peak_mem_mib: 10,
        write_mib_s: 0.0,
    });
    s.set_live(1, live);
    let mut busy = machine();
    busy.cpu.busy = 0.4;
    for _ in 0..30 {
        s.sample(&busy);
    }
    let (start, second) = mpsc::channel();
    s.submit(job(2), start);
    s.admit(|_| true);
    assert!(second.try_recv().is_err());
    let (reason, ..) = s.waiting(2).unwrap();
    assert!(
        reason.to_string().starts_with("cpu needs 4.0, free 1.0"),
        "{reason}"
    );
}

/// A scratch directory for one test's logs, removed when it drops.
struct Logs(PathBuf);

impl Logs {
    fn new(test: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("taskslash-quiet-{}-{test}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// A log holding `text`.
    fn with(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Logs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Starts job `id` of `kind` writing to `log`; keep the receiver, or it never runs.
fn start(s: &mut Scheduler, id: u64, kind: Kind, log: PathBuf) -> Receiver<Admitted> {
    let (start, started) = mpsc::channel();
    let job = Job {
        id,
        key: format!("key-{id}"),
        kind,
        estimate: estimate(&[], kind),
        vouched: true,
        class: Class::Normal,
        submitter: "/work".into(),
        log,
    };
    s.submit(job, start);
    s.admit(|_| true);
    assert!(s.running.contains_key(&id), "job {id} started");
    started
}

/// Gives job `id` a live reading of `cpu_threads`, returning it to change later.
fn measure(s: &mut Scheduler, id: u64, cpu_threads: f64) -> LiveReading {
    let live = LiveReading::default();
    *lock(&live) = Some(Live {
        cpu_threads,
        mem_mib: 10,
        peak_mem_mib: 10,
        write_mib_s: 0.0,
    });
    s.set_live(id, live.clone());
    live
}

const MIN: Duration = Duration::from_secs(60);

#[test]
fn a_job_quiet_past_its_threshold_is_marked_possibly_stuck() {
    let logs = Logs::new("marked");
    let mut s = Scheduler::new(Limits::default(), machine());
    let _a = start(&mut s, 1, Kind::Build, logs.with("1.log", "compiling\n"));
    measure(&mut s, 1, 0.0);
    let t0 = Instant::now();
    s.track_quiet(t0);
    assert_eq!(
        s.quiet(1, t0).unwrap().quiet_s,
        None,
        "the log grew from nothing"
    );
    s.track_quiet(t0 + MIN);
    let almost = s.quiet(1, t0 + 10 * MIN).unwrap();
    assert_eq!(almost.quiet_s, Some(540));
    assert!(!almost.possibly_stuck);
    let marked = s.quiet(1, t0 + 13 * MIN).unwrap();
    assert_eq!(
        marked,
        Quiet {
            kind: Some(Kind::Build),
            quiet_s: Some(720),
            possibly_stuck: true,
            stuck_after_s: Some(600),
        }
    );
    let (jobs, _) = s.status_at(t0 + 13 * MIN);
    assert_eq!(jobs[0].quiet_s, Some(720));
    assert!(jobs[0].possibly_stuck);
    assert!(s.quiet(2, t0).is_none(), "a job that is not running");
}

#[test]
fn output_or_cpu_clears_the_mark() {
    let logs = Logs::new("cleared");
    let log = logs.with("1.log", "compiling\n");
    let mut s = Scheduler::new(Limits::default(), machine());
    let _a = start(&mut s, 1, Kind::Build, log.clone());
    let live = measure(&mut s, 1, 0.0);
    let t0 = Instant::now();
    s.track_quiet(t0);
    s.track_quiet(t0 + MIN);
    assert!(s.quiet(1, t0 + 20 * MIN).unwrap().possibly_stuck);

    fs::write(&log, "compiling\nlinking\n").unwrap();
    s.track_quiet(t0 + 20 * MIN);
    let q = s.quiet(1, t0 + 40 * MIN).unwrap();
    assert_eq!((q.quiet_s, q.possibly_stuck), (None, false), "the log grew");

    s.track_quiet(t0 + 21 * MIN);
    assert!(
        s.quiet(1, t0 + 40 * MIN).unwrap().possibly_stuck,
        "quiet again"
    );
    lock(&live).as_mut().unwrap().cpu_threads = 0.5;
    s.track_quiet(t0 + 40 * MIN);
    let q = s.quiet(1, t0 + 60 * MIN).unwrap();
    assert_eq!((q.quiet_s, q.possibly_stuck), (None, false), "it used CPU");
}

#[test]
fn an_unmeasured_job_or_one_with_no_log_is_never_marked() {
    let logs = Logs::new("never");
    let mut s = Scheduler::new(Limits::default(), machine());
    let _a = start(&mut s, 1, Kind::Build, logs.with("1.log", ""));
    let _b = start(&mut s, 2, Kind::Build, logs.0.join("missing.log"));
    measure(&mut s, 2, 0.0);
    let t0 = Instant::now();
    for minutes in 0..30 {
        s.track_quiet(t0 + minutes * MIN);
    }
    for id in [1, 2] {
        let q = s.quiet(id, t0 + 60 * MIN).unwrap();
        assert_eq!((q.quiet_s, q.possibly_stuck), (None, false), "job {id}");
    }
}

#[test]
fn a_per_kind_threshold_applies_to_that_kind_only() {
    let logs = Logs::new("per-kind");
    let stuck = StuckAfter::from_vars(|name| {
        (name == "TASKSLASH_STUCK_MIN_BUILD").then(|| "30".to_owned())
    })
    .unwrap();
    let mut s = Scheduler::new(Limits::default(), machine()).with_stuck_after(stuck);
    let _a = start(&mut s, 1, Kind::Build, logs.with("1.log", ""));
    let _b = start(&mut s, 2, Kind::Test, logs.with("2.log", ""));
    measure(&mut s, 1, 0.0);
    measure(&mut s, 2, 0.0);
    let t0 = Instant::now();
    s.track_quiet(t0);
    let (build, test) = (
        s.quiet(1, t0 + 15 * MIN).unwrap(),
        s.quiet(2, t0 + 15 * MIN).unwrap(),
    );
    assert_eq!(
        (build.stuck_after_s, build.possibly_stuck),
        (Some(1800), false)
    );
    assert_eq!((test.stuck_after_s, test.possibly_stuck), (Some(600), true));
    assert!(s.quiet(1, t0 + 30 * MIN).unwrap().possibly_stuck);
}
