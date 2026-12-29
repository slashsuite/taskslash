/**
 * Installs or upgrades TaskSlash as a user service on this machine, in one command:
 * `bun scripts/install-service.ts` from the repo root. It takes no arguments. The service is a
 * systemd user unit on Linux and a launchd user agent on macOS.
 *
 * The steps run in order, and the first one that fails stops the script with exit 1 and the
 * failing command's output: cargo install the binary, then the service. Between the two it runs
 * `taskslash cores --measure` (with no TASKSLASH_DB or XDG_STATE_HOME, so the weight goes beside the
 * service's own database); a refusal there is a warning, not a failure, and the daemon then counts
 * an efficiency core at the default 0.5.
 * - systemd: copy the unit into the user's systemd directory, daemon-reload, then restart the
 *   unit when it is active (an upgrade) or enable it now otherwise (a first install).
 * - launchd: write the agent's plist (`launchd.ts`) to ~/Library/LaunchAgents, take out the agent
 *   when it is loaded (an upgrade), then bootstrap it, which starts it.
 * Last, it waits for the daemon to answer `status`, so the run only reports success when the
 * daemon is up; when it does not, it shows the journal or the agent's log.
 */
import { copyFileSync, mkdirSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { normalizeExitCode } from "./exit-code.ts";
import { LABEL, plist } from "./launchd.ts";

const UNIT = "taskslash";
const REPO_ROOT = join(import.meta.dir, "..");
const BINARY = join(homedir(), ".cargo", "bin", "taskslash");
const UNIT_SOURCE = join(REPO_ROOT, "crates", "taskslash", "systemd", `${UNIT}.service`);
const UNIT_DIR = join(process.env.XDG_CONFIG_HOME || join(homedir(), ".config"), "systemd", "user");
const READY_TIMEOUT_MS = 10_000;
const READY_POLL_MS = 250;
const READY_PROBE_MS = 1_000;

if (process.argv.length > 2) {
  process.stderr.write(`usage: bun scripts/install-service.ts (takes no arguments)\n`);
  process.exit(2);
}

type Captured = { exitCode: number; output: string };

/** Runs argv with no shell and returns its exit code and combined output. */
function capture(argv: string[], timeout?: number): Captured {
  const result = Bun.spawnSync(argv, {
    cwd: REPO_ROOT,
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
    ...(timeout === undefined ? {} : { timeout }),
  });
  const output = `${result.stdout.toString()}${result.stderr.toString()}`;
  return { exitCode: normalizeExitCode(result.exitCode), output };
}

/** Stops the script with exit 1, naming the step and printing the output that explains it. */
function fail(label: string, output: string): never {
  process.stderr.write(
    `install-service: ${label} failed\n${output.endsWith("\n") ? output : `${output}\n`}`,
  );
  process.exit(1);
}

/** Runs one step; a non-zero exit (or a command that cannot start) fails the script. */
function step(name: string, argv: string[]): string {
  let result: Captured;
  try {
    result = capture(argv);
  } catch (error) {
    fail(name, error instanceof Error ? error.message : String(error));
  }
  if (result.exitCode !== 0) fail(name, result.output);
  return result.output;
}

/** Like `step`, but the command's output goes straight to the terminal, for a long build. */
function liveStep(name: string, argv: string[]): void {
  let exitCode: number;
  try {
    const result = Bun.spawnSync(argv, {
      cwd: REPO_ROOT,
      stdin: "ignore",
      stdout: "inherit",
      stderr: "inherit",
    });
    exitCode = normalizeExitCode(result.exitCode);
  } catch (error) {
    fail(name, error instanceof Error ? error.message : String(error));
  }
  if (exitCode !== 0) fail(name, "the output above is the failing command's output");
}

/** One `status` probe, cut off at `timeout` ms so a silent daemon cannot hold the wait past its limit. */
function daemonAnswers(timeout: number): boolean {
  try {
    return capture([BINARY, "status", "--json"], timeout).exitCode === 0;
  } catch {
    return false;
  }
}

// 1. The binary.
liveStep("cargo install", [
  "cargo",
  "install",
  "--locked",
  "--path",
  join(REPO_ROOT, "crates", "taskslash"),
]);

/** The environment without the variables that move the database, so `cores.json` lands beside the service's. */
function serviceEnv(): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(process.env)) {
    if (value !== undefined && key !== "TASKSLASH_DB" && key !== "XDG_STATE_HOME") env[key] = value;
  }
  return env;
}

