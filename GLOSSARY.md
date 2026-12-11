# Glossary

The domain words TaskSlash uses, in its code, its docs and its messages.

## TaskSlash

**Job**:
One command submitted to the daemon, which waits and then runs.
_Avoid_: task (a task is moon's)

**Run**:
The recorded row of a finished job.

**Key**:
A job's name, which groups its history.

**Kind**:
A job's cost class: test, typecheck, build, browser or command.

**Class**:
A job's priority: urgent, flake, interactive, normal or background.

**Submitter**:
The checkout a job came from: the unit of fair share.

**Estimate**:
The learned CPU, memory, write rate and duration a key costs.

**Admission**:
The daemon's decision to start a waiting job.

**Budget**:
The share of CPU, memory and disk writes that jobs may use together.

**Pressure**:
The kernel's stall reading for CPU, memory or I/O. On macOS, which has no stall reading, CPU
pressure is a stand-in from the load average over capacity.
_Avoid_: load, for the load average itself

**Pressure gate**:
A pressure line that holds every job while it is crossed.
_Avoid_: gate (alone: the gate is the checks on a pull request)

**Unmanaged load**:
Machine use that no managed job accounts for.

**Calm**:
Of a run: measured, with the machine's CPU pressure during it known and not over the pressure gate.
_Avoid_: quiet, idle

**Filter**:
A plugin that rewrites a job's output before it reaches the log or the caller.
_Avoid_: hook, middleware

## Benchmark

**Benchmark**:
A comparison of two or more sides on the wall time of their calm runs.
_Avoid_: bench (alone: the floor's start benchmark is another thing)

**Side**:
One of the things a benchmark compares: a command, a commit or a flag variation.
_Avoid_: variant, arm, candidate

**Verdict**:
A benchmark's finding on whether one side's wall time really differs from another's, and by how much.
_Avoid_: result, winner
