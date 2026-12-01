//! What `taskslash status` shows of the scheduler.

use super::{Scheduler, lock, round};
use crate::order;
use crate::procfs;
use crate::protocol::{JobStatus, WaitingStatus};
use std::time::Instant;

impl Scheduler {
    /// The running jobs, oldest first, and the waiting ones in the last pass's order.
    pub fn status(&self) -> (Vec<JobStatus>, Vec<WaitingStatus>) {
        self.status_at(Instant::now())
    }

    /// As `status`, measuring how long each job has been quiet up to `now`.
    pub fn status_at(&self, now: Instant) -> (Vec<JobStatus>, Vec<WaitingStatus>) {
        let jobs = self
            .running
            .values()
            .map(|r| {
                let live = r.live.as_ref().and_then(|live| *lock(live));
                let quiet = self.quiet_of(r, now);
                JobStatus {
                    job: r.job.id,
                    key: r.job.key.clone(),
                    kind: r.job.kind,
                    class: r.job.class,
                    submitter: r.job.submitter.clone(),
                    started_at: procfs::rfc3339(r.started_at),
                    cpu_threads: live.map(|l| round(l.cpu_threads, 2)),
                    mem_mib: live.map(|l| l.mem_mib),
                    estimate: r.job.estimate.clone(),
                    log_path: r.job.log.to_string_lossy().into_owned(),
                    quiet_s: quiet.quiet_s,
                    possibly_stuck: quiet.possibly_stuck,
                }
            })
            .collect();
        let waiting = self
            .queue
            .iter()
            .enumerate()
            .map(|(at, w)| WaitingStatus {
                job: w.job.id,
                key: w.job.key.clone(),
                kind: w.job.kind,
                class: w.job.class,
                effective_class: Some(order::effective(w.job.class, w.submitted_at.elapsed()))
                    .filter(|&c| c != w.job.class),
                submitter: w.job.submitter.clone(),
                waited_s: round(w.submitted_at.elapsed().as_secs_f64(), 1),
                position: at + 1,
                reason: w
                    .reason
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                why: w.reason.clone(),
                estimate: w.job.estimate.clone(),
            })
            .collect();
        (jobs, waiting)
    }
}
