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
The kernel's stall reading for CPU, memory or I/O.
_Avoid_: load

**Pressure gate**:
A pressure line that holds every job while it is crossed.
_Avoid_: gate (alone: the gate is the checks on a pull request)

**Unmanaged load**:
Machine use that no managed job accounts for.
