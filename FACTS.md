# TaskSlash facts

Checked against main at b777a01 on 2026-12-12.

## What it is
TaskSlash stops builds and tests that start at the same time from overloading one computer: each one waits in a queue until your computer has capacity for it. It is early (alpha), version 0.1.0; `taskslash --version` also names the commit it was built from.

## Today
- `daemon-queue`: A daemon, `taskslash daemon`, holds the queue and decides when each submitted job starts.
- `run-command`: `taskslash run -- <command>` runs a command as a job, in your directory with your environment and terminal, and exits with the command's own exit code. With its output piped and a terminal on stdin, a background run that no shell can bring back to the foreground hangs its command up when that asks for the terminal.
- `admission-by-capacity`: A job starts when its estimated CPU, memory and disk writes fit in the CPU, memory and disk writes the computer has free (on Apple silicon and on Linux hybrid Intel CPUs an efficiency core counts for half a thread, and the machine's own CPU use counts each kind of core at its own busy share), and waits while the machine's CPU, memory or I/O pressure is over a set line. A job too big to ever fit starts when nothing else runs, and a job held only by load TaskSlash does not run starts after a set wait.
- `learned-estimates`: The daemon estimates what a job will cost from the recorded runs of the same name (a `--name`, else the command's first two words, or a `sh -c` script's, past a leading `cd <dir> &&` and inside `env`, `nice` and `timeout`, with paths cut to their last part and at most 60 characters), and falls back to a default for its kind (test, typecheck, build, browser, command) until there is history.
- `measured-runs`: With a systemd user session, each job runs in its own systemd scope and the daemon records its wall time, CPU, peak memory, disk writes and exit code in a SQLite database. On macOS a `taskslash run` job is measured instead by its process group and a moon target by its process tree, their memory peak sampled every 250 ms.
- `priority-classes`: A job has a priority class (urgent, flake, interactive, normal, background), and within a class the worktree using the least of the machine goes first.
- `waiting-reason`: A job that waits says its job number and why on stderr, naming the three biggest jobs that hold it and counting the rest, and the first time a job that never ran waits it says what it was assumed to take. `taskslash why <job>` prints the same reason, also as JSON, or for a job that ended since the daemon started, its run and exit code; `taskslash why` with no job lists every waiting job and why.
- `cancel`: `taskslash cancel <job>` stops a job from any terminal of the same user: a waiting job leaves the queue without running, and a running job's command gets SIGTERM, then SIGKILL after a grace period (10 seconds unless `--grace` says otherwise), and its run is recorded with the code it ended with.
- `give-up-waiting`: `taskslash run --no-wait` gives up at once when the job cannot start now, and `taskslash run --timeout <seconds>` gives up once it has waited that long. Either prints the reason it was waiting for, takes the job off the queue without running it, and exits 75.
- `orphaned-command`: When a `taskslash run` or `taskslash moon` dies before its command ends, the daemon stops what is left of the command (SIGTERM, then SIGKILL 10 seconds on), counts the job as running until it is gone, and records the run with no exit code. A `taskslash run` or `taskslash moon` holds each command it starts until the daemon has its pid, so one killed in between leaves no command at all.
- `moon-targets`: `taskslash moon <targets>` runs moon targets as one job per target, each once, after its dependencies passed, and ends with a line per target naming the key its run is recorded under and, for a failed target, the command that prints its log; a target that matches nothing lists the projects or tasks that do exist. A repository with a `scripts/moon.ts` wrapper at its root has moon run through it (`bun scripts/moon.ts`), as its own scripts do.
- `job-logs`: Every job's output is kept in a log file of its own until it passes a set age or the logs pass a set size, and `taskslash logs` prints it, by job (running or ended since the daemon started), run, name or the last failure in your worktree (or on the whole machine with `--all`), after a line saying whose run it is, its exit code and when it started. With no daemon running, it still prints a run's log by run, name or last failure, reading the database.
- `history`: `taskslash history` lists every job name with runs, and `taskslash history <name>` prints a job's estimate and what its last runs cost and where they ran; an unknown name exits 1 and suggests names like it. It works with no daemon running, reading the database. Inside a moon workspace, `taskslash history <project>:<task>` finds that target's runs under the repository's name, which is its `origin` remote's name, so every clone and worktree of it shares one history.
- `status`: `taskslash status` shows the daemon's version and how long it has run, the machine's load, pressure, memory, disks and the running and waiting jobs with the worktree each came from and how long each has run, or that no job runs or waits, also as JSON.
- `top`: `taskslash top` shows the machine's load and pressure, the running and waiting jobs, the newest finished runs, and the selected job's output on one live terminal screen, from which you can page a log or cancel a job.
- `possibly-stuck`: A measured job that has printed nothing and used next to no CPU for 10 minutes (set per kind) is marked possibly stuck, with how long it has been quiet, in `taskslash status`, `taskslash why <job>` and `taskslash top`, also as JSON; the mark only reports and never stops or slows the job.
- `events`: `taskslash events` prints one JSON line per job queued, started and finished, for other tools to follow.
- `web-view`: `taskslash web --listen <address>` shows the machine, the running, waiting and finished jobs and a job's live output in a browser on your network, read-only, behind a token printed in the URL to open.
- `command-plugins`: A program named `taskslash-<name>` on `PATH` runs as `taskslash <name>` unless `<name>` is a built-in command, and `taskslash plugins` lists them.
- `filter-plugins`: With `TASKSLASH_FILTER=<name>` set, `taskslash run` and `taskslash moon` pass a job's output through the program `taskslash-filter-<name>` before it reaches the log or your terminal; when the filter fails, the rest of that output is withheld, never shown raw.
- `redactor`: `TASKSLASH_FILTER=redact` replaces the secrets in a job's output with `[redacted]`: the values of environment variables named like a secret (ending in TOKEN, PASSWORD, KEY and the like) and of the ones you list. It is a plugin you install from the repo with cargo, and it does not cover the command line itself, files a tool writes (moon's own cache), or a secret that is not in the environment.
- `benchmark`: `taskslash benchmark` compares two commands, two commits or a flag's variations on wall time, counting only the runs taken while your computer was calm, and says whether the difference is real; it is a plugin you install from the repo with cargo.
- `desktop-proof`: On one desktop, three gates and two browser runs started together stayed under the pressure lines through TaskSlash, and the whole load finished sooner than without it, though each browser run took longer (docs/proof/phase-1.md).
- `no-release`: There is no release you can install yet: you build it from source with cargo.

## Planned
- `machine-pool`: Scheduling across a pool of machines.
- `ci-runners`: Scheduling for CI.

## Licence
- `licence`: open source under the MIT licence

## Where it runs
- `linux-systemd`: Linux with a systemd user session, where jobs are measured; `bun scripts/install-service.ts` builds it from the repo with cargo and installs the daemon as a systemd user service.
- `linux-no-systemd`: Linux without a systemd user session (a container or a CI runner), where jobs run unmeasured and only wall time and exit code are recorded.
- `macos`: macOS on Apple silicon, where `taskslash run` jobs are measured by process group and moon targets by process tree; the memory peak is sampled, and CPU pressure is a stand-in from the load average over the machine's capacity. The disks' busy share and write rate come from IOKit, so `taskslash status` lists each physical disk. A job waits on the CPU budget, CPU pressure, memory and the disk-write budget, but not on I/O pressure; `bun scripts/install-service.ts` installs the daemon as a launchd user agent.
