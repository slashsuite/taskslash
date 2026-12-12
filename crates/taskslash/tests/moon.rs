//! `taskslash moon` through a real daemon and the repo's own moon, on a copy of the fixture
//! workspace in `tests/fixtures/moon`: `a:gen` (cache off) appends a line to `a/gen.log` and both
//! `a:typecheck` and `a:test` depend on it; `b:test` passes, `b:typecheck` fails and `b:lint`
//! depends on it. `b:test` writes `b-test-out` to stdout and `b-test-err` to stderr.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

mod common;
#[path = "common/filter.rs"]
mod filter;
#[path = "moon/fixture.rs"]
mod fixture;

use fixture::{BIN, Scratch};

/// The summary at the end of `taskslash moon`'s stdout: target to (state, cached). Each line ends
/// with the target's key in brackets (the fixture repository is named `fixture`); the indented
/// `log:` line after a failure is skipped.
fn summary(out: &Output) -> BTreeMap<String, (String, bool)> {
    let text = String::from_utf8_lossy(&out.stdout);
    let block = text.rsplit("\n\n").next().unwrap_or_default();
    block
        .lines()
        .filter(|line| !line.starts_with("  log: "))
        .map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            assert!(
                (4..=5).contains(&words.len()),
                "a summary line: {line:?}\n{text}"
            );
            assert_eq!(
                words.last().copied(),
                Some(format!("[fixture/{}]", words[0]).as_str()),
                "the key ends the line: {line:?}"
            );
            (
                words[0].to_owned(),
                (words[1].to_owned(), words.get(3) == Some(&"cached")),
            )
        })
        .collect()
}

fn states(summary: &BTreeMap<String, (String, bool)>) -> BTreeMap<&str, &str> {
    summary
        .iter()
        .map(|(t, (s, _))| (t.as_str(), s.as_str()))
        .collect()
}

/// What a plain `moon run` in `workspace` says of each target it finished, from its run report. The
/// printed lines add what the report lacks: when a failure stops moon, the report can leave out a
/// target, or call it aborted, after moon printed that it finished. There a finished line
/// (`<target> (<time>, <hash>)`) is a pass, unless moon also says `Task <target> failed to run`.
/// The lines are not enough alone: moon leaves the time out for a task that took under 1 ms, and
/// the line then reads like the one it prints at the start.
fn moon_states(out: &Output, workspace: &Path) -> BTreeMap<String, &'static str> {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut states = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line
            .trim()
            .strip_prefix("\u{25ae}\u{25ae}\u{25ae}\u{25ae} ")
        else {
            continue;
        };
        if let Some((target, inside)) = rest.split_once(" (")
            && inside.contains(", ")
        {
            states.insert(target.to_owned(), "pass");
        }
    }
    for line in text.lines() {
        if let Some(target) = line
            .split_once("Task ")
            .and_then(|(_, rest)| rest.strip_suffix(" failed to run."))
        {
            states.insert(target.to_owned(), "fail");
        }
    }
    let report = fs::read(workspace.join(".moon/cache/runReport.json")).unwrap();
    let report: Value = serde_json::from_slice(&report).unwrap();
    for action in report["actions"].as_array().unwrap() {
        if action["node"]["action"] != "run-task" {
            continue;
        }
        let state = match action["status"].as_str() {
            Some("passed") => "pass",
            Some("failed") => "fail",
            _ => continue,
        };
        let target = action["node"]["params"]["target"].as_str().unwrap();
        states.insert(target.to_owned(), state);
    }
    states
}

fn gen_lines(workspace: &Path) -> usize {
    fs::read_to_string(workspace.join("a/gen.log")).map_or(0, |text| text.lines().count())
}