// 1b. The efficiency core weight. A refusal (a busy machine, say) only warns.
{
  const measured = Bun.spawnSync([BINARY, "cores", "--measure"], {
    cwd: REPO_ROOT,
    env: serviceEnv(),
    stdin: "ignore",
    stdout: "inherit",
    stderr: "inherit",
  });
  if (measured.exitCode !== 0) {
    process.stderr.write(
      "install-service: warning: `taskslash cores --measure` did not store a weight; the daemon counts an efficiency core at 0.5 (rerun it on an idle machine, then restart the service)\n",
    );
  }
}

/** Steps 2 to 4 under systemd; returns how to read the service's log. */
function systemd(): () => string {
  // 2. The unit file.
  try {
    mkdirSync(UNIT_DIR, { recursive: true });
    copyFileSync(UNIT_SOURCE, join(UNIT_DIR, `${UNIT}.service`));
  } catch (error) {
    fail("copy unit", error instanceof Error ? error.message : String(error));
  }

  // 3. systemd reads the unit.
  step("systemctl daemon-reload", ["systemctl", "--user", "daemon-reload"]);

  // 4. Upgrade a running daemon, or start a new one.
  const active = capture(["systemctl", "--user", "is-active", UNIT]).output.trim() === "active";
  if (active) {
    step("systemctl restart", ["systemctl", "--user", "restart", UNIT]);
  } else {
    step("systemctl enable --now", ["systemctl", "--user", "enable", "--now", UNIT]);
  }
  return () => capture(["journalctl", "--user", "-u", UNIT, "--no-pager", "-n", "20"]).output;
}

/** Steps 2 to 4 under launchd; returns how to read the agent's log. */
function launchd(): () => string {
  const agents = join(homedir(), "Library", "LaunchAgents");
  const path = join(agents, `${LABEL}.plist`);
  const log = join(homedir(), "Library", "Logs", "taskslash.log");
  const domain = `gui/${process.getuid?.() ?? 0}`;

  // 2. The agent's plist.
  try {
    mkdirSync(agents, { recursive: true });
    mkdirSync(join(homedir(), "Library", "Logs"), { recursive: true });
    writeFileSync(path, plist(BINARY, log));
  } catch (error) {
    fail("write plist", error instanceof Error ? error.message : String(error));
  }

  // 3. An upgrade takes the loaded agent out first, so launchd reads the new plist.
  // bootout can return before the agent is gone, and a bootstrap then fails, so wait for it.
  const loaded = () => capture(["launchctl", "print", `${domain}/${LABEL}`]).exitCode === 0;
  if (loaded()) {
    step("launchctl bootout", ["launchctl", "bootout", `${domain}/${LABEL}`]);
    const gone = Date.now() + READY_TIMEOUT_MS;
    while (loaded()) {
      if (Date.now() > gone) fail("launchctl bootout", "the old agent is still loaded");
      Bun.sleepSync(200);
    }
  }

  // 4. Load the agent, which starts it (RunAtLoad).
  step("launchctl bootstrap", ["launchctl", "bootstrap", domain, path]);
  return () => capture(["tail", "-n", "20", log]).output;
}

const serviceLog = process.platform === "darwin" ? launchd() : systemd();

// 5. Wait for the daemon to answer.
const deadline = Date.now() + READY_TIMEOUT_MS;
for (;;) {
  const remaining = deadline - Date.now();
  if (remaining <= 0) {
    fail(`${UNIT} did not answer \`status\` within ${READY_TIMEOUT_MS / 1000} s`, serviceLog());
  }
  if (daemonAnswers(Math.min(READY_PROBE_MS, remaining))) break;
  Bun.sleepSync(Math.min(READY_POLL_MS, Math.max(0, deadline - Date.now())));
}

// `taskslash --version` prints "taskslash <version> (<commit>)", or "taskslash <version>" for a
// build outside git; everything after the first word is printed.
const version =
  step("taskslash --version", [BINARY, "--version"]).trim().split(/\s+/).slice(1).join(" ") ||
  "unknown";
process.stdout.write(`taskslash ${version} running\n`);
