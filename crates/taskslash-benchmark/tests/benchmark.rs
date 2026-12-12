//! The benchmark end to end against a fake `TASKSLASH_BIN`: a shell script that records each
//! run, answers `history` with a canned row, and needs no daemon.

use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The fake. `run` logs "<key> <kind> <cwd>" and the environment it got, then takes the canned
/// row for run n: line n of `rows`, else `default-<side>`, else `default`. A build (`--kind`)
/// runs its command for real. `history <key>` prints the last row taken for that key.
const FAKE: &str = r#"#!/bin/sh
d="$FAKE_DIR"
case "$1" in
run)
  shift; key=""; kind=""
  while [ "$1" != "--" ]; do
    case "$1" in
      --name) key="$2"; shift 2 ;;
      --kind) kind="$2"; shift 2 ;;
      *) shift ;;
    esac
  done
  shift
  n=$(( $(cat "$d/count" 2>/dev/null || echo 0) + 1 ))
  echo "$n" > "$d/count"
  printf '%s %s %s\n' "$key" "$kind" "$PWD" >> "$d/log"
  env | sort > "$d/env-$n"
  if [ -n "$kind" ]; then
    "$@"
    exit $?
  fi
  side="${key##*-}"
  row=$(sed -n "${n}p" "$d/rows" 2>/dev/null)
  if [ -z "$row" ] && [ -f "$d/default-$side" ]; then row=$(cat "$d/default-$side"); fi
  if [ -z "$row" ]; then row=$(cat "$d/default"); fi
  printf '{"id":%s,"key":"%s",%s}' "$n" "$key" "$row" > "$d/row-$key"
  # Only builtins between the marker and the exec: a non-interactive sh that gets SIGINT while it
  # waits on a child goes on once the child exits, so a signal sent before the marker can be lost.
  if [ -n "$FAKE_SLEEP" ]; then : > "$d/sleeping"; exec sleep "$FAKE_SLEEP"; fi
  code=$(printf '%s' "$row" | sed -n 's/.*"exit_code":\([0-9]*\).*/\1/p')
  exit "${code:-0}"
  ;;
history)
  if [ -f "$d/row-$2" ]; then
    printf '{"estimate":{},"runs":[%s]}\n' "$(cat "$d/row-$2")"
  else
    echo '{"estimate":{},"runs":[]}'
  fi
  ;;
esac
"#;

/// A row the benchmark counts when `cpu_some` is at most 40: measured and exit 0.
fn row(wall_ms: u32, cpu_some: &str) -> String {
    format!(
        r#""wall_ms":{wall_ms},"cpu_usec":150000,"peak_mem_bytes":2097152,"exit_code":0,"machine_cpu_some":{cpu_some}"#
    )
}

/// A directory of its own under `TMPDIR`, holding the fake and what it records; removed on drop.
struct Fake {
    dir: PathBuf,
}

