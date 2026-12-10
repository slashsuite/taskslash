# Personas

The readers that judge TaskSlash work: the output, flags and exit codes of the `taskslash` command,
and the planned read-only browser view. They are made-up people for the users
[`README.md`](../../README.md) describes: people who run builds and tests on one machine and want
them admitted against the room it has. They are not research participants, and a vote from one is a
model's guess at what that person would say, not what a real person said.

There are five, an odd number, so a vote of all five always has a winner. Every persona runs on
`sonnet`.

## What they judge

* **`cli`:** the `taskslash` command: `run`, `why`, `history`, `status`, `cancel` and `moon`,
  their output, the waiting messages and the exit codes.
* **`web`:** the planned read-only browser view of the job list, a job's live output and the
  machine strip, used from a tablet or phone. That view is not built yet, so for now the `web`
  focus is judged from its design. The model is still `sonnet`, because once the view exists it
  will be judged from screenshots, and a model that refuses image calls cannot read them.

## Who the users are

| Who uses it | Covered by | Gap |
| --- | --- | --- |
| Developer running several coding agents in worktrees on one desktop | Priya (four agents, gates time out together) | Nobody on macOS or Windows. On macOS moon targets run unmeasured, and there is no I/O gate and no disk-write budget; Windows is not supported. |
| Coding agent submitting its gate | The agent (reads only stdout, stderr and exit codes) | Nobody who drives TaskSlash through a library rather than the command. |
| Engineer on a large monorepo running many targets locally | Tomasz (moon, cares about per-key estimates) | Nobody on a build tool other than moon. |
| Owner of a self-hosted CI runner on a shared workstation | Femi (CI next to his own work) | Nobody running more than one machine, or a pool of runners. |
| Expert lens | The systems engineer | Judges craft only; says nothing about whether anyone would install or keep it. |

The gaps are prompts, not personas: nothing here has been invented to fill them. Add one only
when a vote would be judged unfairly without that person.

## The personas

The table is generated from [`personas.json`](personas.json). Do not edit it by hand.

<!-- personas:start -->
| Persona | Group | Model | Who | Looks for (cli) | Looks for (web) |
| --- | --- | --- | --- | --- | --- |
| Priya | Developer with agents | sonnet | Priya, 36, a freelance developer who runs four coding agents in separate worktrees on one desktop. When they all start their gates at once the tests time out for no reason in the code, and she wants the machine to queue them instead of choking. | whether taskslash run is a drop-in wrapper that keeps her command's output and exit code, whether a waiting job says in one line what it waits for, whether status answers is this machine busy at a glance, and whether cancel stops the right job. | whether the job list shows from across the room which gates run and which wait, whether a job's live output is readable on a tablet, and whether the machine strip makes it plain how much room is left. |
| The agent | Coding agent | sonnet | A coding agent that submits its gate through taskslash run from its own worktree. It reads only stdout, stderr and exit codes, never a screen, and it has to decide on its own whether to wait, give up or try later. | whether waiting and giving up are machine-readable: a fixed exit code for gave up (75) apart from the command's own, a reason it can parse, --json where it needs one, and no prompt or colour that breaks when nobody is at a terminal. | whether the web view would show a human what the agent's job is doing and why it waits, using the same job names and reasons the agent saw, so the two never tell different stories. |
| Tomasz | Monorepo engineer | sonnet | Tomasz, 42, an engineer on a large moon monorepo with hundreds of targets, who runs many of them locally through taskslash moon. He cares whether each target's estimate is right, because a wrong one either starves the desktop or leaves cores idle. | whether taskslash moon runs each target as its own job and exits 0 only when all passed, whether history shows the estimate per key and the runs it came from, and whether a key name like repo/project:task is easy to type and find. | whether the job list groups or filters many targets from one moon run without drowning in rows, and whether a target's estimate and past runs are one tap from its job. |
| Femi | Self-hosted runner owner | sonnet | Femi, 39, runs a self-hosted CI runner on the workstation he also works at. CI jobs land on it at any hour, and he wants them admitted against the room his own work leaves, so a pipeline never makes his editor stutter. | whether a CI job wrapped in taskslash run waits rather than fails when the machine is busy, whether --timeout gives up with a clear exit code a pipeline can retry on, and whether the daemon runs unattended under systemd and survives a restart. | whether he can check from his phone what CI is running on his machine and how much it costs, without a login or a port open to the world, and whether a stuck job is easy to spot. |
| The systems engineer | Expert lens | sonnet | An experienced Linux systems engineer who knows cgroups, systemd scopes, pressure stall information and admission control. Judges the craft of what the tool does and shows, not whether anyone needs it. | whether resource numbers carry units and match what the kernel reports, whether scope and plain-child launches are named honestly, whether signals, exit codes and cancel behave as a Unix tool should, and whether the output is consistent and reads without colour. | whether the machine strip shows pressure and headroom truthfully rather than a decorative gauge, whether the information hierarchy is clear, and whether the view looks made for this job rather than like a template. |
<!-- personas:end -->

## Edit, add or remove

Everything lives in `personas.json`. Edit the file, then run:

```bash
bun scripts/personas.ts          # rewrites the table above
bun scripts/personas.ts --check  # exits 1 if the file is invalid or the table is stale
```

`--check` also runs in the `scripts` project's `lint` task, so `bun run lint` catches a
stale table.

* **Edit:** change `profile`, `focus`, `group` or `model` in place. Keep the `id` if a past vote
  names that persona.
* **Add or remove:** the file must keep exactly five personas. To add one, remove another first, or
  change the count in `scripts/personas.ts` in the same change and say why.
* **Focus:** each persona has exactly two focus keys, `cli` and `web`. A missing or extra key
  fails the check.
* **New group or model:** add it to `groups` or `models` first.

## Running a vote with them

With five readers and one vote each, a majority always exists, so no tie rule is needed. Every
reader must still vote on every item, or the count is not five. Say which models ran; a persona
that refuses an image call is not a vote on that item.
