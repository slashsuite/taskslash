use super::{State, info, tree};
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn pid(child: &Child) -> libc::pid_t {
    libc::pid_t::try_from(child.id()).unwrap()
}

/// Polls `pid` until its state is `want`, for at most 5 s.
fn wait_for(pid: libc::pid_t, want: State) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = info(pid).map(|i| i.state);
        if state == Some(want) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{pid} is {state:?}, never {want:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn the_tree_finds_a_grandchild() {
    // sh starts a sh that starts a sleep; the inner shell prints the sleep's pid.
    let mut outer = Command::new("sh")
        .args(["-c", "sh -c 'sleep 600 & echo $!; wait' & wait"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(outer.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let sleep: libc::pid_t = line.trim().parse().unwrap();
    let found = tree(pid(&outer));
    // SAFETY: a plain kill of a pid this test started.
    unsafe { libc::kill(sleep, libc::SIGKILL) };
    outer.wait().unwrap();
    assert_eq!(found.first(), Some(&pid(&outer)), "{found:?}");
    assert!(found.contains(&sleep), "no grandchild {sleep} in {found:?}");
    assert_eq!(found.len(), 3, "{found:?}");
}

#[test]
fn info_reads_the_parent_group_state_and_a_steady_start_time() {
    let mut child = Command::new("sleep")
        .arg("600")
        .process_group(0)
        .spawn()
        .unwrap();
    let child_pid = pid(&child);
    let first = info(child_pid).unwrap();
    // SAFETY: getpid cannot fail.
    assert_eq!(first.ppid, unsafe { libc::getpid() });
    assert_eq!(first.pgid, child_pid);
    assert_eq!(first.state, State::Running);
    assert!(first.since.is_some());
    thread::sleep(Duration::from_millis(50));
    assert_eq!(info(child_pid).unwrap().since, first.since);

    // SAFETY: plain signals to a pid this test started and has not reaped.
    unsafe { libc::kill(child_pid, libc::SIGSTOP) };
    wait_for(child_pid, State::Stopped);
    // SAFETY: as above.
    unsafe { libc::kill(child_pid, libc::SIGKILL) };
    // Not waited on yet, so it stays a zombie for the read.
    wait_for(child_pid, State::Zombie);
    child.wait().unwrap();
    assert_eq!(info(child_pid), None);
}
