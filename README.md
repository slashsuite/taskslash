# TaskSlash

TaskSlash is admission control for builds and tests on one machine. Several gates and browser runs
started at once (by you, or by coding agents in several worktrees) overload a desktop until tests
time out for reasons that have nothing to do with the code. TaskSlash puts a small daemon in front of
them: each command asks it for a slot, and it keeps the queue and the record of what ran.

Every feature, with where it lives in the source: [FEATURES.md](FEATURES.md). The words it uses: [GLOSSARY.md](GLOSSARY.md).

On Linux this version runs each job in its own systemd scope, measures it, and records what it cost, and the
daemon samples the whole machine once a second. From those records it estimates what each key will
cost, and a job starts only when its estimate fits in the room the machine has left. A job that
waits says what it waits for.

**On macOS** (Apple silicon) the daemon samples the machine through `sysctl` and the Mach host
calls, and runs every job as a plain child. A `taskslash run` job is measured by its process group
(`proc_pid_rusage` every 250 ms) and a moon target by its process tree, so their estimates learn. A
`taskslash run` job's CPU is the larger of the sampled sum and the leader's rusage at exit, its
reaped descendants included, so a process the leader never reaps (a double fork, a background job
left running) may be missed. It gates on the CPU budget and on memory (the memory budget, the kernel's memory pressure
level, which counts as `some avg10` 0, 10 or 50, and free memory) and on CPU pressure, a stand-in
from load (see `*.pressure` below); it has no I/O pressure gate, but the disk-write budget counts the disks' writes from IOKit. An efficiency core counts for its measured weight (see
[The efficiency core weight](#the-efficiency-core-weight)), 0.5 by default, so the CPU budget is
85% of the performance cores plus that weight times the efficiency cores. A filter can outlive a client
that was killed with SIGKILL. With no `XDG_RUNTIME_DIR`, the socket is
`<user temp dir>/taskslash/daemon.sock` (the dir `getconf DARWIN_USER_TEMP_DIR` prints) and the
database is `~/.local/state/taskslash/taskslash.db`.

The proof that it works on a real desktop under load: [`docs/proof/phase-1.md`](docs/proof/phase-1.md).

## Use

```bash
taskslash daemon                          # run the daemon (normally under systemd or launchd, below)
taskslash run -- bun run test             # run a command as a job
taskslash run --name gate -- sh -c 'exit 3'; echo $?   # 3
taskslash run --kind browser --name visual -- bun run visual   # a cost class for its defaults
taskslash run --cpu 4 --mem 3000 -- bun run visual             # say what it costs (threads, MiB)
taskslash run --class urgent -- bun run test                     # first in line (default: normal)
taskslash moon :typecheck :test          # moon targets, one job per target
taskslash why                             # why each waiting job waits, one line each
taskslash why 7                           # why job 7 waits ("running", or what became of it)
taskslash why 7 --json                    # the reason as an object
taskslash cancel 7                        # take job 7 off the queue, or stop it (SIGTERM, SIGKILL 10s on)
taskslash cancel 7 --grace 0              # stop it with SIGKILL straight away
taskslash history                         # every key with runs, the most recently run first
taskslash history gate                    # the estimate of "gate", then what its last 20 runs cost
taskslash history "bun test"              # a run with no --name is keyed by its first two words
taskslash history shop/web:test           # a taskslash moon target: <repo>/<project>:<task>
taskslash history web:test                # the same, typed inside the shop workspace
taskslash history gate --limit 5 --where shop   # its last 5 runs submitted from the worktree "shop"
taskslash history gate --json             # the same, as {"estimate": ..., "runs": [...]}
taskslash status                          # is this machine busy, and with what
taskslash status --json                   # the same, as one line of JSON
taskslash top                             # the machine, the jobs and their output, live
taskslash web --listen 192.168.0.10:8420  # the same, read-only, in a browser on the LAN
taskslash logs 7                          # what job 7 has printed so far, running or ended
taskslash logs 7 -f                       # the same, followed until it ends
taskslash logs --last gate                # the newest run of "gate", running or not
taskslash logs --failed                   # the newest run that failed in this worktree
taskslash logs --failed --all             # the newest run that failed on the whole machine
taskslash events                          # one JSON line per job queued, started, finished
taskslash plugins                         # the plugins on PATH (below)
```

`taskslash run` runs the command itself, in your directory, with your environment and terminal, and
exits with its exit code (128+N when signal N killed it, 127 when it cannot be started). With no
daemon running it does not run the command and exits 1; so do `taskslash status`, `taskslash why`,
`taskslash cancel`, `taskslash logs <job>`, `taskslash events` and `taskslash top`. With no daemon,
`taskslash history` and `taskslash logs --run`, `--last` or `--failed` read the database
read-only, after one line on stderr saying so, and exit 1 only when there is no database.

`taskslash` with no command prints the help and exits 0; `taskslash --version` prints the version
and the commit it was built from, `taskslash 0.1.0 (b82b25e)`.

### Every job's output is kept

`taskslash run` copies everything the command writes into a log of the job's own, and still writes
it to you exactly as before. So `taskslash run -- bun run test | tail -20` shows you 20 lines, and
the whole output is still there afterwards: `taskslash logs --last 'bun run'`.

- **On a terminal** (your stdout is one), the command runs on a pseudo-terminal of its own, so it
  sees a terminal and keeps its colours and progress bars. Its window size follows yours, and what
  you type reaches it. Your terminal is put back as it was when the command ends.
- **Otherwise** (a pipe, a file, a background run), stdout and stderr stay separate: each goes to
  your matching stream and into the log, so `> out 2> err` still splits them. Your terminal stays
  with your side of the pipe, so `taskslash run -- git log | less` pages. With your terminal on
  stdin, a command that reads the keyboard or asks for a password gets the terminal when it asks,
  and a pager in the same pipeline then waits until the command ends. Run under `timeout`, which
  hides the asking, a command does not get the keyboard. A run in the background never takes the
  terminal: a command in one that asks for it stops until you `fg` the run. When no shell is left to
  do that (the run's parent has exited, as after `(taskslash run -- <command> </dev/tty >out &)`), the
  run hangs the command up (SIGHUP, exit code 129) and says so on stderr, and kills it (SIGKILL,
  137) if it asks again. If another run from the same script has the terminal, it waits for that one
  instead.
- **Requesting the terminal on macOS.** A background terminal call can fail with `EINTR`
  before TaskSlash can give the command the terminal. Unmodified commands can still see that
  error. With terminal stdin and non-terminal stdout, TaskSlash sets
  `TASKSLASH_TTY_REQUEST=SIGTTOU`. Only the process group leader launched directly by
  `taskslash run` should use this hint. Descendants can inherit it, so never rely on it
  outside that context or send the signal from a subshell or child.
  With SIGTTOU unblocked and its default action intact, stop yourself once after ordinary
  output, immediately before the first terminal operation. For example, in the direct
  noninteractive `sh` script, use the shell builtin:

  ```sh
  if [ "$TASKSLASH_TTY_REQUEST" = SIGTTOU ]; then
      kill -s TTOU "$$" || exit 1
  fi
  stty -a
  ```

  TaskSlash gives the command group the terminal and continues it. The same background
  rules above apply, including waiting for `fg` or hanging up. Handle terminal errors
  as usual. TaskSlash never retries the call.

  When TaskSlash resumes a stopped pager in the same pipeline on macOS, it also wakes
  the parent shell if it shares the session but has a separate process group. This lets it see
  that the pager resumed before reporting the pipeline stopped. A shell trap for
  `SIGWINCH` can run even if the window size has not changed.
- **Signals.** The command runs in a process group of its own. SIGINT, SIGTERM and SIGHUP sent to
  `taskslash run` (Ctrl-C included) are passed on to that group, so the command ends the way it
  would have without TaskSlash, and the exit code is still its own. With stdout piped, Ctrl-Z and
  Ctrl-\ are passed on too. If your terminal closes and no SIGHUP comes, a running command goes on,
  and the run ends when it does.

`taskslash moon` does the same for each target: its stdout and stderr go to you and into that
target's own log.

To keep secrets out of the log and the terminal, run jobs through a [filter](#filter-plugins).

A log holds stdout and stderr together, in the order the client read them, with nothing added. It
is a file per job in `logs` beside the database (`~/.local/state/taskslash/logs/` by default, so
`TASKSLASH_DB` moves it too), or in `$TASKSLASH_LOGS`. The daemon creates the directory with mode 0700 when it is missing (one that is already there keeps its mode), and each log is 0600.
A log is named `taskslash-<daemon pid>-<job>.log` (on Linux, the name of the job's systemd unit): job numbers start
again at 1 when the daemon restarts, and the pid keeps the names apart. `taskslash status --json`
shows each running job's `log_path`, and `taskslash history --json` each run's (null for a run
recorded before logs were kept).

**Retention.** At startup and once an hour, the daemon deletes the logs (`taskslash-*.log`, nothing
else in the directory) of jobs that ended over 7 days ago, then the oldest ended ones until the directory is under 1 GiB. A running job's log is never
deleted. `TASKSLASH_LOG_DAYS` (days, fractions allowed) and `TASKSLASH_LOG_MIB` change the limits.
The run's row keeps the path of a deleted log.

**Possibly stuck.** A measured job whose log has not grown and that has used under 0.02 CPU threads
for 10 minutes is marked `possibly stuck, quiet 12m00s` in `taskslash status`, `taskslash why <job>`
and `taskslash top`, and `--json` carries `quiet_s` and `possibly_stuck`. The mark only reports:
nothing kills, signals or deprioritises the job. `TASKSLASH_STUCK_MIN` (minutes, fractions allowed)
changes the threshold for every kind, and `TASKSLASH_STUCK_MIN_TEST`, `_TYPECHECK`, `_BUILD`,
`_BROWSER` and `_COMMAND` override it for one kind; the daemon reads them at start. An unmeasured
job (the plain launch path) or one whose log is missing is never marked.

**Reading a log.** `taskslash logs` prints one log to stdout, unchanged, after one line on stderr
that says whose it is, so the log itself stays pipeable:

```
run 3140 taskslash/test in taskslash-wt, exit 2, 2026-11-17 20:22
job 12 taskslash/test in taskslash-wt, running since 20:22
```

The worktree is the last part of the submitter's path, as `top` and `history` show it, and the time
is local.

| Command | Picks |
| --- | --- |
| `taskslash logs <job>` | the job with that number, as `taskslash status` shows it: running, or ended since the daemon started (it remembers the newest 1000; a restart forgets them) |
| `taskslash logs --run <id>` | the recorded run with that id, as `taskslash history` shows it |
| `taskslash logs --last <key>` | the newest run of the key, running or not |
| `taskslash logs --failed [<key>]` | the newest run (of the key) submitted from this worktree with an exit code that is not 0; a signal's 128+N counts, a run with no exit code (its client went away) does not |
| `taskslash logs --failed [<key>] --all` | the same, from every worktree on the machine |

This worktree is the one `taskslash run` reports from here: the nearest directory above the current
one with a `.git`. On a shared machine the newest failure is usually someone else's, so `--failed`
looks only at yours until `--all` widens it.

`-f` follows a running job's log until the job ends, then exits. It exits 0 when it printed the log,
and 1 with one line on stderr when there is nothing to print:

| Case | Message |
| --- | --- |
| a job number the daemon does not know | `taskslash: no job 7 (the daemon restarted or forgot it); find the run with taskslash history <key>, then taskslash logs --run <id>` |
| a job that ended before it started | `taskslash: job 7 never ran (it ended before it started), so it has no log` |
| no failed run in this worktree | `taskslash: no failed run in shop; taskslash logs --failed --all searches the whole machine` |
| no run of the key | `taskslash: no run of gate` |
| a run recorded before logs were kept | `taskslash: run 12 has no log` |
| a log retention deleted | `taskslash: the log of run 12 has expired` |

It exits 2 on a usage error (`--all` without `--failed` is one). A daemon older than this client
answers with less: the header names only the run or job, and `--failed` searches the whole machine
and says so on stderr (`(this daemon is older: searched the whole machine; reinstall it)`).

### moon targets

```bash
taskslash moon :typecheck :test           # every project's typecheck and test
taskslash moon cli:test --force           # one target, with moon's cache bypassed
taskslash moon :test --class urgent       # the jobs' class (default: TASKSLASH_CLASS, else normal)
```

`taskslash moon` replaces `moon run --concurrency 3 :typecheck :test`. A fixed `--concurrency`
is blind to the other gates on the machine: three gates at once are nine heavy tasks. Here each
target is its own job, so the daemon's budget decides how many run at once, across every worktree.

It finds the workspace (the first directory from here up with `.moon/workspace.yml`) and its moon
(`node_modules/.bin/moon` there, else `moon` on `PATH`), and reads `moon query tasks`. A workspace
whose root has `scripts/moon.ts` runs moon through that wrapper instead: every moon command below
(the query and each target's `moon run`) runs as `bun scripts/moon.ts <the same arguments>`, the way
the repository's own scripts call it, so whatever the wrapper sets up (a toolchain found and put
first on `PATH`, a variable a task hashes) holds under TaskSlash too. A target is
`:<task>` (that task in every project that has it) or `<project>:<task>`; anything else, or one that
matches nothing, is a usage error (exit 2). One that matches nothing is followed by what exists: the
projects that have that task (`projects with test: cli, web`, at most 12), or, when only the task is
wrong, the project's tasks (`tasks in cli: lint, test`). With no moon found, it says to run your
package manager's install first (exit 1). The requested targets and every target they depend on,
requested or not, each run **exactly once**, after all their dependencies passed, as
`moon run <target> --upstream none` (plus `--force` when given), so moon never re-runs a dependency
TaskSlash already ran. That holds for a task with its cache off too: it runs once, before what needs
it. A target whose dependency failed, directly or not, is skipped; the others keep running. Each
job's output is passed through as moon prints it.

Each job is named `<repo>/<target>`, where `<repo>` is the repository's name, the same for every
worktree and clone of it, so they share one history: the last part of the `origin` remote's URL,
less `.git` (`shop` for `git@github.com:me/shop.git`, whatever folder it is cloned into). With no
`origin`, it is the folder name of the main checkout (`shop` for both `shop` and its worktree
`shop.feature-x`). Its kind is the task's name when that is `test`, `typecheck` or `build`, else `command`.
It ends with one line per target, in dependency order, each ending with the key its run is
recorded under, and a failed target followed by the command that prints its log:

```
a:gen pass 0.1s [shop/a:gen]
b:test pass 0.1s cached [shop/b:test]
b:typecheck fail 0.1s [shop/b:typecheck]
  log: taskslash logs --last shop/b:typecheck
b:lint skipped - [shop/b:lint]
```

`cached` marks a target moon replayed from its cache. That run is recorded with `cached` set and its
moon hash, and is left out of the estimate: replaying a cache costs nothing like the task. Exits 0
when every target passed, else 1.

A `moon run` typed by hand still works as it always did. The daemon does not see it as a job; it
is counted as unmanaged load, like anything else on the machine.

### What a run records

When `taskslash run` ends, the daemon writes a row: the key, the kind, the class, the command, its
directory, its submitter (below), the start time, wall time, CPU seconds, the peak CPU over any 5 seconds (in threads), peak memory,
MiB written, the exit code, and the machine's pressure while it ran (`machine_cpu_some`,
`machine_mem_some`, `machine_io_some`: the mean of the `some avg10` readings taken during the run,
null when none was). A `taskslash moon` job also records `cached` (moon replayed it from cache) and
`moon_hash`; both are null for any other run. The key is `--name` when given, else the first two words of the command
(`bunx moon`), or of the script of `sh -c '<script>'` (also `bash`, `dash`, `zsh`, `ksh`, and
flags such as `-lc`): `sh -c 'cargo test --locked'` is `cargo test`. A leading `cd <dir> &&` is
skipped and `env`, `nice` and `timeout` are unwrapped, so `sh -c 'cd /repo && nice cargo test'` is
`cargo test` and `env A=1 timeout 60 bun test` is `bun test`. In both, a word that is a
path (starting with `/`, `./`, `../` or `~/`) is cut to its last part (`/usr/bin/cargo test` is
`cargo test`), and a key over 60 characters keeps its first and last 24 or so around five hex digits of a hash of
the whole key (`...53a45...`), so two long names that differ only in the middle stay apart. Give a
`--name` to anything you run more than once, so its runs share a key you can type. A key typed to
`history` or `logs` is shaped the same way, so the whole long name still finds its runs (a key
recorded before keys were shaped is still found as it was typed). `taskslash history <key>` prints the newest 20 runs of a key (`--limit` for another
number, `--where <dir>` for only those submitted from a worktree, by its directory name or full
path), `-` for a value that was not measured, and the worktree each ran in; a run whose
`taskslash run` went away before the command ended has no exit code (the daemon stops what is left
of its command, SIGTERM then SIGKILL 10 seconds on, before it counts the job as ended). With no key it lists every key
that has runs, the most recently run first, with its run count, last run, last exit code and the
worktree it last ran in (`--json`: an array). A key with no runs exits 1 and names up to five known
keys like it on stderr. Inside a moon workspace, a key that has no runs and looks like a moon target
(`<project>:<task>`, no `/`) is tried as `<repo>/<project>:<task>`, the key `taskslash moon` records
it under; when that has runs they are shown, and `key: <repo>/<project>:<task>` goes first on stderr. A client newer than the daemon it talks to says so and asks you to reinstall
the daemon.

**On Linux, measurement needs a systemd user session.** The daemon checks once at startup whether
`systemd-run --user --scope` works. When it does, every job runs in a transient scope under
`taskslash.slice` (on systemd 254 and newer with `--expand-environment=no`, so `$` in your command
is left alone), and the daemon reads the scope's cgroup every 250 ms while it runs. When it does
not (CI, a container), the daemon logs `taskslash: no systemd user session, jobs run
unmeasured`, runs jobs as plain children, and records wall time and exit code only. Jobs are
measured, never capped. `TASKSLASH_LAUNCH=plain` makes the daemon use plain children even where a
user session exists (the tests use it to run both paths on one machine).

**On macOS** the daemon logs `macOS: jobs are measured by process group, moon targets by process
tree`. A process that double-forks out of a moon target's tree, or lives under 250 ms, is not
counted. FEATURES.md (`measured-runs`) says how and what a sample misses.

The database is SQLite, at `$TASKSLASH_DB`, else `$XDG_STATE_HOME/taskslash/taskslash.db`, else
`~/.local/state/taskslash/taskslash.db`. Only the daemon writes it. It is in WAL mode, so
recent rows can sit in `taskslash.db-wal` beside it: back it up with
`sqlite3 taskslash.db ".backup copy.db"`, not by copying the file.

The daemon listens on `$TASKSLASH_SOCKET`, or `$XDG_RUNTIME_DIR/taskslash/daemon.sock` when that is
unset. The socket's directory is created with mode 0700: only you can submit jobs.

With `TASKSLASH_PHASES=1`, `taskslash run` writes one more line on stderr when the job ends, how
many milliseconds each phase of the start took:
`taskslash: phases connect=0.014 admit=0.234 launch=1.856 command=12.059 drain=0.016 report=8.578 ms`.
The start benchmark (`crates/taskslash-floor`) reads it.

### Kinds and estimates

`--kind` is a job's cost class: `test`, `typecheck`, `build`, `browser` or `command` (the default).
It only matters until the key has history. `taskslash history <key>` prints the key's estimate above
its runs, each figure marked `history` or `default` (or `given` in `status`, for a run's `--cpu`
or `--mem`):

| Figure | From the key's runs | Default |
| --- | --- | --- |
| `mem_mib` | the largest peak memory of the newest 5 measured runs, plus 20% | `typecheck` 3 GiB, `build` and `browser` 4 GiB, else 2 GiB |
| `cpu_threads` | the 75th percentile (nearest rank) of mean threads, CPU seconds over wall time, over the newest 10 calm runs; `cpu_peak_5s` is the largest 5 second peak of the same runs | `build` and `browser` 4, else 2 |
| `write_mib_s` | the mean of MiB written per second over the newest 10 measured runs | 0 |
| `duration_s` | the median wall time of the newest 10 calm runs | none |

A run is **measured** when it has CPU seconds, peak memory and an exit code (the scope path, or a `taskslash run` job on macOS) and is
not a moon cache hit, and
**calm** when it is measured and the machine's CPU `some avg10` during it is known and at most 40.
A run on a starved machine still tells the truth about its memory and bytes written, but not about
its CPU share or how long it takes, so those two use calm runs only. The kind for the defaults is
the newest run's.

### Admission

The daemon decides, for each waiting job in the queue's order (below), whether it starts now.
Three resources count: CPU (threads), memory (MiB) and disk writes (MiB/s).

- **Budget:** CPU is 85% of `cpu.capacity`, memory 80% of
  `memory.total_mib`, disk writes 150 MiB/s. Override them in the daemon's environment with
  `TASKSLASH_CPU_SHARE`, `TASKSLASH_MEM_SHARE` and `TASKSLASH_WRITE_MIB_S`.
- **Committed:** each running job counts at the larger of its estimate and what it uses now (CPU
  and writes over the last 5 seconds, memory at its peak so far; an unmeasured job counts at its
  estimate), plus **unmanaged** use: what the machine shows minus what the jobs use now (an
  unmeasured job at its estimate, so it is not counted twice), floored at 0, the mean of the last
  30 one second samples. Machine CPU is `cpu.busy` times `cpu.capacity`; on a machine with both
  core kinds it counts each kind at its own busy share, `performance_busy` times the performance
  cores plus the efficiency weight times `efficiency_busy` times the efficiency cores, so work on the efficiency
  cores alone counts at their weight. Memory is `total_mib - available_mib`, writes the
  sum over the disks.
- **Capacity:** `cpu.capacity` is `cpu.threads` (the CPUs the daemon may use). Where the machine
  has performance and efficiency cores (Apple silicon, or an Intel hybrid CPU on Linux, whose
  `/sys/devices/cpu_core/cpus` and `/sys/devices/cpu_atom/cpus` list each kind), it is the
  performance cores plus the efficiency weight times the efficiency cores, counted in logical CPUs. The weight is the one `taskslash cores --measure` stored for this machine, else 0.5 (`DEFAULT_EFFICIENCY_WEIGHT`); see [The efficiency core weight](#the-efficiency-core-weight).
- **A job fits** when, for every resource, committed plus its estimate is within the budget.
- **Pressure gates:** while any holds nothing starts (but see the wait cap below): CPU `some avg10` over 40, memory `some avg10` over 5,
  I/O `full avg10` over 5 or `some avg10` over 25, `available_mib` under 10% of `total_mib`, a
  watched mount over 90% used.
- **Never seen:** a key is seen once one of its runs has finished. At most one job whose key was
  never seen runs at a time, unless the caller gave both `--cpu` and `--mem`.
- **Too big to ever fit:** a job whose estimate alone is over a budget starts when no other job is
  running and no pressure gate holds.
- **Wait cap:** when no managed job is running, a job that has waited 3 minutes on load TaskSlash
  does not manage starts anyway: on the CPU pressure gate, either I/O pressure gate, or a budget
  that unmanaged use fills. Under a pressure gate only the job first in line is looked at, so the cap starts
  nothing until that job has waited 3 minutes. Only one starts this way at a time, since once it
  runs a managed job does. The memory pressure, memory available and mount gates are never capped
  (running out of memory or disk does harm a wait avoids), so the cap applies only when none of
  them holds. The daemon's start line says so, e.g. `job 12 started (normal) past its 3 min wait
  cap: cpu pressure 52% over the 40% gate: <command>`.

`--cpu <threads>` and `--mem <MiB>` on `run` replace the learned estimate for that run.

### The efficiency core weight

On a machine with performance and efficiency cores, the CPU budget counts an efficiency core at a
weight: how much work it does next to a performance core. `taskslash cores` shows the core counts
and the weight the daemon would use, with where it came from; `--json` prints the same as one line.

```bash
taskslash cores            # the counts and the weight, measured or the default
taskslash cores --measure  # measure the weight and store it
```

`--measure` runs a fixed integer loop on one thread for 1 s of thread CPU time on each kind of core,
3 rounds, and takes the median rate of each kind. The weight is the efficiency rate over the
performance rate, rounded to 2 places. On Linux the thread is pinned to the first allowed CPU of
each kind; on macOS it runs at a QoS class that puts it on that kind, and a run counts only when at
least 80% of its CPU ticks were on its own kind (a round gives up after 3 tries). It prints both
rates and stores the weight in `cores.json` beside the database, with the chip, the core counts and
the time. The daemon reads that file once when it starts, so restart it to use a new weight.

It refuses, exits 1 and stores nothing when the machine was over 15% busy in the second before,
when a round fails the kind check 3 times, or when the weight is outside 0.1 to 1.0. On a machine
with one kind of core it prints `one kind of core: no weight needed` and exits 0.
`scripts/install-service.ts` runs it after the binary is installed; a refusal there is a warning.

The daemon uses the stored weight only when the chip and both core counts match this machine;
else it uses 0.5 and its log says why. The limits: the loop is one thread, so it does not count
what two threads sharing a core (SMT) lose, and it runs at single core clocks, which can be higher
than the clocks with every core busy.

### Order

`--class` gives a job its priority class: `urgent`, `flake`, `interactive`, `normal` or
`background`, highest first. Without it the class is `$TASKSLASH_CLASS` (so a launcher can set it
once for everything it runs), else `normal`. An unknown class, from either, is a usage error
(exit 2).

A job's **submitter** is the nearest directory, from its working directory up, that holds a `.git`
(a directory in a clone, a file in a worktree), else the working directory itself. Fair share is
counted per submitter.

Each pass over the queue (on every submit, end and machine sample) takes the waiting jobs in this
order:

1. **Effective class**, highest first. A job that has waited more than 15 minutes moves up one
   class, and one more for every further 15 minutes, never past `urgent`.
2. **Within a class**, the submitter holding the least of the machine first: for each resource, the
   sum of `max(estimate, observed)` of its running jobs over that resource's budget, and the
   largest of the three (Dominant Resource Fairness). A submitter with nothing running holds 0. A
   job the pass starts counts at once, so two jobs from one idle worktree do not both go first.
3. Then the job that has waited longest, then the lower job number.

A job that fits starts. A job that does not is passed over and the pass goes on, so a later,
smaller job may start (**backfill**), unless the one passed over waits for room and has waited more
than 5 minutes:
then nothing behind it starts until it has (**the starvation guard**), and those behind it wait
with `behind <key> (job <n>), which has waited over 5 minutes and is not passed`. A pressure gate holds every
job. A higher class never stops, kills or freezes a running job; it is only first in line.

**Weights.** On the scope path a job runs with `-p CPUWeight=<w>` from its class: `urgent` 400,
`flake` 300, `interactive` 200, `normal` 100, `background` 20. Weights share out a busy CPU between
running jobs; they do not admit. The plain path has no weight.

A job that waits is told why on stderr when it is queued and every 15 seconds after, with its job
number. The line names the first thing that holds it, checked in this order: a pressure gate, the never-seen
rule, a resource. A resource line names the three running jobs that hold the most of it, biggest
first, and counts the rest. The first line of a job whose key has never run (and that was given
neither `--cpu` nor `--mem`) also says what its kind is assumed to take:

```
taskslash: job 18 waiting 45s (2nd in line): cpu needs 4.8, free 1.8; held by cli-db:test (job 3), visual (job 5), lint (job 7) and 8 more
taskslash: job 19 waiting 0s (1st in line): cpu pressure 52% over the 40% gate (never run before: assumed 2.0 threads; --cpu 0.1 says otherwise)
```

A daemon older than the job number sends lines without it (`taskslash: waiting 30s ...`).

`taskslash why <job>` prints the same sentence and `running` for a running job. For a job that
ended since the daemon started it names the run: `job 1 ended: run 3140 of shop/web:test, exit 0
(taskslash logs 1 shows its log)` (or that it ended without running, or that its run was not
recorded). It exits 1 for a job the daemon does not know (it forgets ended jobs when it restarts,
and keeps the newest 1000; `taskslash history` lists the keys). `taskslash why` with no job prints
one line per waiting job, `job 18 shop.wt-2 shop/web:test: <reason>`, or `nothing is waiting`;
with `--json`, an array of `{"job", "key", "submitter", "reason"}` (`[]` when nothing waits). With
`--json` and a job it prints the
reason: `{"kind":"resource","resource":"cpu","needs":4.8,"free":1.8,"held_by":[{"job":3,"key":
"cli-db:test","amount":3.0}]}`, `{"kind":"gate","gate":"cpu_pressure","value":52.0,"limit":40.0}`,
`{"kind":"never_seen","job":3,"key":"..."}`, `{"kind":"behind","job":3,"key":"..."}`,
`{"kind":"running"}`, or for an ended job `{"kind":"ended","ended":{"as":"run","run":3140,"key":
"...","exit_code":0}}` (`as` is also `never_ran`, `unrecorded` or `recording`). A `taskslash run` stopped
while it waits leaves the queue and its command never runs.

**Cancel a job from any terminal.** `taskslash cancel <job>` takes the number `status`, `why` and the
waiting line show. A waiting job leaves the queue: its `taskslash run` prints `taskslash: job 12
cancelled while waiting` and exits 1 without running the command. A running job is stopped by its
own `taskslash run`, which prints `taskslash: job 12 cancelled` and sends the command's process
group SIGTERM, then SIGKILL after `--grace` seconds (10 by default, 0 for SIGKILL straight away) if
it is still running; the run is recorded with the code it ends with (143 after SIGTERM, 137 after
SIGKILL), and `run` exits with that code. `cancel` prints `job 12 cancelled (was waiting)` or `job
12 cancelled (was running; SIGTERM sent, SIGKILL in 10s if it has not ended)` and exits 0; a second
cancel of the same job exits 0 and says it is already being cancelled. A job that is neither
waiting nor running exits 1, saying how it ended when the daemon remembers. There is no other
access check than the socket's: it sits in `$XDG_RUNTIME_DIR` in a directory only you can open, so
only you can cancel your jobs (a `TASKSLASH_SOCKET` elsewhere is as private as its directory).

**A fake machine, for tests.** With `TASKSLASH_FAKE_MACHINE=<file>` in its environment the daemon
reads the machine from that file (a `machine` object as `status --json` prints it) on every sample
instead of from `/proc`, keeping the last good reading when the file cannot be read. It exists so
tests can set the machine's load and pressure; do not use it otherwise.

### What status shows

`taskslash status` answers from the daemon's latest machine reading, taken once a second (free
space every 30 seconds), and lists the running jobs with their last live reading. The plain form is
a few lines: the daemon's build, pid and how long it has been up since when (and a
note when this `taskslash` is a different build), then CPU, the `some avg10` pressures, memory, each disk, each mount, then one line per
running job and one per waiting job, each with the worktree it was submitted from, or `no jobs
running or waiting`:

```
job 3  12s  shop.wt-1  shop/web:test (normal) 1.31 threads 706 MiB
waiting 9  shop.wt-2  visual (browser, background, as normal) 960s (2nd in line): ...
```

A running job shows how long it has run (`12s`, `1m05s`, `1h02m`) and its last reading (`-` before
the first one); `as normal` is a class waiting has raised.

| Field (`--json`) | What it is |
| --- | --- |
| `machine.sampled_at` | when the reading was taken, RFC 3339 UTC |
| `cpu.threads` | the CPUs the daemon may run on (its `Cpus_allowed_list`): the budget jobs can use, which can be fewer than are online |
| `cpu.threads_online` | every CPU the kernel has online |
| `cpu.performance_cores`, `cpu.efficiency_cores` | the logical CPUs of each kind among `threads`, only on a machine with both kinds: on Linux the allowed CPUs in `/sys/devices/cpu_core/cpus` and `cpu_atom/cpus`, on macOS each CPU's `cluster-type` in the IORegistry, used when the counts match `hw.perflevel0` and `hw.perflevel1` `logicalcpu` |
| `cpu.efficiency_weight` | what an efficiency core counts for in `cpu.capacity`, only on a machine with both kinds; `status` shows `efficiency core = 0.42`, or `0.50 (default)` when no measured weight matched |
| `cpu.performance_busy`, `cpu.efficiency_busy` | the busy share (0 to 1) of each kind's CPUs over the last second, only where the kinds are known |
| `cpu.busy` | the busy share (0 to 1) of the `threads` CPUs over the last second, from `/proc/stat`; iowait counts as idle |
| `*.pressure` | `/proc/pressure/{cpu,memory,io}`: the share of time, in percent, that some (`some`) or all (`full`) runnable work waited, averaged over 10 and 60 seconds. A missing `full` line is 0. macOS has no stall figures: there CPU `some_avg10` and `some_avg60` are a stand-in from the 1 and 5 minute loads, `100 * (load - capacity) / load` (0 at or under `cpu.capacity`), the share of runnable work with no CPU; it lags a burst and counts runnable threads. CPU `full` and IO are 0, and memory is the kernel's level (0, 10 or 50) |
| `memory.*_mib` | `/proc/meminfo`: `MemTotal`, `MemAvailable` (what can be handed out without swapping), `SwapTotal`, `SwapFree` |
| `io.disks[]` | each physical disk in `/sys/block` (not `loop`, `ram`, `zram` or `dm-` devices): `busy` is the share of time it had I/O in flight, `write_mib_s` its write rate. On macOS each `IOBlockStorageDriver` in IOKit, named by its whole disk (`disk0`), with disk images skipped and a virtual machine's own disk kept; `busy` there is an estimate, the growth of the summed read and write latency over the elapsed time, capped at 1, so parallel I/O on an SSD soon reads as 1 |
| `mounts[]` | `$HOME`, `$TMPDIR` and `/tmp`, one per file system: size, space free to you, and the share used |
| `load` | `/proc/loadavg` (`getloadavg` on macOS); on Linux for people only, on macOS the source of CPU pressure |
| `jobs[]` | each running job: `job`, `key`, `kind`, `class`, `submitter`, `started_at`, its `cpu_threads` and `mem_mib` now (null until the first reading and always on an unmeasured run), and its `estimate` |
| `waiting[]` | each waiting job, in the order of the last pass: `job`, `key`, `kind`, `class`, `effective_class` (only when waiting has raised it), `submitter`, `waited_s`, `position` (1-based), `reason` (the sentence), `why` (the reason object) and its `estimate` |

Shares and rates are 0 in the first second after the daemon starts, before there are two readings.

### taskslash top

`taskslash top` puts what `status`, `why` and `logs --follow` say on one screen, live:

```
cpu 35% busy on 12 threads, pressure 14.94   load 7.25 4.14 3.94
mem 11.1 of 31.3 GiB used, 64% available, pressure 0.09   io some 1.04 full 0.53
┌ jobs ────────────────────────────────────────────────────┐┌ job 110 web:test: running ───────┐
│  110 running            normal      repo.wt-1  web:test  ││ RUN  src/app.test.ts             │
│  111 waiting 1st 4s     background  repo.wt-2  e2e       ││ ✓ renders the list (12 ms)       │
│  112 exit 3 4s          normal      repo.wt-1  lint      ││                                  │
└──────────────────────────────────────────────────────────┘└──────────────────────────────────┘
q quit   j/k select   enter page the log   c cancel   ? keys
```

- **The strip** on top: CPU busy and the threads jobs may use (and on a machine with both core
  kinds each kind's busy share, `P 60% E 20%`), CPU pressure, the load average;
  memory used of total and the share available, memory pressure, and IO pressure (`some` and
  `full`). All pressures are `some avg10` unless named, in percent. It refreshes once a second.
- **The job list** on the left: the running jobs, then the waiting ones in queue order (place in
  line and time waited), then the finished runs, newest first (exit code, wall time, `cached`
  when moon replayed it, or `never started`). Each row has the job number (`r<id>`, the run id,
  for a run recorded before top opened or before the daemon restarted), its state, class, the
  submitting worktree's directory name and the key.
- **The output pane** on the right: the selected job's log, as many of its last lines as fit,
  following new output as it is written. Colours, cursor moves and other control characters are
  removed, so a job cannot scramble the screen. A waiting job shows why it waits; a job that left
  the queue before it was admitted shows `never started`.

Keys (`?` shows them on screen):

| Key | Does |
| --- | --- |
| up and down, `j` and `k` | move the selection, which stays on the same job as the list changes |
| enter | open the selected log in `$PAGER` (`less` when unset); quitting the pager returns to top |
| `c`, then `c` again | cancel the selected running or waiting job, as `taskslash cancel` does; any other key keeps it |
| `?` | show or hide the keys |
| `q`, Esc, Ctrl-C | quit and give the terminal back (Esc first closes the keys) |

The finished list holds at most 50: when top opens it takes the runs that ended last from the
daemon's records, and adds each job that finishes while it is open, the last to end first. A run recorded before logs were kept says
so in the output pane. A line at the bottom says when it missed
events because it read them too slowly, or when the daemon stops answering (top keeps trying).

`top` exits 1 with the message `status` prints when no daemon answers, and 2 when stdout is not a
terminal.

### Web view

`taskslash web` serves what `top` shows to a browser, for a phone or a tablet on the same network.
It is read-only: nothing on the page cancels or changes a job.

```bash
taskslash web --listen 192.168.0.10:8420  # or TASKSLASH_WEB_LISTEN; port 0 picks a free one
# taskslash web: http://192.168.0.10:8420/?token=4f1c...
```

- **The address** is required, from `--listen` or `TASKSLASH_WEB_LISTEN`; without one it exits 2,
  and it exits 1 when it cannot listen there. Bind to the LAN address, not `0.0.0.0`, on a machine
  with other networks.
- **The token** guards every request, the page and each `/api/` route alike: without it the answer
  is 401 with no body. It is `TASKSLASH_WEB_TOKEN` when set (at least 16 letters, digits, `-` or
  `_`; set it for a URL that stays the same), else 32 random bytes as hex, new at each start. The
  URL to open, token included, is printed once on stderr. The first load moves the token into a
  cookie (`HttpOnly`, `SameSite=Strict`) and out of the address bar. Logs can hold secrets, so open
  the URL only on devices you trust.
- **The page** has the machine strip (CPU busy and pressure, memory, memory and IO pressure, load),
  the job list (running, then waiting with the reason each waits, then the newest 50 finished runs)
  and the selected job's output, followed as it is written. It follows the device's light or dark
  setting and loads nothing from outside the machine.
- **Without a daemon** it starts anyway, says so once on stderr, and the page says the daemon is
  not running and tries again every second until it answers.

Only GET is answered (anything else is 405). The routes the page uses:

| Route | Answers |
| --- | --- |
| `/api/status` | what `taskslash status --json` prints; 503 when no daemon answers |
| `/api/recent` | the newest 50 recorded runs |
| `/api/events` | Server-Sent Events: one `data:` line per daemon event, as `taskslash events` prints it |
| `/api/log/job/<n>?from=<offset>`, `/api/log/run/<id>?from=<offset>` | a job's or a run's log from a byte offset, at most 1 MiB, with the next offset in `X-Next-Offset`; with no `from`, the last 64 KiB; a `from` past the end starts again from 0 (`X-Log-Reset: 1`); an unknown job or run is 404 |

To keep it running, give it a systemd user unit of its own, next to the daemon's. Put the token in
a file outside the repo, so the URL stays the same across restarts:

```bash
mkdir -p ~/.config/taskslash
printf 'TASKSLASH_WEB_TOKEN=%s\n' "$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')" > ~/.config/taskslash/web.env
chmod 600 ~/.config/taskslash/web.env
```

`~/.config/systemd/user/taskslash-web.service`:

```ini
[Unit]
Description=TaskSlash web view, read-only, on the LAN
After=taskslash.service

[Service]
ExecStart=%h/.cargo/bin/taskslash web --listen 192.168.0.10:8420
EnvironmentFile=%h/.config/taskslash/web.env
Restart=on-failure

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload && systemctl --user enable --now taskslash-web
journalctl --user -u taskslash-web        # the URL to open, token included
```

### Plugins

Anything else can plug into TaskSlash as a program of its own, in any language. A plugin is an
executable named `taskslash-<name>` on `PATH`, found the way git and cargo find theirs (so a repo can
ship one in its `node_modules/.bin`, and a Rust one installs to `~/.cargo/bin`).

```bash
taskslash plugins                         # every taskslash-<name> on PATH, and the path that runs
taskslash plugins --json                  # [{"name", "path", "shadowed", "builtin"}, ...]
taskslash hello world                     # runs taskslash-hello world
```

There are three kinds:

| Kind | What it does | |
| --- | --- | --- |
| command | `taskslash <name> [args...]` runs `taskslash-<name> [args...]` | here now |
| listener | follows the daemon's event stream (job queued, started, finished) and changes nothing | here now |
| filter | rewrites a job's output on its way to the log and the terminal (secret redaction) | here now |

A command plugin replaces the `taskslash` process, so its exit code and signals are its own. Built-in
commands always win: a `taskslash-run` never runs. With no `taskslash-<name>` on `PATH`,
`taskslash <name>` is a usage error (exit 2) that names the program it looked for. Only regular files
(or links to one) with an execute bit count. When two directories on `PATH` hold the same name, the
first one runs and `taskslash plugins` lists the later ones as shadowed. With none on `PATH`,
`taskslash plugins` says `no plugins on PATH` and what a plugin is named (`--json` prints `[]`).

A plugin needs no daemon to start, and gets this contract in its environment:

| Variable | What it holds |
| --- | --- |
| `TASKSLASH_PROTOCOL` | the version of the socket protocol, now `1`; it goes up on any breaking change |
| `TASKSLASH_SOCKET` | the daemon's socket path, as `taskslash` resolves it; unset when it does not resolve (no `XDG_RUNTIME_DIR`) |
| `TASKSLASH_BIN` | the absolute path of the running `taskslash`, to call back into it (`"$TASKSLASH_BIN" run -- ...`) |

An example: save this as an executable `taskslash-hello` on `PATH`, then run `taskslash hello world`.

<!-- plugin-example:start -->
```sh
#!/bin/sh
# taskslash-hello: greets, then says whether the daemon answers.
set -u
echo "hello, ${1:-you}"
echo "protocol $TASKSLASH_PROTOCOL"
if [ -S "${TASKSLASH_SOCKET:-}" ] && "$TASKSLASH_BIN" status >/dev/null 2>&1; then
  echo "the daemon is up"
else
  echo "no daemon"
fi
```
<!-- plugin-example:end -->

#### Listener plugins

A listener follows what the daemon does with jobs and cannot change any of it. It runs
`taskslash events`, which prints one line of JSON per job event on stdout as it happens, or it opens
`TASKSLASH_SOCKET` and subscribes itself: send `{"type":"subscribe"}` on a connection of its own, and
the daemon answers `{"type":"subscribed","protocol":1}`, then one event line per job event until the
listener hangs up. `taskslash events` prints only the event lines on stdout (on a terminal, one
`listening for job events` line on stderr first, so an empty screen does not look hung), exits 0 when the daemon goes away
and 1 when no daemon answers. The daemon starts no listener: run it yourself, or from a systemd unit
or launchd agent of your own.

```bash
taskslash events | jq -c 'select(.event.type == "finished" and .event.exit_code != 0)'
```

Each line is `{"type":"event","protocol":1,"seq":<n>,"event":{...}}`, with `seq` counting up per
daemon from 1. There are four events:

| `event.type` | Fields | When |
| --- | --- | --- |
| `queued` | `job`, `key`, `kind`, `class`, `submitter`, `cwd`, `argv`, `at` | the job is submitted, before it waits |
| `started` | `job`, `unit`, `launch`, `log`, `at` | the job is admitted and its command starts |
| `finished` | `job`, `key`, `exit_code`, `wall_ms`, `cached`, `moon_hash`, `run`, `log`, `at` | its run is recorded, or it left before it started |
| `dropped` | `count` | before the next event, when this listener missed some |

Every `queued` gets exactly one `finished`. `exit_code` is null when the job's client went away
before saying how the command ended, and `run` (the id `taskslash history` shows) is null when its
row was not written. A job that never started (its client hung up while it waited) has
`exit_code`, `run` and `log` null and `wall_ms` 0. `at` is RFC 3339, UTC. Events carry no output:
`log` is the job's log file, which the listener reads (`taskslash logs --run <id>`). A listener sees
only the events after it subscribed; nothing is replayed.

A slow listener never slows a job. The daemon queues at most 1024 events for each listener and
never waits for one: an event that does not fit is dropped for that listener, and the next event it
does get is preceded by one `dropped` with how many it missed (its `seq` is the last missed one's).
A listener whose connection fails is removed.

#### Filter plugins

A filter rewrites a job's output before it reaches the log or your terminal. `TASKSLASH_FILTER=<name>`
in your environment makes `taskslash run` and `taskslash moon` pass it through
`taskslash-filter-<name>` from `PATH`. It is one name, not a list. With no such program, both exit 2
and submit nothing. Unset or empty, there is no filter and no extra process.

```bash
cargo install --locked --path crates/taskslash-redact         # puts taskslash-filter-redact on PATH
TASKSLASH_FILTER=redact taskslash run -- ./deploy.sh
```

**The contract.** A filter reads the raw bytes on stdin and writes what may be kept to stdout until
stdin ends, then exits 0. It should flush after every read, or prompts and progress bars wait.

- One process runs per output stream, started before the command, with your environment. Its stderr
  is discarded, since an error text could quote the raw output.
- It is in a process group of its own, so a cancel, or Ctrl-C on `taskslash run`, does not stop it
  before the last output. Once the command has ended too, the filter gets 5 more seconds, even if it
  is still reading or printing; then it has failed. Time you take to read its output mostly does not
  count. With stdout piped, one Ctrl-C is for both: the command gets it, and the filter's 5 seconds
  start when the command ends. While the command has the terminal (your stdout is one, or it asked
  for the keyboard), Ctrl-C goes to the command alone, so press it again for the filter. Ctrl-Z does
  not stop a filter that is finishing. Ctrl-C on `taskslash moon` ends the client and its filters at once.
- When its client is killed, so is the filter, but not a process the filter itself started.
- When stdout and stderr are two streams there are two filters, so the order between the two in the
  log can differ from the order they were written in.
- The command inherits `TASKSLASH_FILTER`, so a nested `taskslash run` filters its own log too.
- A filter that does not read holds the command back, as a slow terminal does. `taskslash cancel`
  still ends the job.

**When a filter fails, the output is withheld.** It has failed when it ends before its input does,
exits non-zero, neither reads nor writes for 5 seconds once the command has ended, or runs out of the
5 seconds after a cancel or Ctrl-C (its process group is then killed). `[filter failed, output withheld]` then goes to the log and to you in place of
the rest of that stream. What the filter had already written stays, the other stream goes on, and the
command runs to its end with its own exit code. If you stop reading that stream, `taskslash run`
closes it to the command, as with no filter. A filter that cannot start means the command never runs:
`taskslash run` exits 127, and `taskslash moon` exits 1 and records 127 for the target. TaskSlash never writes the raw output to disk.

**The redactor**, `taskslash-filter-redact`, replaces each secret it knows with `[redacted]`. It knows
values, not patterns:

- the value of every environment variable whose name ends in `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`,
  `PASSPHRASE`, `CREDENTIALS` or `KEY` (any case), when it is at least 8 bytes long;
- the value of every variable named in `TASKSLASH_REDACT` (`TASKSLASH_REDACT=PIN,DB_URL`), at any
  length.

A value with line breaks counts as its separate lines, each held to the same length rule.

It does not cover:

- a secret in the command line itself, which is still stored and shown;
- files a tool writes itself: moon's own cache keeps the raw output of its tasks;
- a secret that is not in the environment, such as one read from a file or a secret store;
- a secret the program encodes or breaks up with colour codes.

#### Benchmark

`taskslash benchmark` is a command plugin this repo ships (`crates/taskslash-benchmark`). It
compares commands, commits or a ToggleSlash flag's variations on wall time, runs each one through
`taskslash run` so the daemon measures it, and counts only the runs taken while the machine was
calm. It reaches TaskSlash only through `$TASKSLASH_BIN` (`run` and `history --json`), so it needs
the daemon and, on Linux, a systemd user session: an unmeasured run stops it.

```bash
cargo install --locked --path crates/taskslash-benchmark      # puts taskslash-benchmark on PATH
taskslash benchmark --cmd 'sleep 0.2' --cmd 'sleep 0.3'
taskslash benchmark --commits main HEAD --build 'cargo build --release' -- target/release/app
taskslash benchmark --flag new-parser --variations '"a","b","c"' -- bun test
```

Each call takes exactly one of three forms (anything else is a usage error, exit 2):

| Form | Sides | Labels |
| --- | --- | --- |
| `--cmd A --cmd B` | the two commands, each run through `sh -c` | `A` and `B` |
| `--commits <rev> <rev> [--build <cmd>] -- <command>` | the command in a detached worktree of each commit, under `$TMPDIR/benchmark-<id>` | the revs |
| `--flag <key> [--variations <json>,<json>,...] -- <command>` | the command with `TGL_FLAG_<KEY>` set to each JSON value (`true,false` by default) | the values |

`--build` runs once in each worktree, through `taskslash run --kind build`, before anything is
measured; a build that fails stops the benchmark (exit 1) and names the rev and its exit code. The
worktrees are removed however the benchmark ends, Ctrl-C included. A flag side adds that one
variable and nothing else: the key uppercased, every character outside A to Z and 0 to 9 written
as `_` (`bench-demo` is `TGL_FLAG_BENCH_DEMO`). With more than two variations, each is compared
with the first.

Every side gets one warm-up run, which is thrown away. Then the sides take turns, one run each per
round, until each has `--runs` calm runs (10 by default, at least 5). A run is calm when the daemon
measured it and the machine's CPU `some avg10` pressure is known for it and at most 40, the line
the daemon's own estimates use. A run that is not calm is dropped and its side runs again in the
next round. The daemon samples the machine once a second, so a run much shorter than that often
has no sample inside it and is dropped: expect more rounds for sub-second commands. After 4 times
`--runs` rounds the benchmark stops; if a side then has fewer than 5 calm runs it prints what it
has and exits 1 with `machine never calm: <k> of <m> runs dropped`.

The table gives each side's median and quartiles of wall time, CPU seconds and peak memory over its
calm runs. The verdict is a two-sided Mann-Whitney U test on wall time: a difference is real when
p < 0.05 and the medians differ, and the percentage is the difference of the medians over the first side's median.

```text
side  runs  dropped  wall s (q1..q3)       cpu s (q1..q3)        peak MiB (q1..q3)
A       10       26  0.216 (0.215..0.220)  0.002 (0.002..0.002)  0.7 (0.7..1.0)
B       10       28  0.317 (0.315..0.322)  0.002 (0.002..0.002)  1.0 (0.7..1.0)

B is slower than A by 46.4% (p<0.001)
```

Progress goes to stderr. `--json` prints one object in place of the table:
`{"sides":[{"label","runs","dropped","wall_s":{"median","q1","q3"},"cpu_s":{...},"peak_mib":{...}}],"comparisons":[{"a","b","p","faster","by_pct","real"}]}`.
It exits 0 when it finished (whatever the verdict), 1 when a run failed, was not measured or the
machine was never calm (a failed run names its side, its exit code and the `taskslash logs --run`
to read), 2 on a usage error, and 128+N when signal N stopped it.

### Install the daemon as a user service

```bash
bun scripts/install-service.ts
journalctl --user -u taskslash -f         # Linux: the launch path, then one line per job start and end
tail -f ~/Library/Logs/taskslash.log      # macOS: the same lines
```

On Linux it installs a systemd user unit. On macOS it writes a launchd user agent,
`~/Library/LaunchAgents/taskslash.plist`, that launchd starts at login and again after a failed
exit, bootstraps it into `gui/<uid>`, and waits for the daemon to answer `status`; when it does not,
it shows the end of the log. `launchctl kickstart gui/$(id -u)/taskslash` starts it again.

**On a Mac**, install the toolchains first. Install [rustup](https://rustup.rs) (not `brew install rust`),
then run `rustup toolchain install` in the repo dir (see [Develop](#develop)). Install Bun, the version
in `.tool-versions`. Then, from a login shell with `~/.cargo/bin` on `PATH` (`source ~/.cargo/env`),
run `bun scripts/install-service.ts` from the repo dir. Do not use `sudo`: the installer writes only
under `$HOME`.

The same command also upgrades: rerun it after pulling a new `main`, and a job running during the restart keeps running but is not recorded.

> **Status: alpha.** Changing fast. Expect breaking changes between versions.

## Layout

| Path | What it is |
| --- | --- |
| `packages/engine` | the engine, a TypeScript library |
| `crates/taskslash-core` | the engine, a Rust library |
| `crates/taskslash` | the `taskslash` command (the Rust binary) |
| `crates/taskslash-floor` | a bare pass-through and a start benchmark, the floor TaskSlash's own overhead is read against |
| `crates/taskslash-benchmark` | the `taskslash benchmark` command plugin |
| `crates/taskslash-redact` | the secret redactor, a filter plugin |
| `scripts` | the repo checks, and `record-machine.ts`, which records a proof run |

## Develop

```bash
bun install
bun run taskslash --version
bun run taskslash --help
bun run typecheck && bun run lint && bun run format:check && bun run test && bun run build
```

The Rust crates need [rustup](https://rustup.rs): `rust-toolchain.toml` pins the toolchain, and
`rustup toolchain install` installs it, once per machine. There is no release workflow for the
binary yet.

See [`AGENTS.md`](AGENTS.md) for the full gate and [`CONTRIBUTING.md`](CONTRIBUTING.md) for how to
send a change.

## Licence

MIT, see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE).
