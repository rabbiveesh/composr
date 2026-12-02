# composr

## Implementing: the goal is good software, not just the task at hand

A bug report or task is a symptom. Fix the underlying problem everywhere it lives, not only the one path the report happened to hit.

- After finding the cause, look for every other code path with the same flaw and fix them in the same change. In this repo that especially means:
  - `install` and `dump-autoload` must produce the same autoloader for the same `vendor/`. Both go through `dump::write_autoload`; don't fork that logic again.
  - The incremental (classmap-only) path and the full bootstrap path must agree; anything that can make the bootstrap stale has to trigger a regeneration.
  - The `git-hook` path is `install --no-scripts`; check that fixes reach it.
- Don't knowingly leave residual bugs, inconsistencies between commands, or regressions your change introduces, and then list them as "out of scope". If it's part of the same problem, fix it now.
- Treat oddities you notice while verifying (smoke tests, unexpected counts in output) as findings to chase down.
- Reproduce a bug in a test first (`tests/` integration tests drive `install::run` / `dump::dump` against temp projects with `path` packages, no network), then fix.
- Run `cargo test` and `cargo build --no-default-features` (the lean library build) before pushing.

## Bug reports from private projects

Reports often come from users' private codebases. Never put anything identifying them in this repo — not in code, tests, fixtures, comments, commit messages, or PR text: no company, project, branch, or ticket names, and no package lists that would fingerprint their app. Reproduce with generic fixtures (`acme/app`, `acme/gone`).
