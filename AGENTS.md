# TaskSlash

## The gate

Run [gate.json](gate.json) in order from the worktree root with its specified environment. Keep its steps in sync with the hosted [CI gate](.github/workflows/ci.yml). Fix failures without disabling checks.

- Install the pinned Rust toolchain with `rustup toolchain install`. The gate runs locked Clippy, tests and builds, plus `cargo fmt --check`. Run the separate Rust dependency check with `cargo deny --locked check` against [deny.toml](deny.toml).
- Keep a systemd user session and `TASKSLASH_REQUIRE_SCOPE=1` for Linux CI tests. Tests assert the launch path, using plain children when a local user session is unavailable.
- Check npm advisories locally with `bun run audit`. The separate [audit workflow](.github/workflows/audit.yml) runs daily and on manual dispatch on main without blocking PRs.

## Working rules

- Keep Moon on system tools with `pipeline.installDependencies: false` and no `.moon/toolchains.yml`.
- Declare dependencies in each importing package. Put dependencies shared by two or more packages in the root Bun catalog and use `catalog:` in each package.
- Fix Knip findings without adding ignores. Reserve `ignoreDependencies` for command-only tools that are never imported.
- Inherit workspace Rust lints. Use scoped `#[expect(..., reason = "...")]` for exceptions.
- Exclude generated files from formatting. Use [scripts/test-tmp-scope.ts](scripts/test-tmp-scope.ts) as Vitest and Playwright global setup and put scratch files under `$TMPDIR`.
- Do not use em or en dashes. Link each TODO to an issue with `TODO(#123)`.

## Landing

- Land through pull requests. Never push to `main`. Run the gate and rebase on `origin/main` before pushing.
- Stage by path or with `git add -A`. Never use `git commit -am`. Use `<type>(<scope>): <subject>` for the Conventional Commit subject kept by the squash. Types are `feat`, `fix`, `docs`, `chore`, `refactor`, `test`, `perf`, `build`, `ci`, `style` and `revert`.
- Omit AI attribution and `Co-Authored-By` trailers from commits and PRs.
- For behaviour, platform or licence changes, update [FACTS.md](FACTS.md) in the same PR with the checked commit and date.

## Invariants

1. `taskslash` exits 0 on success, 1 on non-usage failure and 2 on usage error. `taskslash run` returns the child exit code, 128 plus the terminating signal, or 127 if the child cannot start. It returns its own 1 only if it never ran the command, or 75 if `--no-wait` or `--timeout` gave up before the command ran.
2. TypeScript writes through `process.stdout` and `process.stderr`. The `console` ban exempts `scripts/`.
3. Read secrets from the environment, never from the tree.
