//! The command line: which of the three forms a call is, and its settings.

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};

const ABOUT: &str =
    "Compare two commands, two commits or a flag's variations, timed on a calm machine.";

const LONG_ABOUT: &str = "Compare two commands, two commits or a flag's variations, timed on a calm machine.

Every run goes through `taskslash run`, so the daemon measures it in its own cgroup and records the
machine's CPU pressure while it ran. Each side gets one warm-up run (discarded), then the sides run in
turn (A B A B) until each has --runs calm runs. A run is calm when it was measured and the machine's
CPU `some avg10` during it is at most 40 (on macOS a stand-in from load over capacity); a run that is not calm is dropped and run again. After
4 * --runs rounds it stops: a side with fewer than 5 calm runs then fails with `machine never calm`.

It prints, per side, the median and quartiles of wall time, CPU seconds and peak memory over its calm
runs, then a verdict on wall time: a two-sided Mann-Whitney U test of each side against the first,
real when p < 0.05.

Exactly one form per call:

  taskslash benchmark --cmd 'sleep 0.2' --cmd 'sleep 0.3'
      two commands, each run through `sh -c`

  taskslash benchmark --commits main my-branch --build 'cargo build --release' -- ./target/release/app
      two detached git worktrees under $TMPDIR, built once each (not measured), then the command
      measured in each; the worktrees are removed at the end, also on failure and Ctrl-C

  taskslash benchmark --flag checkout-v2 --variations 'true,false' -- bun run bench
      one side per variation, each run with only TGL_FLAG_<KEY>=<json> added to its environment
      (ToggleSlash's override: the key uppercased, every character outside A to Z and 0 to 9 as _)

Exits 0 when it finished (no real difference included), 1 when a run failed, a run was not measured
(no systemd user session), the machine was never calm or git failed, and 2 on a usage error.";

#[derive(Debug, Parser)]
#[command(
    name = "taskslash benchmark",
    bin_name = "taskslash benchmark",
    about = ABOUT,
    long_about = LONG_ABOUT,
)]
struct Args {
    /// A command to compare, run through `sh -c`; give exactly two
    #[arg(long = "cmd", value_name = "COMMAND")]
    cmds: Vec<String>,

    /// Two git revisions to compare, each checked out in a worktree of its own
    #[arg(long, num_args = 2, value_names = ["REV_A", "REV_B"])]
    commits: Option<Vec<String>>,

    /// With --commits: a command run once in each worktree before any measured run
    #[arg(long, value_name = "COMMAND", requires = "commits")]
    build: Option<String>,

    /// A ToggleSlash flag key whose variations to compare
    #[arg(long, value_name = "KEY")]
    flag: Option<String>,

    /// With --flag: the variations, as JSON values separated by commas
    #[arg(
        long,
        value_name = "JSON,JSON,...",
        requires = "flag",
        default_value = "true,false"
    )]
    variations: String,

    /// How many calm runs each side needs (at least 5)
    #[arg(long, value_name = "N", default_value_t = 10)]
    runs: usize,

    /// Print the result as one JSON object
    #[arg(long)]
    json: bool,

    /// With --commits or --flag: the command to measure
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// What a call compares.
#[derive(Debug, Clone, PartialEq)]
pub enum Form {
    /// Two shell commands.
    Commands([String; 2]),
    /// One command in two revisions, each built first when `build` is given.
    Commits {
        revs: [String; 2],
        build: Option<String>,
        command: Vec<String>,
    },
    /// One command under each variation of a flag: `var` is the environment variable, each
    /// variation a compact JSON value.
    Flag {
        var: String,
        variations: Vec<String>,
        command: Vec<String>,
    },
}

/// A parsed call.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub form: Form,
    pub runs: usize,
    pub json: bool,
}

/// The fewest calm runs a side may end with, and the smallest --runs.
pub const MIN_RUNS: usize = 5;

/// Parses the arguments, or exits 2 with a usage error (0 for --help).
pub fn parse() -> Call {
    let args = Args::parse();
    match call(args) {
        Ok(call) => call,
        Err(message) => Args::command()
            .error(ErrorKind::ArgumentConflict, message)
            .exit(),
    }
}

fn call(args: Args) -> Result<Call, String> {
    let forms = usize::from(!args.cmds.is_empty())
        + usize::from(args.commits.is_some())
        + usize::from(args.flag.is_some());
    if forms != 1 {
        return Err("give exactly one of --cmd (twice), --commits or --flag".to_owned());
    }
    if args.runs < MIN_RUNS {
        return Err(format!(
            "--runs must be at least {MIN_RUNS}, not {}",
            args.runs
        ));
    }
    let form = if !args.cmds.is_empty() {
        if !args.command.is_empty() {
            return Err("--cmd takes no command after --: give both commands as --cmd".to_owned());
        }
        match <[String; 2]>::try_from(args.cmds) {
            Ok(cmds) => Form::Commands(cmds),
            Err(cmds) => {
                return Err(format!(
                    "give --cmd exactly twice, not {} times",
                    cmds.len()
                ));
            }
        }
    } else if let Some(revs) = args.commits {
        let revs = <[String; 2]>::try_from(revs)
            .map_err(|_| "--commits takes two revisions".to_owned())?;
        Form::Commits {
            revs,
            build: args.build,
            command: needs_command(args.command, "--commits")?,
        }
    } else {
        let key = args.flag.unwrap_or_default();
        if key.is_empty() {
            return Err("--flag needs a key".to_owned());
        }
        Form::Flag {
            var: flag_var(&key),
            variations: variations(&args.variations)?,
            command: needs_command(args.command, "--flag")?,
        }
    };
    Ok(Call {
        form,
        runs: args.runs,
        json: args.json,
    })
}

