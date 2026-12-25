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

The Worktrees pane shows how it went on the worktree's row while that terminal is
open: **Setting up**, **Setup finished** or **Setup failed**. Choose it to go to
the terminal.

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
  guard against edits between review and approval. Hosted agent sessions are
  refused so an agent cannot grant trust on your behalf.
- `cagents work setup untrust` removes `cagents.worktreeSetupTrust` from local
  Git config so future setup runs require explicit re-approval. Hosted agent
  sessions are refused.
- `cagents work setup prepare <WORKTREE>` copies approved untracked files safely
  with permission and ACL preservation and outputs the prepared shell recipe
  without running repository commands implicitly. Without trust it copies the
  files and leaves the recipe out.
- `cagents work setup run <WORKTREE>` requires trust, performs the same copy and
  executes the prepared setup commands inside `<WORKTREE>` with inherited Git
  override variables cleared, keeping the worktree and completed copies intact
  if a command fails.

If you made a worktree in the app without trusting its setup commands, open a
terminal in that worktree to run them:

```sh
cagents work setup show    # read the commands
cagents work setup trust   # trust them for this project
cagents work setup run .   # run them in this worktree
```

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

If a worktree was created and its setup never began, because Cagents closed first
or couldn't confirm the creation, the next start says in Notices that it may not
have been set up and offers **Run setup**. The offer is for the folder that the
creation made, not for a later one at the same path; where the filesystem
doesn't record when a folder was made, there is none. Cagents never runs setup by
itself, commands still need trust, and dismissing the notice is remembered. A
worktree that was deleted since, or a pull request checkout that changed since it
was reviewed, is not set up, here or on a device; the window says why. This is
checked before copying and again before the commands are handed over. If you go on
to something else while the files are copied, the commands wait in Notices behind
**Run setup**, which checks all of it again first. A device hands the commands out
only once, so there the notice has **Open worktree** and says to enter
`cagents work setup run .` in it. When setup
is refused or its copying fails, the notice also gives the
`cagents work setup prepare` command for that worktree, to do it yourself.

Creation requests retain `WorktreeSetupIntent`: the reviewed plan, primary
checkout, Skip choice, and whether the setup was handled, which is to say handed
over or declined. Requests recorded by earlier versions carry no such mark and
are never offered. `mark_worktree_setup_handled` sets it on a settled Created
journal with a whole-payload compare-and-swap, and performs no Git, filesystem or
shell effects. This metadata never authorizes automatic shell replay after a
restart or an uncertain creation result.

Copies preserve source access ACLs as well as mode bits and remove inherited
access ACLs when the source has none. An ACL-copy error prevents publication of
the temporary copy; the created worktree is retained for inspection.

`recorded_worktree_creation` reads one creation without reconciling or rewriting
it, for a caller about to open its checkout. It returns no row when absent, an
error for invalid evidence, and an unknown outcome for a pull request checkout
that no longer matches its reviewed source or commit. `rehydrate_worktree_operations`
reports settled rows as recorded, without that check.

The copy restores the source group and replaces inherited ACL identities while
its file is still unnamed, before applying source mode bits. This
also avoids granting a setgid destination's different group access to secrets.
If the source group cannot be preserved, setup stops and keeps the worktree.

Glob traversal is bounded to 64 directory levels as well as the existing entry
and copy limits. A deeper selection fails setup before copying files; the new
checkout remains available.
