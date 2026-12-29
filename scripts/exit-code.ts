/** Treat a subprocess that did not report an exit code as a failure. */
export function normalizeExitCode(exitCode: number | null): number {
  return exitCode ?? 1;
}
