import { readFileSync } from "node:fs";
import { join } from "node:path";
import { expect, test } from "vitest";

// gate.json at the root lists the steps a local gate runs. It must run what CI's `gate` job runs, in the
// same order, so a change to one without the other fails here. Machine setup is not a gate step: a
// one-line step is named by its run line, a multi-line one by its step name.
const excludedRuns = new Set(["rustup toolchain install"]);
const excludedNames = new Set(["Start a systemd user session"]);

const root = join(import.meta.dirname, "../..");
const isRecord = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);
const list = (v: unknown): unknown[] => (Array.isArray(v) ? v : []);

function ciRuns(): string[] {
  const ci: unknown = Bun.YAML.parse(readFileSync(join(root, ".github/workflows/ci.yml"), "utf8"));
  const jobs = isRecord(ci) ? ci.jobs : undefined;
  const gate = isRecord(jobs) ? jobs.gate : undefined;
  if (!isRecord(gate)) throw new Error("ci.yml has no gate job");
  const runs = list(gate.steps).filter(
    (s): s is Record<string, unknown> & { run: string } =>
      isRecord(s) &&
      typeof s.run === "string" &&
      !excludedRuns.has(s.run.trim()) &&
      !(typeof s.name === "string" && excludedNames.has(s.name)),
  );
  // gate.json runs every step from the root, so a CI step with its own directory would not match.
  const elsewhere = runs.filter((s) => s["working-directory"] !== undefined).map((s) => s.run);
  expect(elsewhere).toEqual([]);
  return runs.map((s) => s.run.trim());
}

function gateRuns(): string[] {
  const gate: unknown = JSON.parse(readFileSync(join(root, "gate.json"), "utf8"));
  return list(isRecord(gate) ? gate.steps : undefined).map((s) =>
    isRecord(s) && typeof s.run === "string" ? s.run : "",
  );
}

test("gate.json runs what CI's gate job runs, in the same order", () => {
  const ci = ciRuns();
  expect(ci.length).toBeGreaterThan(0);
  expect(gateRuns()).toEqual(ci);
});
