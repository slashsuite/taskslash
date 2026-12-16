import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "vitest";

// gate.json at the root lists the steps a local gate runs. It must run what CI's `gate` job runs, in the
// same order, so a change to one without the other fails here. Machine setup is not a gate step: a
// one-line step is named by its run line, a multi-line one by its step name.
const excludedRuns = new Set(["rustup toolchain install"]);
const excludedNames = new Set(["Start a systemd user session"]);

const root = join(import.meta.dirname, "../..");
interface Step {
  name?: string;
  run?: string;
  "working-directory"?: string;
  "continue-on-error"?: boolean;
}
interface Job {
  steps: Step[];
  if?: string;
  "continue-on-error"?: boolean;
}

function workflow<Id extends string>(file: string) {
  return Bun.YAML.parse(readFileSync(join(root, ".github/workflows", file), "utf8")) as {
    on: Record<string, unknown>;
    permissions: Record<string, string>;
    jobs: Record<Id, Job>;
  };
}

const ci = workflow<"gate" | "macos" | "deny">("ci.yml");
const reporting = workflow<"audit">("audit.yml");
const local = JSON.parse(readFileSync(join(root, "gate.json"), "utf8")) as Job;
const audit = "bun run audit";

test("gate.json runs what CI's gate job runs, in the same order", () => {
  const runs = ci.jobs.gate.steps.filter(
    (s) => s.run && !excludedRuns.has(s.run.trim()) && !excludedNames.has(s.name ?? ""),
  );
  expect(runs.length).toBeGreaterThan(0);
  for (const step of runs) expect(step["working-directory"]).toBeUndefined();
  expect(local.steps.map((s) => s.run)).toEqual(runs.map((s) => s.run?.trim()));
});

// Stub command exits without installing packages or contacting the registry.
// A tolerated step failure lets later commands run. A tolerated job failure passes the gate.
function succeeds(job: Job, exits: Record<string, number>): boolean {
  for (const step of job.steps) {
    if (!step.run || !exits[step.run.trim()]) continue;
    if (step["continue-on-error"]) continue;
    return job["continue-on-error"] ?? false;
  }
  return true;
}

test("npm advisories stay outside pull requests and the local gate", () => {
  expect(ci.on).toHaveProperty("pull_request");
  for (const job of [...Object.values(ci.jobs), local]) {
    expect(succeeds(job, { [audit]: 1 })).toBe(true);
    for (const step of job.steps) expect(step.run ?? "").not.toMatch(/\bbun (?:run )?audit\b/);
  }
});

test("test failures still block both gates", () => {
  for (const job of [ci.jobs.gate, local]) {
    expect(succeeds(job, { "bun run test": 1 })).toBe(false);
  }
});

test("daily and manual audits on main report failures after a frozen install", () => {
  expect(reporting.on).toEqual({ schedule: [{ cron: "37 5 * * *" }], workflow_dispatch: null });
  expect(reporting.permissions).toEqual({ contents: "read" });
  const job = reporting.jobs.audit;
  expect(job.if).toBe("github.ref == 'refs/heads/main'");
  const commands = job.steps.filter((s) => s.run);
  expect(commands.map((s) => s.run)).toEqual(["bun install --frozen-lockfile", audit]);
  expect(commands[1]?.name).toBe("audit");
  expect(succeeds(job, { [audit]: 1 })).toBe(false);
});
