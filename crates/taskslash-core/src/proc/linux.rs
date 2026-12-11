//! The Linux half: `/proc/<pid>/stat` and `/proc/<pid>/task/<tid>/children`.

use super::{Info, State};
use std::fs;

/// `pid` read from `/proc/<pid>/stat`; `None` when there is no such process.
pub(crate) fn info(pid: libc::pid_t) -> Option<Info> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_stat(text: &str) -> Option<Info> {
    // The name in parentheses may hold spaces and parentheses, so read from the last `)`.
    let mut fields = text.rsplit_once(") ")?.1.split_whitespace();
    // The state is field 3, the parent field 4, the process group field 5 and the start time
    // field 22. `X` is a process being reaped, a moment past a zombie.
    let state = match fields.next()?.chars().next()? {
        'Z' | 'X' | 'x' => State::Zombie,
        'T' | 't' => State::Stopped,
        _ => State::Running,
    };
    let ppid = fields.next()?.parse().ok()?;
    let pgid = fields.next()?.parse().ok()?;
    let since = fields.nth(16).and_then(|s| s.parse().ok());
    Some(Info {
        state,
        ppid,
        pgid,
        since,
    })
}

/// Every process in process group `pgid` now, zombies included.
pub(crate) fn group_members(pgid: libc::pid_t) -> Vec<libc::pid_t> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&pid| info(pid).is_some_and(|i| i.pgid == pgid))
        .collect()
}

/// `pid` and its descendants, from each thread's `/proc/<pid>/task/<tid>/children`.
pub(crate) fn tree(pid: libc::pid_t) -> Vec<libc::pid_t> {
    let mut found = vec![pid];
    let mut next = 0;
    while let Some(&parent) = found.get(next) {
        next += 1;
        let Ok(tasks) = fs::read_dir(format!("/proc/{parent}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let children = fs::read_to_string(task.path().join("children")).unwrap_or_default();
            found.extend(
                children
                    .split_whitespace()
                    .filter_map(|c| c.parse::<libc::pid_t>().ok()),
            );
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_reads_the_state_and_start_time_past_a_name_with_parentheses() {
        let line = "42 (a) (b) c) S 1 42 42 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 98765 1000 10";
        assert_eq!(
            parse_stat(line),
            Some(Info {
                state: State::Running,
                ppid: 1,
                pgid: 42,
                since: Some(98765)
            })
        );
        assert_eq!(info(-5), None);
    }
}
