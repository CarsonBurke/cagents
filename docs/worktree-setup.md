# Worktree setup

A new worktree holds only what Git tracks, so files such as `.env` and installed
dependencies are missing from it. Put `.cagents/worktree.toml` in the project's
main checkout to have cagents copy files into each new worktree and run
commands there:

```toml
copy = [".env", ".env.*", "config/**/*.pem"]
setup = ["pnpm install", "pnpm build"]
```

The new worktree dialog then shows a **Worktree setup** section with what it will
copy and run. Choose **Trust commands** once you have read them; they run in a
terminal in the new worktree. Until you do, only the files are copied. **Skip
setup** leaves both out for that worktree.

If the file can't be used, the worktree is created without it, and a notice says
what is wrong with it.

A worktree made from a phone, or created or recreated in a device's window by a
form without that section, gets the files but not the commands. Run them there
with `cagents work setup run`.

The Worktrees pane shows how it went on the worktree's row while that terminal is
open. Choose it to go to the terminal.

- **Setting up**: the commands are running, or about to.
- **Setup finished**: all of them succeeded.
- **Setup failed**: one of them failed, and those after it didn't run.
- **Setup didn't start**: the terminal couldn't start, so none of them ran.
- **Setup was interrupted**: the terminal was lost before they finished, such as
  when the computer restarted.

To run them after any of the last three, open a terminal in the worktree and
enter `cagents work setup run .`

They run there once. Right before they do, cagents reads the setup file and its
trust in the main checkout again. If either changed, or can't be read, nothing
runs, and the pane says why. If the background service restarts before they
start, they don't run either. To run them then, or again after they ended, choose
**Open new terminal** in that pane and enter `cagents work setup run .`

## CLI commands

Inspect, trust, and prepare a worktree's setup from the command line (add
`--json` for structured output):

```sh
cagents work setup init                           # generate starter .cagents/worktree.toml from repo stack
cagents work setup init --dry-run                 # preview generated .cagents/worktree.toml without writing
cagents work setup show                           # inspect plan, SHA-256 fingerprint, and trust
cagents work setup trust --fingerprint SHA256     # approve exact setup commands for this clone
cagents work setup untrust                        # revoke recorded setup trust for this clone
cagents work setup prepare .worktrees/my-feature  # copy approved files and print the setup command
cagents work setup run .worktrees/my-feature      # copy approved files and run trusted setup commands
cagents work setup prepare .worktrees/my-feature --skip
```

- `cagents work setup init` inspects the repository's main checkout (dotenv
  files, `mise.toml`, Node/pnpm/yarn/bun lockfiles, `uv.lock`) and writes a
  commented starter `.cagents/worktree.toml`. Pass `--dry-run` to preview or
  `--force` to overwrite an existing file.
- `cagents work setup show` reads `.cagents/worktree.toml` from the repository's
  main checkout (whether run from the main checkout or a worktree).
- `cagents work setup trust` writes the approved SHA-256 fingerprint to local
  Git config (`cagents.worktreeSetupTrust`). Pass `--fingerprint` from `show` to
  guard against edits between review and approval. An agent with **Full
  approvals** on this computer can approve too, and the background service's log
  says which agent did. Other agents are refused.
- `cagents work setup untrust` removes `cagents.worktreeSetupTrust` from local
  Git config so future setup runs require explicit re-approval. The same agents
  may do it.
- `cagents work setup prepare <WORKTREE>` copies approved untracked files safely
  with permission and ACL preservation and outputs the prepared shell recipe
  without running repository commands implicitly. Without trust it copies the
  files and leaves the recipe out.
- `cagents work setup run <WORKTREE>` requires trust, performs the same copy and
  executes the prepared setup commands inside `<WORKTREE>` with inherited Git
  override variables cleared, keeping the worktree and completed copies intact
  if a command fails. What the commands print appears as they run; `--json`
  returns it at the end instead.

If you made a worktree in the app without trusting its setup commands, open a
terminal in that worktree to run them:

```sh
cagents work setup show    # read the commands
cagents work setup trust   # trust them for this project
cagents work setup run .   # run them in this worktree
```

An agent that makes a worktree with `git worktree add` runs its setup the same
way, with `cagents work setup run PATH`. The commands then run in the agent's own
shell, within what that agent may do.

## What setup copies and runs

