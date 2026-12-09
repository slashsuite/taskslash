import { expect, test } from "vitest";
import { LABEL, plist } from "../launchd.ts";

test("the agent runs the daemon, again after a failure, and logs both streams to one file", () => {
  const text = plist("/Users/a&b/.cargo/bin/taskslash", "/Users/a&b/Library/Logs/taskslash.log");
  expect(LABEL).toBe("taskslash");
  expect(text).toContain("<key>Label</key>\n  <string>taskslash</string>");
  expect(text).toContain(
    "<array>\n    <string>/Users/a&amp;b/.cargo/bin/taskslash</string>\n    <string>daemon</string>\n  </array>",
  );
  expect(text).toContain("<key>SuccessfulExit</key>\n    <false/>");
  expect(text).toContain(
    "<key>StandardOutPath</key>\n  <string>/Users/a&amp;b/Library/Logs/taskslash.log</string>",
  );
  expect(text).toContain(
    "<key>StandardErrorPath</key>\n  <string>/Users/a&amp;b/Library/Logs/taskslash.log</string>",
  );
});