#[test]
fn a_shared_uncached_dependency_runs_once_and_a_failure_exits_1() {
    let daemon = Scratch::new().daemon();
    let out = daemon.scratch.taskslash(&["moon", ":typecheck", ":test"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(gen_lines(&daemon.scratch.workspace), 1, "a:gen ran once");
    let summary = summary(&out);
    assert_eq!(
        states(&summary),
        BTreeMap::from([
            ("a:gen", "pass"),
            ("a:test", "pass"),
            ("a:typecheck", "pass"),
            ("b:test", "pass"),
            ("b:typecheck", "fail"),
        ])
    );
    // The summary is in dependency order: a:gen before what needs it.
    let text = String::from_utf8_lossy(&out.stdout);
    let at = |t: &str| text.rfind(&format!("\n{t} ")).unwrap();
    assert!(
        at("a:gen") < at("a:test") && at("a:gen") < at("a:typecheck"),
        "{text}"
    );
}

#[test]
fn a_failure_skips_what_depends_on_it() {
    let daemon = Scratch::new().daemon();
    let out = daemon.scratch.taskslash(&["moon", "b:lint"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(
        states(&summary(&out)),
        BTreeMap::from([("b:lint", "skipped"), ("b:typecheck", "fail")])
    );
    // The failure is followed by the command that prints its log, and that command works; the
    // skipped target never ran, so it has none.
    let text = String::from_utf8_lossy(&out.stdout);
    let log = "  log: taskslash logs --last fixture/b:typecheck\n";
    assert!(
        text.contains(&format!("[fixture/b:typecheck]\n{log}")),
        "{text}"
    );
    assert!(
        text.ends_with("b:lint skipped - [fixture/b:lint]\n"),
        "{text}"
    );
    assert_eq!(text.matches("  log: ").count(), 1, "{text}");
    let logs = daemon
        .scratch
        .taskslash(&["logs", "--last", "fixture/b:typecheck"]);
    assert_eq!(logs.status.code(), Some(0), "{logs:?}");
    assert!(!logs.stdout.is_empty(), "{logs:?}");
}

/// moon 2.6.5 stops at its first failure, so on `:typecheck :test` it finishes only some targets:
/// each of those has the same result here. On `:test`, where nothing fails, the sets are equal.
#[test]
fn the_results_match_moon_run_on_a_fresh_copy() {
    let daemon = Scratch::new().daemon();
    let ours = daemon.scratch.taskslash(&["moon", ":typecheck", ":test"]);
    let ours = summary(&ours);
    let fresh = Scratch::new();
    let theirs = fresh
        .command(
            "node_modules/.bin/moon",
            &["run", "--concurrency", "3", ":typecheck", ":test"],
        )
        .output()
        .unwrap();
    assert_eq!(theirs.status.code(), Some(1), "{theirs:?}");
    let theirs_states = moon_states(&theirs, &fresh.workspace);
    assert_eq!(
        theirs_states.get("b:typecheck"),
        Some(&"fail"),
        "{theirs:?}"
    );
    for (target, state) in &theirs_states {
        assert_eq!(
            states(&ours).get(target.as_str()),
            Some(state),
            "{target}: {theirs:?}"
        );
    }

    let ours = daemon.scratch.taskslash(&["moon", ":test", "--force"]);
    assert_eq!(ours.status.code(), Some(0), "{ours:?}");
    let fresh = Scratch::new();
    let theirs = fresh
        .command(
            "node_modules/.bin/moon",
            &["run", "--concurrency", "3", ":test"],
        )
        .output()
        .unwrap();
    assert_eq!(theirs.status.code(), Some(0), "{theirs:?}");
    let ours = summary(&ours);
    let ours: BTreeMap<String, &str> = states(&ours)
        .into_iter()
        .map(|(t, s)| (t.to_owned(), s))
        .collect();
    assert_eq!(ours, moon_states(&theirs, &fresh.workspace), "{theirs:?}");
}

#[test]
fn a_cache_hit_is_recorded_as_cached_with_its_hash() {
    let daemon = Scratch::new().daemon();
    let first = daemon.scratch.taskslash(&["moon", "b:test"]);
    let second = daemon.scratch.taskslash(&["moon", "b:test"]);
    assert_eq!(
        summary(&first)["b:test"],
        ("pass".to_owned(), false),
        "{first:?}"
    );
    assert_eq!(
        summary(&second)["b:test"],
        ("pass".to_owned(), true),
        "{second:?}"
    );

    let out = daemon
        .scratch
        .taskslash(&["history", "fixture/b:test", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let history: Value = serde_json::from_slice(&out.stdout).unwrap();
    let runs = history["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(
        (runs[0]["cached"].as_bool(), runs[1]["cached"].as_bool()),
        (Some(true), Some(false))
    );
    let hash = runs[0]["moon_hash"].as_str().unwrap();
    assert_eq!(hash.len(), 64, "{hash}");
    assert_eq!(
        runs[1]["moon_hash"].as_str(),
        Some(hash),
        "the same inputs, the same hash"
    );
    assert_eq!(runs[0]["kind"], "test");
}

/// `taskslash moon b:test` through the filter `name` in `dir`, its output and its newest log.
fn filtered(scratch: &Scratch, name: &str, dir: &Path) -> (Output, Value, String) {
    let out = scratch
        .command(BIN, &["moon", "b:test"])
        .env("TASKSLASH_FILTER", name)
        .env("PATH", filter::path(dir))
        .env("FIXTURE_TOKEN", "b-test-out")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let history = scratch.taskslash(&["history", "fixture/b:test", "--json"]);
    let history: Value = serde_json::from_slice(&history.stdout).unwrap();
    let run = history["runs"][0].clone();
    let log = fs::read_to_string(run["log_path"].as_str().unwrap()).unwrap();
    (out, run, log)
}

#[test]
fn a_filter_that_drops_every_line_cannot_hide_a_cache_hit() {
    let daemon = Scratch::new().daemon();
    let scratch = &daemon.scratch;
    filter::script(&scratch.dir, "drop", "#!/bin/sh\nexec cat >/dev/null");
    let (_, first, _) = filtered(scratch, "drop", &scratch.dir);
    let (out, second, log) = filtered(scratch, "drop", &scratch.dir);
    assert_eq!(
        (first["cached"].as_bool(), second["cached"].as_bool()),
        (Some(false), Some(true))
    );
    // Only the summary is left.
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(shown.starts_with("\nb:test pass "), "{shown:?}");
    assert!(shown.ends_with(" cached [fixture/b:test]\n"), "{shown:?}");
    assert_eq!(log, "");
}

#[test]
fn the_redactor_keeps_a_secret_from_a_targets_log_and_the_caller() {
    let daemon = Scratch::new().daemon();
    let (out, _, log) = filtered(&daemon.scratch, "redact", filter::redactor());
    let seen = String::from_utf8_lossy(&out.stdout);
    for text in [&*seen, &log] {
        assert!(text.contains("[redacted]"), "{text}");
        assert!(!text.contains("b-test-out"), "{text}");
    }
}

#[test]
fn a_closed_stdout_after_the_filter_failed_does_not_stop_a_target() {
    let daemon = Scratch::new().daemon();
    let scratch = &daemon.scratch;
    filter::script(&scratch.dir, "early", "#!/bin/sh\nexit 0");
    let (reader, closed) = std::io::pipe().unwrap();
    drop(reader);
    // Its own exit code is 1: it cannot write the summary.
    scratch
        .command(BIN, &["moon", "b:big"])
        .env("TASKSLASH_FILTER", "early")
        .env("PATH", filter::path(&scratch.dir))
        .stdout(closed)
        .stderr(Stdio::null())
        .status()
        .unwrap();
    let history = scratch.taskslash(&["history", "fixture/b:big", "--json"]);
    let history: Value = serde_json::from_slice(&history.stdout).unwrap();
    assert_eq!(history["runs"][0]["exit_code"], 0, "{history}");
}

#[test]
fn ctrl_c_ends_a_hung_filter_with_its_client() {
    let daemon = Scratch::new().daemon();
    let scratch = &daemon.scratch;
    filter::script(&scratch.dir, "hangs", filter::HANGS);
    let mut client = scratch
        .command(BIN, &["moon", "b:hang"])
        .env("TASKSLASH_FILTER", "hangs")
        .env("PATH", filter::path(&scratch.dir))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let filters = filter::hanging(&scratch.dir);
    let group = libc::pid_t::try_from(client.id()).unwrap();
    // SAFETY: signals the group our own child leads; it is not reaped yet.
    assert_eq!(unsafe { libc::kill(-group, libc::SIGINT) }, 0);
    client.wait().unwrap();
    filter::assert_gone(filters, 5);
}

#[test]
fn outside_a_workspace_or_with_a_bad_target_is_a_usage_error() {
    let daemon = Scratch::new().daemon();
    let out = daemon.scratch.taskslash(&["moon", "a:nope"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("a:nope matches no task\n  tasks in a: gen, test, typecheck\n"),
        "{err}"
    );
    let out = daemon
        .scratch
        .command(BIN, &["moon", ":test"])
        .current_dir(&daemon.scratch.dir)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("no moon workspace"));
}

#[test]
fn each_targets_stdout_and_stderr_land_in_its_own_log() {
    let daemon = Scratch::new().daemon();
    let out = daemon.scratch.taskslash(&["moon", "b:test", "b:typecheck"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    // Passed through to the caller's matching streams.
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("b-test-out"),
        "{out:?}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("b-test-err"),
        "{out:?}"
    );
    let log = |target: &str| {
        let out = daemon
            .scratch
            .taskslash(&["history", &format!("fixture/{target}"), "--json"]);
        let history: Value = serde_json::from_slice(&out.stdout).unwrap();
        let path = history["runs"][0]["log_path"].as_str().unwrap().to_owned();
        assert!(
            Path::new(&path).starts_with(daemon.scratch.dir.join("logs")),
            "{path}"
        );
        (path.clone(), fs::read_to_string(&path).unwrap())
    };
    let (test_path, test_log) = log("b:test");
    let (typecheck_path, typecheck_log) = log("b:typecheck");
    assert_ne!(test_path, typecheck_path);
    assert!(test_log.contains("b-test-out"), "{test_log}");
    assert!(test_log.contains("b-test-err"), "{test_log}");
    assert!(!typecheck_log.contains("b-test"), "{typecheck_log}");
    assert!(typecheck_log.contains("b:typecheck"), "{typecheck_log}");
}

/// A bare package binary (`tsc`, `oxlint`) is a moon command that moon finds on the workspace's
/// `node_modules/.bin`, which `bun run` puts on `PATH` for the same command. The test's `PATH` has
/// no `node_modules/.bin` in it, so only `taskslash moon` putting the workspace's `.bin` in front
/// can find the binary: without that it fails with 127.
#[test]
fn a_bare_binary_in_the_workspaces_node_modules_bin_runs_without_a_path_prefix() {
    let daemon = Scratch::new().daemon();
    let bin = daemon.scratch.workspace.join("node_modules/.bin");
    let tool = bin.join("fixture-tool");
    fs::write(&tool, "#!/bin/sh\necho fixture-tool-ran\n").unwrap();
    fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::env::split_paths(&inherited).filter(|dir| !dir.ends_with("node_modules/.bin")),
    )
    .unwrap();
    let out = daemon
        .scratch
        .command(BIN, &["moon", "b:bare"])
        .env("PATH", &path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(states(&summary(&out))["b:bare"], "pass", "{out:?}");
}

/// A repository with `scripts/moon.ts` runs moon through it, as its own scripts do (it finds a
/// toolchain, sets what a task needs): `taskslash moon` asks it for the tasks and runs each target
/// through it. The wrapper here records its arguments and sets `FIXTURE_WRAPPED`, which `b:wrapped`
/// needs to pass; plain moon fails it.
#[test]
fn a_repos_moon_wrapper_runs_the_query_and_every_target() {
    let daemon = Scratch::new().daemon();
    let workspace = &daemon.scratch.workspace;
    let plain = daemon.scratch.taskslash(&["moon", "b:wrapped"]);
    assert_eq!(plain.status.code(), Some(1), "no wrapper yet: {plain:?}");

    fs::create_dir_all(workspace.join("scripts")).unwrap();
    fs::write(
        workspace.join("scripts/moon.ts"),
        r#"import { appendFileSync } from "node:fs";
import { join } from "node:path";
const root = join(import.meta.dir, "..");
const args = process.argv.slice(2);
appendFileSync(join(root, "wrapped.log"), args.join(" ") + "\n");
const moon = Bun.spawnSync([process.execPath, join(root, "node_modules/.bin/moon"), ...args], {
  env: { ...process.env, FIXTURE_WRAPPED: "yes" },
  stdio: ["inherit", "inherit", "inherit"],
});
process.exit(moon.exitCode ?? 1);
"#,
    )
    .unwrap();
    let out = daemon
        .scratch
        .taskslash(&["moon", "b:wrapped", "b:test", "--force"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        states(&summary(&out)),
        BTreeMap::from([("b:test", "pass"), ("b:wrapped", "pass")])
    );
    let log = fs::read_to_string(workspace.join("wrapped.log")).unwrap();
    let mut calls: Vec<&str> = log.lines().collect();
    calls.sort_unstable();
    assert_eq!(
        calls,
        [
            "query tasks",
            "run b:test --upstream none --force",
            "run b:wrapped --upstream none --force",
        ],
        "{log}"
    );
}

/// The processes (not zombies) but `except` whose working directory is `dir` or under it.
#[cfg(target_os = "linux")]
fn processes_in(dir: &Path, except: u32) -> Vec<String> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .parse::<u32>()
                .is_ok_and(|pid| pid != except)
        })
        .filter(|entry| {
            fs::read_link(entry.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(dir))
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect()
}

/// The processes (not zombies) but `except` whose working directory is `dir` or under it, as
/// `lsof` lists them. The kernel names the directory by its real path (`/private/var/...`).
#[cfg(target_os = "macos")]
fn processes_in(dir: &Path, except: u32) -> Vec<String> {
    let dir = dir.canonicalize().unwrap();
    // lsof exits 1 when some process could not be read, so its status says nothing here.
    let out = Command::new("lsof")
        .args(["-n", "-P", "-w", "-d", "cwd", "-F", "pn"])
        .output()
        .expect("lsof runs");
    let mut found = Vec::new();
    let mut pid = None;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse::<u32>().ok();
        } else if let (Some(path), Some(p)) = (line.strip_prefix('n'), pid)
            && p != except
            && Path::new(path).starts_with(&dir)
        {
            found.push(p.to_string());
        }
    }
    found
}

/// A `taskslash moon` killed after it forks moon and before it has told the daemon moon's pid (the
/// test hook holds it there for a second and says when it is): no moon and nothing it started is
/// left running, and the daemon frees the job. (The daemon runs in the workspace too.)
fn a_moon_whose_client_is_killed_leaves_nothing_running(launch: Option<&str>) {
    let daemon = Scratch::new().daemon_on(launch);
    let scratch = &daemon.scratch;
    let forked = scratch.dir.join("forked");
    let mut client = scratch
        .command(BIN, &["moon", "b:hang"])
        .env("TASKSLASH_TEST_ANNOUNCE_PAUSE", &forked)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let jobs = || {
        let out = scratch.taskslash(&["status", "--json"]);
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        let status: Value = serde_json::from_slice(&out.stdout).unwrap();
        status["jobs"].as_array().cloned().unwrap_or_default()
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !forked.exists() {
        assert!(Instant::now() < deadline, "b:hang's moon was never forked");
        thread::sleep(Duration::from_millis(5));
    }
    client.kill().unwrap();
    client.wait().unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let left = processes_in(&scratch.workspace, daemon.pid());
        if left.is_empty() && jobs().is_empty() {
            break;
        }
        if Instant::now() >= deadline {
            for pid in &left {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
            panic!("still running after its client was killed: {left:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_moon_whose_client_is_killed_leaves_nothing_running_on_the_machines_path() {
    a_moon_whose_client_is_killed_leaves_nothing_running(None);
}

#[test]
fn a_moon_whose_client_is_killed_leaves_nothing_running_on_the_plain_path() {
    a_moon_whose_client_is_killed_leaves_nothing_running(Some("plain"));
}
