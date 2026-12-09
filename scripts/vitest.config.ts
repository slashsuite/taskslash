import { defineConfig } from "vitest/config";

// Runs under the Bun runtime (`bun --bun vitest`): the tests use Bun APIs. The pool is `threads`,
// not vitest's default `forks`, because Bun's child_process has no `channel.unref`.
export default defineConfig({
  test: {
    pool: "threads",
    environment: "node",
    include: ["test/**/*.test.ts"],
    globalSetup: ["./test-tmp-scope.ts"],
  },
});
