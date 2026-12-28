cagents is an Agent Development Environment: people run and follow many coding agents in it. Judge a change by whether the person using the app can do their task better.

`docs/development.md` is the reference and is very long, so search it for the heading you need. `mise tasks` lists the commands. In a new worktree of this repository, run `mise trust`.

## Landing

- Work in a worktree and a PR against `main`; prefer small ones. PRs have no CI: only `main` is compiled and tested, after landing.
- Once the PR is open, and after each push, run `scripts/land-pr NUMBER -R CarsonBurke/cagents --dry-run`. It takes seconds, works on a draft and names everything that would stop the landing. Fix what your branch causes before asking for a review; a hold or a failing `main` only delays the landing.
- An independent reviewer then reads the exact final head as the compiler would, and for UI judges the experience too. Then land it with `scripts/land-pr NUMBER -R CarsonBurke/cagents --expect-head SHA`.
- Compile and test narrowly before landing when a mistake would be costly: data migrations, anything that deletes or rewrites a person's data, permissions and security, shutdown and update.
- Afterwards, check your change on `main` and fix what it broke before other work. Open "sentinel" issues list what is already failing.
- Old and new versions run side by side during an update. Test changes to shared records or messages against what released versions write and read.

## Shared machines and accounts

- Rust builds on `fw16` through the mise tasks or `scripts/cargo-gate`, never plain `cargo`. Check only the lane you changed: `check:cli`, `check:host` or `check:ui`. Never combine the `ui` and `host` features in one build.
- The user and other agents share this computer, `fw16` and one GitHub quota. Never generate load: no busy loops, stress tools or extra parallel copies of a build or test. For a flaky test, read the race instead. Read PR state with `scripts/gh-pr-status` rather than polling.
- Run the app on `fw16` with `mise run dev -- --instance NAME`, adding `--fresh-daemon` after daemon or protocol changes.
- Test with fixtures, and fix them when they fall short. They must never write to the real `~/.claude` or `~/.codex`. If only a live agent will do, use the cheapest model.

## Changes people see

Read `docs/design.md` first. Exercise the whole flow in the native app, and put before and after screenshots in the PR (`scripts/native-evidence`, then `scripts/pr-screenshots publish`). From a cagents session, give `native-evidence` `--remote fw16`; never unset, strip or forward `CAGENTS_AGENT_AUTHORITY` to get past a refusal.
