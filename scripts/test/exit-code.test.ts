import { expect, test } from "vitest";
import { normalizeExitCode } from "../exit-code.ts";

test.each([
  [null, 1],
  [0, 0],
  [2, 2],
  [143, 143],
])("normalizes subprocess exit code %s to %d", (exitCode, expected) => {
  expect(normalizeExitCode(exitCode)).toBe(expected);
});