fn needs_command(command: Vec<String>, form: &str) -> Result<Vec<String>, String> {
    if command.is_empty() {
        Err(format!("{form} needs the command to measure after --"))
    } else {
        Ok(command)
    }
}

/// ToggleSlash's override variable for flag `key`: `TGL_FLAG_` and the key uppercased, every
/// character outside A to Z and 0 to 9 becoming `_` (`new-checkout.v2` is
/// `TGL_FLAG_NEW_CHECKOUT_V2`).
pub fn flag_var(key: &str) -> String {
    let name: String = key
        .chars()
        .map(|c| {
            let c = c.to_ascii_uppercase();
            if c.is_ascii_uppercase() || c.is_ascii_digit() {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("TGL_FLAG_{name}")
}

/// The variations in `list`, JSON values separated by commas, each written back compact. A comma
/// inside a string, an array or an object belongs to that value.
fn variations(list: &str) -> Result<Vec<String>, String> {
    let values: Vec<serde_json::Value> =
        serde_json::from_str(&format!("[{list}]")).map_err(|e| {
            format!("--variations is not JSON values separated by commas ({e}): {list}")
        })?;
    let values: Vec<String> = values.iter().map(serde_json::Value::to_string).collect();
    if values.len() < 2 {
        return Err("--variations needs at least two values".to_owned());
    }
    for (i, value) in values.iter().enumerate() {
        if values[..i].contains(value) {
            return Err(format!("--variations gives {value} twice"));
        }
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_from(args: &[&str]) -> Result<Call, String> {
        let args = Args::try_parse_from(
            std::iter::once("taskslash-benchmark").chain(args.iter().copied()),
        )
        .map_err(|e| e.to_string())?;
        call(args)
    }

    #[test]
    fn the_flag_variable_follows_toggleslash_naming() {
        assert_eq!(flag_var("new-checkout.v2"), "TGL_FLAG_NEW_CHECKOUT_V2");
        assert_eq!(flag_var("checkout_v2"), "TGL_FLAG_CHECKOUT_V2");
        assert_eq!(flag_var("Bench Demo"), "TGL_FLAG_BENCH_DEMO");
        // One _ per character, never per byte.
        assert_eq!(flag_var("caf\u{e9}"), "TGL_FLAG_CAF_");
    }

    #[test]
    fn variations_are_json_values_with_their_own_commas() {
        assert_eq!(variations("true,false").unwrap(), ["true", "false"]);
        assert_eq!(
            variations(r#""a,b", {"x": 1, "y": [2, 3]}, 4"#).unwrap(),
            [r#""a,b""#, r#"{"x":1,"y":[2,3]}"#, "4"]
        );
        assert!(variations("on,off").is_err(), "bare words are not JSON");
        assert!(
            variations("true").is_err(),
            "one variation compares nothing"
        );
        assert!(variations("1, 1").is_err(), "a repeated variation");
    }

    #[test]
    fn each_form_parses() {
        let call = parse_from(&[
            "--cmd",
            "sleep 0.2",
            "--cmd",
            "sleep 0.3",
            "--runs",
            "5",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            call.form,
            Form::Commands(["sleep 0.2".to_owned(), "sleep 0.3".to_owned()])
        );
        assert_eq!((call.runs, call.json), (5, true));

        let call = parse_from(&[
            "--commits",
            "main",
            "HEAD",
            "--build",
            "make",
            "--",
            "./app",
            "-q",
        ])
        .unwrap();
        assert_eq!(
            call.form,
            Form::Commits {
                revs: ["main".to_owned(), "HEAD".to_owned()],
                build: Some("make".to_owned()),
                command: vec!["./app".to_owned(), "-q".to_owned()],
            }
        );
        assert_eq!(call.runs, 10);

        let call = parse_from(&["--flag", "bench-demo", "--", "true"]).unwrap();
        assert_eq!(
            call.form,
            Form::Flag {
                var: "TGL_FLAG_BENCH_DEMO".to_owned(),
                variations: vec!["true".to_owned(), "false".to_owned()],
                command: vec!["true".to_owned()],
            }
        );
    }

    #[test]
    fn anything_but_one_whole_form_is_a_usage_error() {
        for args in [
            &[][..],
            &["--cmd", "a"],
            &["--cmd", "a", "--cmd", "b", "--cmd", "c"],
            &["--cmd", "a", "--cmd", "b", "--", "c"],
            &["--cmd", "a", "--cmd", "b", "--flag", "x", "--", "c"],
            &["--commits", "a", "b"],
            &["--commits", "a", "--", "c"],
            &["--flag", "x"],
            &["--flag", "", "--", "c"],
            &["--build", "make", "--cmd", "a", "--cmd", "b"],
            &["--variations", "1,2", "--cmd", "a", "--cmd", "b"],
            &["--cmd", "a", "--cmd", "b", "--runs", "4"],
        ] {
            assert!(parse_from(args).is_err(), "{args:?} parsed");
        }
    }
}