`setup` also accepts one string. Each entry is a shell command; entries run in
order and stop after the first failure in the returned shell recipe.

The first command launch requires explicit trust for the project. Trust is saved
in this clone's local Git configuration and applies to the exact contents of the
setup file. Editing the file requires reviewing it again. A file cannot grant
trust to itself. Copying files does not require trust.

Copies come from the main checkout, preserve ordinary permission bits, and
never overwrite tracked files (even deleted tracked files), existing untracked
files, or symbolic links. Sources missing from a pattern are reported and do not
fail creation. If setup fails or is cancelled, the worktree and the files already
copied stay. Patterns must stay within the checkout and cannot select `.git`.
Directory traversal and copies refuse symbolic links and do not cross into nested
Git checkouts, including other managed worktrees or the destination itself. Glob patterns support
`*`, `?`, character classes and recursive `**` directory components.

## Managed directory

Local and device creation default to `.worktrees/` beneath the checkout. An
explicit `managed_worktree_directory` setting keeps its configured location.
Before creating inside the main checkout, cagents adds an anchored rule to
the clone's common `info/exclude`, using Git's lock-and-rename convention. It
keeps existing rules and skips the write when Git already ignores the directory
or the managed location is outside the main checkout. Tracked `.gitignore`
is unchanged.

A destination override excludes only that exact checkout, so other files in a
shared parent remain visible. If a higher-priority `.gitignore` rule explicitly
keeps the destination visible, creation stops and asks you to adjust that rule.

Existing registered worktrees under the old `worktrees/` directory stay in
place. The next worktree creation excludes that legacy directory too; changing
the default does not move or delete existing worktrees.

## How copies and setup are carried out

Copy output stays in an unnamed Linux file until publication from its retained
descriptor. Filesystems must support `O_TMPFILE` and linking that inode through
`/proc/self/fd`; unsupported operations fail explicitly, without a named temporary
fallback. The anonymous inode is created in the retained checkout before any
missing copy directories are created. A copy cannot cross to a different
filesystem mounted beneath that checkout. Failures can leave newly created
directories or earlier completed copies; preparation is not one atomic operation.

The preparation API accepts a per-creation Skip choice, which bypasses both
copies and commands.
A failed or cancelled preparation keeps the created worktree and any completed copies for inspection; it never automatically
deletes work. Callers expose progress, errors and terminal cancellation.

Preparation bounds config files to 64 KiB, configurations to 128 copy patterns
and 32 commands, scans to 100,000 directory entries, copies to 10,000 files and
individual files to 64 MiB. Exceeding a limit reports an error and keeps the
checkout. Existing production/development sessions are unaffected by setup.

Creation requests can retain `WorktreeSetupIntent`: the reviewed plan, primary
checkout, Skip choice, setup run identity, and completed-copy checkpoint. Legacy
requests default to no intent. This metadata never authorizes automatic shell
replay after restart or an uncertain creation result.

The window asks the daemon to reserve the setup terminal's ID, then saves its
pane. The daemon starts a setup recipe only from that saved pane, under an ID it
reserved and nothing has used, and only while the recipe is exactly what the
main checkout's trusted file gives for that worktree. It spends the ID before the
process starts. A restarted daemon knows no earlier reservations, so it refuses
every saved setup recipe. In a device window, that daemon is the device's.

`RepositoryService::update_worktree_setup_intent` changes only a settled Created
journal. Callers supply the exact prior intent and the updated intent; both this
expectation and a whole-payload compare-and-swap must match. A stale callback
cannot overwrite a newer resumed run. This method performs no Git, filesystem or
shell effects; callers still verify configuration/trust before explicit setup.

Copies preserve source access ACLs as well as mode bits and remove inherited
access ACLs when the source has none. An ACL-copy error prevents publication of
the temporary copy; the created worktree is retained for inspection.

`worktree_setup_creation` reads one settled creation through the same identity
checks without reconciling or rewriting it. It returns no row when absent and
an error for invalid evidence; resume callers verify the current checkout too.

The copy restores the source group and replaces inherited ACL identities while
its file is still unnamed, before applying source mode bits. This
also avoids granting a setgid destination's different group access to secrets.
If the source group cannot be preserved, setup stops and keeps the worktree.

Glob traversal is bounded to 64 directory levels as well as the existing entry
and copy limits. A deeper selection fails setup before copying files; the new
checkout remains available.
