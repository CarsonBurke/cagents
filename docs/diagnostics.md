# Private production diagnostics

When cagents crashes, won't start or doesn't save, run this on the computer
where it happened:

```sh
cagents diagnostics
```

It lists what cagents recorded about its last runs: whether each part started
and shut down cleanly, and the latest failure with its time. It works when the
daemon doesn't start. The records stay on your computer, and never hold
prompts, terminal output or account names. You can paste the report into an
[issue](https://github.com/CarsonBurke/cagents/issues); its second line names a
folder in your home, so take your user name out of it first. Add `--json` for
the full records.

## When an update cannot carry a session over

If a version on trial cannot reconnect a chat or terminal in time, the report
names the version, the local session ID, the provider when known, and the step
that failed. It distinguishes a refusal from a step still in progress at the
deadline. A helper that never answered may have no known provider. Look for
the three latest entries in the text report or `data.update_adoption_records`
in the JSON report. These describe past attempts, even when a later attempt
succeeded.

The daemon keeps only fixed error categories. Provider messages, account
identifiers and conversation contents stay out of the record. It makes a
bounded attempt to save up to 128 missing sessions per trial, giving
priority to the sessions it knows more about. They have their own `update-adoption` directory under diagnostics,
so older versions can still read their own logs. Use a version that supports
these records to inspect them after a rollback.

## How diagnostics are recorded

`cagents diagnostics` reads local, retained evidence without starting the daemon,
opening a session database, preparing a remote device, or routing to a staged
installation. `cagents diagnostics --json` returns the ordinary CLI envelope;
its `data.schema_version` is `1`. `--device` is rejected: run this command on the
device whose evidence you need.

The UI, daemon, and standalone ceditor write typed records to
`$XDG_STATE_HOME/cagents/diagnostics`, or `$HOME/.local/state/cagents/diagnostics`
when an absolute XDG state directory is not configured. The development identity
uses `cagents-development` instead of `cagents`. The application and diagnostics
directories must be owned by the effective user and have mode `0700`; files must
be owned regular files with mode `0600` and one hard link. Ancestor symlinks and
unsafe writable ancestors are refused. Directories are walked through retained
file descriptors, and records are appended through freshly validated descriptors.
Successful append acknowledges both file data and directory entries; newly
created private directory names are synchronized through their parent.

Ceditor records its own compiled package version, not the shared cagents library
version. Its `--help`, `--version`, and `--settings-path` commands create no
production recorder.

Each product retains five JSONL files, each at most 2 MiB, plus an empty stable
lock file. Cooperating windows and crash/restart loops share that product budget.
An oversized existing file, unsafe replacement, or failed rotation stops the sink;
it never appends beyond the cap. Failure is non-fatal and emits one fixed notice
to standard error and, when a UI is available, its notice history. Lock contention
waits at most 50 ms, skips the current event, and leaves the recorder available
for later attempts. The next successful append records a typed skipped-event
count; one fixed notice reports the gap. A run with a gap cannot claim a clean
shutdown even when a later exit succeeds. Existing raw
logs from older versions are preserved; they are not part of this new sink.

Records contain a schema version, product, process/run identity, timestamp,
compiled version, protocol number, and a closed event/category vocabulary.
They never accept terminal bytes, prompt text, arguments, environment values,
paths, URLs, raw error messages, panic payloads, or backtraces. Persistence evidence
includes classified failures and recovery, writer loss, and a final-flush record
with unsaved/refused counts and the clean-marker outcome. Settings failures whose
original API supplies only text are classified as `unknown` rather than parsing
that text. A successful process exit only earns `clean_shutdown: true` when its retained
persistence evidence is complete. A missing final-flush record leaves that
claim unknown; failed final persistence or settings makes it false. Inspect
`persistence`/`final_flush` for the classified outcome.

When storage refuses a write by construction (one that can only fail the same
way again, so the window sets it aside), a `storage_refused` record names what
was refused (`write`: workspace, pane, relaunched terminal, new conversation,
project or worktree), its card, project or worktree `id`, and the `check` it
broke. The check is static text: the template storage's own rule was written
with, each interpolated value shown as `…`, or a SQLite constraint kind with
its schema identifiers only, never a trigger message or `CHECK` expression. It
is at most 160 bytes without control characters, and a record with more is
invalid. A subject is recorded on its first refusal and again only when it is
refused for a different rule, so repeated edits of one refused pane do not
flood the ring. The human report lists the three newest distinct refusals, with
how often each was recorded, and counts the rest; like the failure line they
are historical, because the subject may have saved since. A reader older than
this event cannot parse these records and reports that product's evidence as
unreadable rather than guessing.

When the chat composer refuses Send or Enter, a `chat_send_refused` record
identifies the pane, its composer generation, and the reason. The human report
shows the most recent refusal. These records contain no draft text, attachment
paths, or account names. The window queues them for a writer that keeps a
separate bounded log under `diagnostics/chat-send`. JSON reports return its
recent records in `chat_send_records`. Disk writes stay off the UI thread, and
gaps in the chat log leave lifecycle and update evidence intact.

JSON reports contain up to 256 redacted recent records per product and a
`last_observed` summary for the most recently recorded run. Versions, protocol,
and health are **last observed**, not live sibling executable or process checks.
The human report also shows the latest retained typed failure with its time and
run, labelled historical because it may have recovered; it does not change the
last-observed run's health. The failure line is limited to the recent record
window. If a run's startup has fallen out of that bounded window, its clean
shutdown remains unknown even when its final persistence result is retained.
Missing, unsafe, malformed, or truncated evidence has unknown health. A fresh run
never inherits a previous run's clean shutdown or successful flush. When no final
flush was recorded, the command cannot claim whether unsaved writes survived. Abrupt termination, including a daemon
watchdog abort, may leave only startup/readiness evidence; its exact cause is
unknown rather than guessed from a missing exit record.

Raw debug output remains local and explicit. Use
`scripts/run-development --debug --log-file /var/tmp/cagents-ui.log`
or explicitly set `CAGENTS_LOCAL_DEBUG=1` when invoking a binary. This enables
foreground standard-error tracing and raw panic reports, each with a
backtrace, recovered panics included; set `RUST_BACKTRACE` to choose
otherwise, for example `RUST_BACKTRACE=0`. `RUST_LOG`
only chooses its filter and does not enable raw capture on its own. Raw debug
output can contain application data: its caller-selected file has caller-managed
retention and is never returned by `cagents diagnostics`. No support upload or
network telemetry is performed.

`cagents diagnostics` reports transcript database counts and bytes for the
per-user disk cache and the runtime directory. The byte totals include SQLite
sidecar files. Runtime usage can reveal a fallback when the disk cache cannot
be opened. The two locations are scanned independently. An absent directory
reports zero. An unknown path or failed scan reports unavailable for that
location, represented by `null` under `transcript_databases.disk` or
`transcript_databases.runtime` in JSON.

The legacy JSON field `transcript_caches` totals chat cache directories and
their direct regular files across both locations, including separate actor
journal directories. It is `null` if either location is unavailable. The
scans include orphaned caches, skip symlink entries, and never contact the
daemon, open a database, or reclaim files.