impl Fake {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tkbench-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("tmp")).unwrap();
        let bin = dir.join("taskslash");
        fs::write(&bin, FAKE).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("default"), row(200, "2.5")).unwrap();
        Self { dir }
    }

    fn set(&self, name: &str, content: &str) {
        fs::write(self.dir.join(name), content).unwrap();
    }

    /// The benchmark, with the fake as `TASKSLASH_BIN` and `TMPDIR` inside this directory.
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_taskslash-benchmark"));
        command
            .args(args)
            .env("TASKSLASH_BIN", self.dir.join("taskslash"))
            .env("FAKE_DIR", &self.dir)
            .env("TMPDIR", self.dir.join("tmp"))
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// The fixed environment `run_clean_env` gives the benchmark: only what the fake needs.
    fn clean_env(&self) -> Vec<(String, String)> {
        let path = std::env::var("PATH").unwrap_or_default();
        let mut env = vec![
            (
                "FAKE_DIR".to_owned(),
                self.dir.to_string_lossy().into_owned(),
            ),
            ("HOME".to_owned(), self.dir.to_string_lossy().into_owned()),
            ("PATH".to_owned(), path),
            (
                "TASKSLASH_BIN".to_owned(),
                self.dir.join("taskslash").to_string_lossy().into_owned(),
            ),
            (
                "TMPDIR".to_owned(),
                self.dir.join("tmp").to_string_lossy().into_owned(),
            ),
        ];
        env.sort();
        env
    }

    /// `run` with the parent environment cleared down to `clean_env`.
    fn run_clean_env(&self, args: &[&str]) -> Output {
        let mut command = self.command(args);
        command.env_clear().envs(self.clean_env());
        command.output().unwrap()
    }

    /// `run`, but a benchmark still going after `CAP_DEADLINE` is killed and fails the test
    /// instead of hanging it. Output goes to files here, so no pipe can fill and block it.
    fn run_bounded(&self, args: &[&str]) -> Output {
        const CAP_DEADLINE: Duration = Duration::from_secs(30);
        let (out_path, err_path) = (self.dir.join("bounded-out"), self.dir.join("bounded-err"));
        let mut child = self
            .command(args)
            .stdout(fs::File::create(&out_path).unwrap())
            .stderr(fs::File::create(&err_path).unwrap())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + CAP_DEADLINE;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("benchmark did not stop at the round cap");
            }
            thread::sleep(Duration::from_millis(50));
        };
        Output {
            status,
            stdout: fs::read(&out_path).unwrap(),
            stderr: fs::read(&err_path).unwrap(),
        }
    }

    /// Each run's key, kind and directory, in the order the fake saw them.
    fn log(&self) -> Vec<(String, String, String)> {
        fs::read_to_string(self.dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let mut parts = line.splitn(3, ' ');
                let mut next = || parts.next().unwrap_or_default().to_owned();
                (next(), next(), next())
            })
            .collect()
    }

    /// The side index of each measured run, in order.
    fn sides(&self) -> Vec<usize> {
        self.log()
            .iter()
            .filter(|(_, kind, _)| kind.is_empty())
            .map(|(key, _, _)| key.rsplit('-').next().unwrap().parse().unwrap())
            .collect()
    }

    /// The whole environment run `run` got, less the names the fake's shell adds itself.
    fn child_env(&self, run: usize) -> Vec<String> {
        let mut env: Vec<String> = fs::read_to_string(self.dir.join(format!("env-{run}")))
            .unwrap()
            .lines()
            .filter(|line| {
                let name = line.split('=').next().unwrap_or_default();
                !["PWD", "OLDPWD", "SHLVL", "_"].contains(&name)
            })
            .map(str::to_owned)
            .collect();
        env.sort();
        env
    }

    /// What is left in the benchmark's `TMPDIR`.
    fn leftovers(&self) -> Vec<String> {
        fs::read_dir(self.dir.join("tmp"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

const TWO_COMMANDS: &[&str] = &["--cmd", "sleep 0.2", "--cmd", "sleep 0.3", "--runs", "5"];

#[test]
fn sides_take_turns_after_one_warm_up_each() {
    let fake = Fake::new("turns");
    let out = fake.run(TWO_COMMANDS);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    // Two warm-ups, then five rounds of A then B.
    assert_eq!(fake.sides(), [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1]);
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(table.starts_with("side"), "{table}");
    assert!(
        table.contains("no real difference between A and B (p=1)"),
        "{table}"
    );
}

#[test]
fn a_clear_difference_is_real() {
    let fake = Fake::new("verdict");
    fake.set("default-0", &row(200, "1.0"));
    fake.set("default-1", &row(300, "1.0"));
    let out = fake.run(TWO_COMMANDS);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(table.contains("B is slower than A by 50.0% (p="), "{table}");
    let mut json_args = TWO_COMMANDS.to_vec();
    json_args.push("--json");
    let report = json(&fake.run(&json_args));
    assert_eq!(report["sides"][0]["label"], "A");
    assert_eq!(report["sides"][0]["runs"], 5);
    assert_eq!(report["sides"][1]["wall_s"]["median"], 0.3);
    assert_eq!(report["sides"][0]["cpu_s"]["median"], 0.15);
    assert_eq!(report["sides"][0]["peak_mib"]["median"], 2.0);
    let comparison = &report["comparisons"][0];
    assert_eq!(comparison["a"], "A");
    assert_eq!(comparison["b"], "B");
    assert_eq!(comparison["faster"], "A");
    assert_eq!(comparison["by_pct"], 50.0);
    assert_eq!(comparison["real"], true);
    assert!(comparison["p"].as_f64().unwrap() < 0.05);
}

#[test]
fn a_busy_or_unsampled_run_is_dropped_and_its_side_runs_again() {
    let fake = Fake::new("calm");
    let busy = row(200, "90.0");
    let unsampled = row(200, "null");
    let calm = row(200, "2.5");
    // Busy warm-ups count all the same; then B's first two runs are dropped.
    fake.set(
        "rows",
        &[&busy, &busy, &calm, &busy, &calm, &unsampled]
            .map(String::as_str)
            .join("\n"),
    );
    let mut args = TWO_COMMANDS.to_vec();
    args.push("--json");
    let out = fake.run(&args);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    // A is done after round 5; B needs two more.
    assert_eq!(fake.sides(), [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 1, 1]);
    let report = json(&out);
    assert_eq!(report["sides"][0]["runs"], 5);
    assert_eq!(report["sides"][0]["dropped"], 0);
    assert_eq!(report["sides"][1]["runs"], 5);
    assert_eq!(report["sides"][1]["dropped"], 2);
    assert!(stderr(&out).contains("B dropped, no machine sample fell inside it"));
}

#[test]
fn a_run_at_exactly_the_calm_threshold_counts_and_one_just_above_is_dropped() {
    let fake = Fake::new("boundary");
    fake.set("default-0", &row(200, "40.0"));
    fake.set("default-1", &row(200, "2.5"));
    let calm = row(200, "40.0");
    let above = row(200, "40.1");
    let ok = row(200, "2.5");
    // Warm-ups, then B's first two measured runs sit just above the threshold.
    fake.set(
        "rows",
        &[&calm, &ok, &calm, &above, &calm, &above]
            .map(String::as_str)
            .join("\n"),
    );
    let mut args = TWO_COMMANDS.to_vec();
    args.push("--json");
    let out = fake.run(&args);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let report = json(&out);
    assert_eq!(report["sides"][0]["runs"], 5);
    assert_eq!(report["sides"][0]["dropped"], 0);
    assert_eq!(report["sides"][1]["runs"], 5);
    assert_eq!(report["sides"][1]["dropped"], 2);
}

#[test]
fn a_machine_that_is_never_calm_stops_at_the_round_cap() {
    let fake = Fake::new("cap");
    fake.set("default", &row(200, "90.0"));
    let out = fake.run_bounded(TWO_COMMANDS);
    assert_eq!(out.status.code(), Some(1));
    // Two warm-ups, then 4 * 5 rounds of two runs.
    assert_eq!(fake.sides().len(), 2 + 40);
    assert!(
        stderr(&out).contains("machine never calm: 40 of 40 runs dropped"),
        "{}",
        stderr(&out)
    );
    // What it has is still printed: a table with nothing calm and no verdict.
    let table = String::from_utf8_lossy(&out.stdout);
    assert!(table.starts_with("side"), "{table}");
    assert!(!table.contains("difference"), "{table}");
}

#[test]
fn an_unmeasured_run_stops_the_benchmark() {
    let fake = Fake::new("unmeasured");
    fake.set(
        "default",
        r#""wall_ms":200,"cpu_usec":null,"peak_mem_bytes":null,"exit_code":0,"machine_cpu_some":1.0"#,
    );
    let out = fake.run(TWO_COMMANDS);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("taskslash benchmark needs measured runs (a systemd user session)"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fake.sides(), [0]);
}

#[test]
fn a_failing_run_names_its_side_and_code() {
    let fake = Fake::new("fails");
    let calm = row(200, "2.5");
    let failing = calm.replace(r#""exit_code":0"#, r#""exit_code":3"#);
    fake.set("rows", &format!("{calm}\n{failing}"));
    let out = fake.run(TWO_COMMANDS);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("side B failed: exit 3 (taskslash logs --run 2)"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn every_call_records_under_keys_of_its_own() {
    let fake = Fake::new("keys");
    let id_of = |out: &Output, from: usize| {
        assert_eq!(out.status.code(), Some(0), "{}", stderr(out));
        let keys: Vec<String> = fake.log()[from..]
            .iter()
            .map(|(key, _, _)| key.clone())
            .collect();
        let id = keys[0].strip_prefix("benchmark-").unwrap()[..8].to_owned();
        assert!(
            id.chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
            "{id}"
        );
        let own = [format!("benchmark-{id}-0"), format!("benchmark-{id}-1")];
        assert!(keys.iter().all(|key| own.contains(key)), "{keys:?}");
        id
    };
    let first = id_of(&fake.run(TWO_COMMANDS), 0);
    let second = id_of(&fake.run(TWO_COMMANDS), 12);
    assert_ne!(first, second);
}

#[test]
fn a_flag_side_adds_only_its_toggleslash_variable() {
    let fake = Fake::new("env-flag");
    let out = fake.run_clean_env(&[
        "--flag",
        "bench-demo.x",
        "--variations",
        r#""on",{"n":1}"#,
        "--runs",
        "5",
        "--json",
        "--",
        "true",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    for (run, value) in [(1, r#""on""#), (2, r#"{"n":1}"#)] {
        let mut expected: Vec<String> = fake
            .clean_env()
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        expected.push(format!("TGL_FLAG_BENCH_DEMO_X={value}"));
        expected.sort();
        assert_eq!(fake.child_env(run), expected);
    }
    let report = json(&out);
    assert_eq!(report["sides"][0]["label"], r#""on""#);
    assert_eq!(report["sides"][1]["label"], r#"{"n":1}"#);
}

#[test]
fn more_than_two_variations_each_meet_the_first() {
    let fake = Fake::new("three");
    let out = fake.run(&[
        "--flag",
        "k",
        "--variations",
        "1,2,3",
        "--runs",
        "5",
        "--json",
        "--",
        "true",
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let report = json(&out);
    let pairs: Vec<(&str, &str)> = report["comparisons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["a"].as_str().unwrap(), c["b"].as_str().unwrap()))
        .collect();
    assert_eq!(pairs, [("1", "2"), ("1", "3")]);
}

#[test]
fn usage_errors_exit_2() {
    let fake = Fake::new("usage");
    let out = fake.run(&["--cmd", "true"]);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(fake.log().is_empty());
    let out = fake
        .command(TWO_COMMANDS)
        .env_remove("TASKSLASH_BIN")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// git in `dir`, blind to the user's and the system's git configuration.
fn git_in(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid");
    command
}

/// A git repository of two commits inside `fake`'s directory, each holding a `version` file.
fn repo(fake: &Fake) -> PathBuf {
    let repo = fake.dir.join("repo");
    fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let out = git_in(&repo).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr(&out));
    };
    git(&["init", "--quiet"]);
    for version in ["1", "2"] {
        fs::write(repo.join("version"), version).unwrap();
        git(&["add", "version"]);
        git(&["commit", "--quiet", "-m", version]);
    }
    repo
}

fn worktree_count(repo: &Path) -> usize {
    let out = git_in(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count()
}

fn commits(fake: &Fake, repo: &Path, build: &str) -> Command {
    let mut command = fake.command(&[
        "--commits",
        "HEAD~1",
        "HEAD",
        "--build",
        build,
        "--runs",
        "5",
        "--",
        "true",
    ]);
    command
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

#[test]
fn commits_run_in_worktrees_that_are_gone_after_a_success() {
    let fake = Fake::new("commits-ok");
    let repo = repo(&fake);
    let out = commits(&fake, &repo, "cat version > built")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let log = fake.log();
    // One build per rev, unmeasured, each in its own worktree; then the runs, each in its rev's.
    assert_eq!((log[0].1.as_str(), log[1].1.as_str()), ("build", "build"));
    assert!(
        log[0].2.ends_with("/side-0") && log[1].2.ends_with("/side-1"),
        "{log:?}"
    );
    assert!(log[0].2.contains("/tmp/benchmark-"), "{log:?}");
    for (key, _, cwd) in &log[2..] {
        let side = key.rsplit('-').next().unwrap();
        assert!(
            cwd.ends_with(&format!("/side-{side}")),
            "{key} ran in {cwd}"
        );
    }
    assert!(String::from_utf8_lossy(&out.stdout).contains("HEAD~1"));
    assert!(fake.leftovers().is_empty(), "{:?}", fake.leftovers());
    assert_eq!(worktree_count(&repo), 1);
}

#[test]
fn a_failed_build_names_its_rev_and_leaves_no_worktree() {
    let fake = Fake::new("commits-fail");
    let repo = repo(&fake);
    // Builds at the first commit, fails at the second.
    let out = commits(&fake, &repo, r#"test "$(cat version)" = 1 || exit 4"#)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--build failed in HEAD: exit 4"),
        "{}",
        stderr(&out)
    );
    assert!(fake.leftovers().is_empty(), "{:?}", fake.leftovers());
    assert_eq!(worktree_count(&repo), 1);
}

#[test]
fn sigint_passes_the_signal_on_and_leaves_no_worktree() {
    let fake = Fake::new("commits-sigint");
    let repo = repo(&fake);
    let child = commits(&fake, &repo, "true")
        .env("FAKE_SLEEP", "30")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The two builds have run and the first warm-up is in its sleep once the marker is there.
    // The fake waits on children before it, so a signal sent earlier can be lost in that wait.
    let deadline = Instant::now() + Duration::from_secs(20);
    while !fake.dir.join("sleeping").exists() {
        assert!(Instant::now() < deadline, "the warm-up never started");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fake.leftovers().len(), 1);
    assert_eq!(worktree_count(&repo), 3);
    let started = Instant::now();
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    let out = child.wait_with_output().unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "the warm-up was not stopped: {elapsed:?}"
    );
    assert_eq!(out.status.code(), Some(130), "{}", stderr(&out));
    assert!(stderr(&out).contains("interrupted"), "{}", stderr(&out));
    assert!(fake.leftovers().is_empty(), "{:?}", fake.leftovers());
    assert_eq!(worktree_count(&repo), 1);
}
