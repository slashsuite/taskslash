import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "vitest";

// gate.json at the root lists the steps a local gate runs. It must run what CI's `gate` job runs, in the
// same order, so a change to one without the other fails here. Machine setup is not a gate step: a
// one-line step is named by its run line, a multi-line one by its step name.
const excludedRuns = new Set(["rustup toolchain install"]);
const excludedNames = new Set(["Start a systemd user session"]);

const root = join(import.meta.dirname, "../..");
type Fields = Record<string, unknown>;
const isRecord = (v: unknown): v is Fields =>
  typeof v === "object" && v !== null && !Array.isArray(v);

function record(value: unknown): Fields {
  if (!isRecord(value)) throw new Error("Expected a mapping");
  return value;
}

function workflow(file: string) {
  return record(Bun.YAML.parse(readFileSync(join(root, ".github/workflows", file), "utf8")));
}

function job(value: unknown) {
  const fields = record(value);
  if (!Array.isArray(fields.steps)) throw new Error("Expected job steps");
  const steps = fields.steps.map(record).map((step) => ({
    run: typeof step.run === "string" ? step.run.trim() : "",
    name: typeof step.name === "string" ? step.name : "",
    directory: step["working-directory"],
    tolerated: step["continue-on-error"] ?? false,
  }));
  return { steps, tolerated: fields["continue-on-error"] ?? false, condition: fields.if };
}

const ci = workflow("ci.yml");
const jobs = record(ci.jobs);
const reporting = workflow("audit.yml");
const local = job(JSON.parse(readFileSync(join(root, "gate.json"), "utf8")));
const audit = "bun run audit";

test("gate.json runs what CI's gate job runs, in the same order", () => {
  const runs = job(jobs.gate).steps.filter(
    (s) => s.run && !excludedRuns.has(s.run) && !excludedNames.has(s.name),
  );
  expect(runs.length).toBeGreaterThan(0);
  // gate.json runs every command from the root, so a step in another directory would differ.
  for (const step of runs) expect(step.directory).toBeUndefined();
  expect(local.steps.map((s) => s.run)).toEqual(runs.map((s) => s.run));
});

// A tolerated step failure lets later commands run. A tolerated job failure passes the gate.
function succeeds(target: ReturnType<typeof job>, exits: Record<string, number>): boolean {
  for (const step of target.steps) {
    if (!step.run || !exits[step.run]) continue;
    if (step.tolerated) continue;
    return target.tolerated !== false;
  }
  return true;
}

test("npm advisories stay outside pull requests and the local gate", () => {
  expect(ci.on).toHaveProperty("pull_request");
  for (const target of [...Object.values(jobs).map(job), local]) {
    expect(succeeds(target, { [audit]: 1 })).toBe(true);
    for (const step of target.steps) expect(step.run).not.toMatch(/\bbun (?:run )?audit\b/);
  }
});

test("failing tests still block both gates", () => {
  for (const target of [job(jobs.gate), local]) {
    expect(succeeds(target, { "bun run test": 1 })).toBe(false);
  }
});

test("daily and manual audits on main report failures after a frozen install", () => {
  expect(reporting.on).toEqual({ schedule: [{ cron: "37 5 * * *" }], workflow_dispatch: null });
  expect(reporting.permissions).toEqual({ contents: "read" });
  const target = job(record(reporting.jobs).audit);
  expect(target.condition).toBe("github.ref == 'refs/heads/main'");
  const commands = target.steps.filter((s) => s.run);
  expect(commands.map((s) => s.run)).toEqual(["bun install --frozen-lockfile", audit]);
  expect(commands[1]?.name).toBe("audit");
  expect(succeeds(target, { [audit]: 1 })).toBe(false);
});
