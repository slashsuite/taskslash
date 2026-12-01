//! `taskslash-benchmark`, the `taskslash benchmark` command plugin: compares two commands, two
//! commits or a ToggleSlash flag's variations, each run measured by the daemon through
//! `$TASKSLASH_BIN run` and read back with `$TASKSLASH_BIN history --json`, counting only runs
//! taken while the machine was calm.

mod cli;
mod interrupt;
mod report;
mod run;
mod stats;
mod worktree;

use cli::{Call, Form};
use run::{Side, Stop, Taskslash};
use std::env;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;
use worktree::Worktrees;

fn main() -> ExitCode {
    let call = cli::parse();
    let Some(bin) = env::var_os("TASKSLASH_BIN") else {
        eprintln!(
            "taskslash benchmark: TASKSLASH_BIN is not set; this is a taskslash plugin, run it as `taskslash benchmark`"
        );
        return ExitCode::from(2);
    };
    interrupt::catch();
    let result = benchmark(&call, PathBuf::from(bin), &random_id());
    if let Some(signal) = interrupt::caught() {
        eprintln!("taskslash benchmark: interrupted");
        return ExitCode::from(u8::try_from(128 + signal).unwrap_or(1));
    }
    match result {
        Ok(code) => code,
        Err(stop) => {
            eprintln!("taskslash benchmark: {stop}");
            match stop {
                Stop::Interrupted(signal) => {
                    ExitCode::from(u8::try_from(128 + signal).unwrap_or(1))
                }
                Stop::Failed(_) => ExitCode::FAILURE,
            }
        }
    }
}

fn progress(line: &str) {
    eprintln!("taskslash benchmark: {line}");
}

/// Runs the benchmark `call` asks for; its worktrees, if any, are gone when it returns.
fn benchmark(call: &Call, bin: PathBuf, id: &str) -> Result<ExitCode, Stop> {
    let mut taskslash = Taskslash::new(bin);
    let key = |i: usize| format!("benchmark-{id}-{i}");
    // Held to the end of the benchmark; dropping it removes the worktrees.
    let mut _worktrees = None;
    let sides: Vec<Side> = match &call.form {
        Form::Commands(cmds) => ["A", "B"]
            .iter()
            .zip(cmds)
            .enumerate()
            .map(|(i, (label, cmd))| {
                progress(&format!("{label} is sh -c {cmd:?}"));
                Side {
                    label: (*label).to_owned(),
                    key: key(i),
                    argv: vec!["sh".to_owned(), "-c".to_owned(), cmd.clone()],
                    env: None,
                    cwd: None,
                }
            })
            .collect(),
        Form::Commits {
            revs,
            build,
            command,
        } => {
            let trees = Worktrees::add(revs, id).map_err(Stop::Failed)?;
            if let Some(signal) = interrupt::caught() {
                return Err(Stop::Interrupted(signal));
            }
            for (i, rev) in revs.iter().enumerate() {
                progress(&format!(
                    "{rev} is checked out at {}",
                    trees.path(i).display()
                ));
            }
            if let Some(build) = build {
                for (i, rev) in revs.iter().enumerate() {
                    progress(&format!("building {rev}"));
                    let argv = ["sh".to_owned(), "-c".to_owned(), build.clone()];
                    let code = taskslash.build(
                        &format!("benchmark-{id}-build-{i}"),
                        &argv,
                        trees.path(i),
                    )?;
                    if code != 0 {
                        return Err(Stop::Failed(format!(
                            "--build failed in {rev}: exit {code}"
                        )));
                    }
                }
            }
            let sides = revs
                .iter()
                .enumerate()
                .map(|(i, rev)| Side {
                    label: rev.clone(),
                    key: key(i),
                    argv: command.clone(),
                    env: None,
                    cwd: Some(trees.path(i).to_path_buf()),
                })
                .collect();
            _worktrees = Some(trees);
            sides
        }
        Form::Flag {
            var,
            variations,
            command,
        } => variations
            .iter()
            .enumerate()
            .map(|(i, value)| Side {
                label: value.clone(),
                key: key(i),
                argv: command.clone(),
                env: Some((var.clone(), value.clone())),
                cwd: None,
            })
            .collect(),
    };

    let rounds = run::rounds(
        &mut taskslash,
        &sides,
        call.runs,
        cli::MIN_RUNS,
        &mut progress,
    )?;
    let labels: Vec<String> = sides.iter().map(|s| s.label.clone()).collect();
    let reports: Vec<report::SideReport> = labels
        .iter()
        .zip(&rounds.tallies)
        .map(|(label, tally)| report::SideReport::new(label, tally))
        .collect();
    let comparisons = if rounds.enough {
        report::compare(&labels, &rounds.tallies)
    } else {
        Vec::new()
    };
    if call.json {
        print!("{}", report::json(&reports, &comparisons));
    } else {
        print!("{}", report::table(&reports, &comparisons));
    }
    if !rounds.enough {
        let dropped: usize = rounds.tallies.iter().map(|t| t.dropped).sum();
        let all: usize = rounds
            .tallies
            .iter()
            .map(|t| t.dropped + t.calm.len())
            .sum();
        return Err(Stop::Failed(format!(
            "machine never calm: {dropped} of {all} runs dropped"
        )));
    }
    for report in &reports {
        if report.runs < call.runs {
            progress(&format!(
                "{} has {} calm runs of the {} asked for: the machine was busy",
                report.label, report.runs, call.runs
            ));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// 8 hex digits from the kernel's random source, so two benchmarks never share a key.
fn random_id() -> String {
    let mut bytes = [0u8; 4];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if read.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        bytes = (nanos ^ std::process::id().rotate_left(16)).to_le_bytes();
    }
    format!("{:08x}", u32::from_be_bytes(bytes))
}
