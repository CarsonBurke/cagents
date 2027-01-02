# Workspace persistence

This document describes who owns durable workspace state, how it is stored and
changed, and the staged plan that moves the current design to that target. It
is the reference for changes to `crates/cagents-window-store`,
`crates/cagents-host/src/host/model/` and the runtime directory's receipts and caches.

Status: design accepted for staged implementation. Each stage below names what
has landed; until a stage lands, the "Current design" section describes the
behavior you will find in the code.

## Current design and its failures

Measurements are from one long-lived installation (read-only), which is the
shape this design must stay fast for: 18 projects, 76 channels, 1856 view
scopes, 1769 saved cards in the primary window store and 1709 in a second one.

### Two authorities for one fact

Pane membership has two writers:

- The daemon's `workspace-model.sqlite3` holds `shared_views`, one row per
  scope with the whole ordered pane list (`panes`) and its tombstone set
  (`retired`) as JSON text.
- Every window keeps a full private copy of the workspace in its own
  `sessions.sqlite3` (`primary` at the data root, others under
  `windows/<slot>/`). A new window is seeded by `VACUUM INTO` from another
  window's store (`SessionRuntime::initialize_window`), then saves
  independently. A reused slot restores the old copy, never a fresh one.
  Text typed outside chats and not sent (`unsent_text`) stays out of the
  copy, and a stale device window's store that holds any is kept. Messages
  waiting in a chat for its next turn or an update (`chat_update_held`,
  `chat_reader_held`) stay out too, so only the window they were written in
  sends them.

Beside each window's `sessions.sqlite3` is a `carried.sqlite3`, with what the
window's next process must show again whatever ends this one: an update, a crash
or a kill. The window's store takes a whole snapshot, a second or so after a
change; this file takes single values and has them within a tenth of a second.
A power cut can still take the last second of what was typed or opened, and the
last half minute of how things stood on screen: what was scrolled where,
unfolded or searched for, and what had the keyboard.
Each is JSON under a key (the window or a pane) and a facet (such as what is
typed outside the chats). Each save of the window's store says, in the same
commit, which of these changes it has, apart from those that can be half a
minute late. So a value counts as missed once a version that doesn't keep the
file, or the facet, has saved the window: then what the store has wins. Text
that was never saved and gives way to other text this way stays in the file for
30 days. The rules for adding a facet are at the top of
`crates/cagents-window-store/src/persistence/carried.rs`.

What is too large for a value is a file in `carried/` beside it, named after its
SHA-256, that the value names. That is where a picture pasted for a chat on
another computer is until that computer has it. A file goes once no value names
it.

The window's `cards` table carries the same descriptor the daemon's pane
carries (`shared_kind` strips only browser scroll and the repository project),
plus local presentation. Each window reconciles its copy against the daemon
model and publishes diffs back. When the two disagree, for example a close that
reached one window store but not the daemon, or a pane that is in a window
store but in no daemon view, each window keeps its own answer. Issue #2429 is
this: two panes stay open in three window stores while one of them is in no
shared view at all, so navigation cannot reach it and the close cannot stick.

### The working set is the whole history

Closing a card sets `existence = Closed` in place. Nothing removes it, so the
live `WorkspaceState.cards` holds every card the window ever opened: 1769 cards,
about 95% of them tombstones. Every consequence is proportional to history, not
to what is open:

- Every flush (250 ms debounce, 1 s cap) serializes and hashes every card,
  deserializes the stored `chat::Session` of every chat card before the hash
  check, and issues an extra query per closed terminal.
- Every flush rewrites 15 navigation metadata blobs unconditionally (about
  80 KB: `card_scopes`, `pending_chat_admissions`, `threads`, drafts, ...),
  several of them keyed by every card ever opened.
- Startup reads every card with one query per card.
- `saved_conversations` and `read_navigable_session_ids` scan and parse every
  chat row.

### Whole-document writes in the daemon

A view edit reads the scope's whole pane list, applies the change in memory and
rewrites the whole JSON document. Checking that a hosted resource has one pane
(`resource_owner`) parses every view. After each edit the daemon rebuilds the
full model with one query and one JSON parse per scope (`views::all`), and
every other window answers the pushed edit by reading that full model again.

### No lifecycle

- `shared_view_edits` keeps one row per accepted operation forever: 45,970
  rows, 11 MB of a 32 MB store, 36,608 for one scope.
- 1812 of 1856 views are empty; most belong to worktrees that no longer exist.
- `View.retired` only grows.
- Closed cards are never pruned from window stores.

### Runtime directory leaks (tmpfs, RAM-backed)

- Chat helpers publish a `.final` receipt with the full final
  transcript snapshot (up to 34 MiB) and a small `.retired` receipt. Nothing
  removes either: `final_snapshot::remove` has no caller. 106 pairs held 58 MB.
- A transcript cache directory with an actor journal is reclaimable only after
  its helper writes a drained marker on retirement. A helper that is killed,
  crashes or is abandoned never does, and the journal is never reopened by any
  code. The cache sweep runs only at daemon start. 25 such directories held
  145 MB, the oldest six days old (#1064).

### Provider history is re-indexed on every open

Opening, restoring or reading a Claude conversation indexes the whole provider
JSONL from byte 0 (`claude.rs` `History::index`). Files in use reach 60 MB;
the index lives only as long as one actor.

### Duplicated chat descriptors

One `chat::Session` is stored in each window store's `cards`, in the daemon's
pane JSON, in `pending_chat_admissions`, and in `.final` receipts.

## Ownership

| State | Owner | Shared by windows | Store |
| --- | --- | --- | --- |
| Projects, channels, navigation order | daemon | yes | `workspace-model.sqlite3` |
| Pane membership, order, width, titles, worktree filing, descriptor | daemon | yes | `workspace-model.sqlite3` |
| Closed-pane history (resume, reopen, identity fences) | daemon | yes | `workspace-model.sqlite3` |
| Chat drafts and draft attachments | daemon | yes | `workspace-model.sqlite3` |
| Feedback on candidates, comments to the agents of pull requests that didn’t surely arrive, which chats such comments started, what was typed for saved commands and commit messages, until sent (`unsent_text`) | window | no | window store |
| Filed candidates, comments on the Work board's items, and when the person last looked at them | daemon | yes | `candidates.sqlite3` |
| What every conversation used: counts by quarter of an hour, model, directory and account | daemon | yes | `usage.sqlite3` |
| What was said in every conversation the providers keep, for searching | daemon | yes | `messages.sqlite3`, in the cache directory |
| What each provider last listed as its commands and skills, by account and folder, for new chats to offer | daemon, or the retained actor a chat runs in | yes | `chat-commands/`, in the cache directory |
| Which chats are at work, what stopped ones left unfinished, whose last turn failed, and which of those the person marked as done | daemon | yes | `chats.sqlite3` |
| Which permission mode somebody picked for each conversation | daemon | yes | `chats.sqlite3` |
| What each agent was last asked and how it last ended, a line each, with the times, until the chat is ended or 180 days pass | daemon | yes | `chats.sqlite3` |
| Active channel/worktree, focused pane, per-worktree focus | window | no | window store |
| Window layout (`window_view_v1`), workspace history | window | no | window store |
| Per-pane presentation: browser scroll, editor caret and file, residency | window | no | window store |
| Utility panes (settings, accounts, automations, work), anchored before a shared pane | window | no | window store |
| Pending creations and admissions (`pending_terminal_creations`, `pending_chat_admissions`) | window until the daemon accepts them | no | window store, removed on acceptance |
| Retained chat copies (`local_only_cards`) | window | no | window store |
| Worktree operations journal (`pending_operations`) | window host | no | window store |
| Review cache | window host | no | review cache store |
| Retained actor proof, queues, journals, and bounded child diagnostic caches | runtime | n/a | `$XDG_RUNTIME_DIR/cagents` |
| Linux retained actor final snapshots | cache, boot-scoped | n/a | `${XDG_CACHE_HOME:-$HOME/.cache}/cagents/retained-final-snapshots/` |
| Live transcript databases and inline images | chat Store | n/a | `transcript-caches/` in the instance's per-user cache directory |
| What a Claude transcript omits: confirmed stops, calls the permission check blocked | chat adapter | n/a | local data directory, `claude-stop-markers/` and `claude-blocked-calls/` by session |
| Which commands the person stopped, which Codex records as failed | chat adapter | n/a | local data directory, `codex-stopped-commands/` by thread |

Rules:

- A fact has exactly one durable writer. A window never persists a copy of
  daemon-owned state; it holds the last model it received in memory and asks
  for it again after a restart.
- A window's store is small and private to its slot. It is created empty, never
  copied from another window, and only ever describes that window.
- Drafts move to the daemon because a chat pane is shared: two windows showing
  one conversation must not keep two drafts that each overwrite the other.
- Utility panes stay per window because they have no shared resource. They
  sit in a shared order, so each stores the shared pane it precedes rather than
  an index.
- `card_scopes` (which worktree a pane is filed under) is shared state today
  stored per window; it becomes the pane's `filing` column.

## What was said

`messages.sqlite3`, in the cache directory, holds the text of every message in
the transcripts Resume lists, and which conversation it is from. Tool calls,
tool output, thinking and subagents' messages are left out, which leaves about
a hundredth of the transcripts.

- It is a cache. A file of another version, or a damaged one, is made again
  from the transcripts.
- What was said in a deleted transcript is wiped from the file at the next look.
  One only counts as deleted while the nearest folder left of its path is on the
  file system it was on, so a disk that isn't mounted loses nothing.
- The daemon's `cagents-messages` thread is its only writer. It runs only once
  a window or a phone asks (`Request::Messages`, `Request::Search`), at idle
  priority, the latest conversations first, in steps of about 16 MiB, and ends
  when nothing is left to read. The place reached is saved with the messages
  before it, so later reads take only what was added. A transcript that was
  replaced, or written to without growing, is read again from its start.
- A search looks through every message rather than keeping an index of words,
  so any part of a word is found, as in the rest of the picker. It answers
  with what has been read so far, and says how far that is. One search runs at a
  time, for at most five seconds, and says when that wasn't enough.

## What conversations used

`usage.sqlite3`, in the data directory, holds counts read from the records each
provider keeps: tokens, responses, model, directory, time, account and
conversation ID. It never holds a prompt, a reply or a title. It is not a
cache: Claude Code deletes its records after about a month, and what was
counted from them can't be read again.

- The daemon's `cagents-usage` thread is its only writer. It runs at idle
  priority, first a minute after the daemon started, in steps of at most 4 MiB
  with a rest four times as long after each.
- What it read is held in memory and saved once a minute while more waits, and
  at once when nothing does or when a turn that ended has been read. Each
  response is known by a hash and changes a page of its own, unless many are
  saved together: saving after every step wrote 24 GB for a file of 71 MB.
- The place reached in a record is saved in one transaction with what was
  counted up to it. A restart goes on from there, reading at most the last
  minute's again, and later reads take only what was added. A record that was
  rewritten is read again from its start, which counts nothing twice: each
  response's ID is remembered.
- The report reads this file alone, never the providers' records.
- Deleting a chat, a worktree or a project keeps its counts, because the use
  was real and still counts against an account's limits. Its title goes with
  the chat, and its project is then named by its folder.
- A later version's file is left alone: an older daemon neither reads nor
  writes it.

## Daemon schema

All tables are `STRICT`. Integer surrogate keys replace the serde-JSON scope
key that was schema 22's primary key. Schema 23 (stage 3) ships `view_scopes`,
`view_revision_clock`, `panes`, `retired_panes` and `view_operations`;
`closed_panes`, `drafts` and `draft_attachments` arrive with stage 5, which
moves that history into the daemon.

```sql
CREATE TABLE view_scopes(
  id INTEGER PRIMARY KEY,
  channel TEXT UNIQUE REFERENCES channels(id) ON DELETE CASCADE,
  repository TEXT REFERENCES projects(repository) ON DELETE CASCADE,
  worktree TEXT,
  revision INTEGER NOT NULL CHECK(revision >= 0),
  UNIQUE(repository, worktree),
  CHECK((channel IS NULL) = (repository IS NOT NULL)),
  CHECK((repository IS NULL) = (worktree IS NULL))
) STRICT;

CREATE TABLE view_revision_clock(          -- one row: the last revision issued
  id INTEGER PRIMARY KEY CHECK(id = 1),
  last INTEGER NOT NULL CHECK(last >= 0)
) STRICT;

CREATE TABLE panes(
  id TEXT PRIMARY KEY,                       -- CardId
  scope INTEGER NOT NULL REFERENCES view_scopes(id) ON DELETE CASCADE,
  position INTEGER NOT NULL,                 -- sparse order key
  title TEXT NOT NULL,
  user_title TEXT,
  width_fraction REAL NOT NULL CHECK(width_fraction > 0),
  pending_terminal_start INTEGER NOT NULL CHECK(pending_terminal_start IN (0,1)),
  filing TEXT,                               -- Pane.scope: worktree the pane is filed under
  kind TEXT NOT NULL CHECK(kind IN ('terminal','chat','browser','pull_requests','repository')),
  resource TEXT,                             -- hosted terminal/chat/browser id
  provider TEXT,                             -- chat panes
  provider_session TEXT,                     -- chat panes, once known
  descriptor_format INTEGER NOT NULL,
  descriptor TEXT NOT NULL,
  UNIQUE(kind, resource)
) STRICT;
CREATE INDEX panes_by_scope ON panes(scope, position, id);

CREATE TABLE retired_panes(
  scope INTEGER NOT NULL REFERENCES view_scopes(id) ON DELETE CASCADE,
  pane TEXT NOT NULL,
  ordinal INTEGER NOT NULL,                  -- retirement order within the scope
  retired_at_unix_ms INTEGER NOT NULL,
  PRIMARY KEY(scope, pane)
) STRICT, WITHOUT ROWID;

CREATE TABLE view_operations(
  operation TEXT PRIMARY KEY,
  scope INTEGER NOT NULL REFERENCES view_scopes(id) ON DELETE CASCADE,
  applied_at_unix_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX view_operations_by_age ON view_operations(applied_at_unix_ms);

CREATE TABLE closed_panes(
  id TEXT PRIMARY KEY,
  channel TEXT, repository TEXT, worktree TEXT,   -- last scope, not a FK
  kind TEXT NOT NULL,
  resource TEXT,
  provider TEXT,
  provider_session TEXT,
  title TEXT NOT NULL,
  user_title TEXT,
  working_directory TEXT,
  closed_at_unix_ms INTEGER NOT NULL,
  reason TEXT NOT NULL,
  descriptor_format INTEGER,                 -- NULL when only the identity is known
  descriptor TEXT
) STRICT;
CREATE INDEX closed_panes_recent ON closed_panes(closed_at_unix_ms DESC);
CREATE INDEX closed_panes_by_session ON closed_panes(provider, provider_session);
CREATE INDEX closed_panes_by_resource ON closed_panes(resource);

CREATE TABLE drafts(
  pane TEXT PRIMARY KEY REFERENCES panes(id) ON DELETE CASCADE,
  text TEXT NOT NULL,
  revision INTEGER NOT NULL,
  updated_at_unix_ms INTEGER NOT NULL
) STRICT;
CREATE TABLE draft_attachments(
  pane TEXT NOT NULL REFERENCES drafts(pane) ON DELETE CASCADE,
  ordinal INTEGER NOT NULL,
  kind TEXT NOT NULL,
  path TEXT,
  asset TEXT,                                -- managed image identity
  media_type TEXT,
  PRIMARY KEY(pane, ordinal)
) STRICT, WITHOUT ROWID;
```

`shared_view_panes` (the ownership index) disappears: `panes.id` is the
primary key and `(kind, resource)` is unique, so "one scope per pane" and "one
pane per hosted resource of a kind" are constraints instead of a separate index
kept in step by hand. The constraint matches `same_resource`, which compares
resources only within one kind (chat and terminal ids share a type). A draft
belongs to its pane and goes with it; closing a pane with a draft keeps the
draft text in its `closed_panes` row's descriptor, as reopening does today. `shared_view_terminal_sources` and `shared_terminal_retention_pins` keep their
columns and reference `panes`. Schema 27 removes all five `channel_work`
tables, including the placement epochs and clock.

### What is a column and what is a descriptor

Everything that is keyed, joined, filtered, ordered, constrained or edited
independently is a column: pane identity, scope, order, width, titles, kind,
the hosted resource, the provider and provider session, and the working
directory of closed chats. Collections are tables (`panes`, `retired_panes`,
`view_operations`, `draft_attachments`), never arrays inside a value.

The descriptor is what remains of a `CardKind` payload: a launch recipe with
its argument list and environment map, a host session proof, terminal
continuity, a browser history. These are nested values that are only ever
read and replaced whole, together with their pane. They are stored as JSON with
an explicit `descriptor_format`. JSON is chosen over a binary encoding such as
postcard on purpose: it is self-describing, so a reader can skip a field a
newer writer added and a newer reader can default a field an older writer
omitted. A positional binary encoding would make every added field a format
break that older binaries, including a rolled-back installation, cannot read.
`descriptor_format` changes only when a field changes meaning; readers refuse
formats they do not know instead of guessing.

### Ordering and revisions

`position` is a sparse integer (`1 << 20` apart on insert at the end, the
midpoint on insert before a pane). When two neighbors are adjacent, the
transaction renumbers that scope, which costs O(panes in the scope), a handful.
Order is `(position, id)`, so a tie is still a total order; there is no unique
constraint on position, which SQLite would check row by row in the middle of a
renumbering update.

A scope's revision is drawn from one model-wide clock, `view_revision_clock`,
when the scope changes, not counted per scope from 1. A scope that is deleted
and later recreated therefore never repeats a revision a stale client still
holds, so its `expected_revision` conflicts and rebases instead of matching by
accident. The clock is its own row rather than `metadata.sequence` because
adopting or rebinding a pane changes its view without advancing the model
sequence. Conversion starts the clock at the largest stored revision. Schema
22 has no clock, so a store converted back and forward again restarts it at
the largest revision that survived; a scope deleted under 23 whose revision
was larger than every surviving one could then be recreated with a revision
a stale client still holds. That needs a rollback and a re-upgrade between
the client's last read and its next edit, and is accepted.

Writing a view compares it with the stored rows and changes only those that
differ: a moved pane updates its `position`, a retitled pane its row, and the
scope its revision. Panes on the longest run whose stored positions still
increase keep them; the rest take midpoints between their neighbors.

## Write paths

### Daemon edits are row changes

This section is the target once closed history moves into the daemon (stage
5). Stage 3 already writes only the rows an edit changed, by comparing the
edited view with the stored rows, but still applies the edit to the view in
memory, keeps no `closed_panes`, and derives placement and retention from the
whole view before and after.

`ModelEdit::ChangeView` keeps its wire shape. Applying one is O(change):

| Change | SQL |
| --- | --- |
| `Insert`, `InsertIfEmpty` | look up `(kind, resource)`, the id in `panes`, `retired_panes` and `closed_panes`; if any holds it, record the operation and change nothing, as today; otherwise `INSERT INTO panes` |
| `Update` | `UPDATE panes SET ...` for the fields that differ between `before` and `pane` |
| `Move` | `UPDATE panes SET position` |
| `Remove` of a present pane | `DELETE FROM panes`, `INSERT INTO retired_panes`, `INSERT INTO closed_panes` |
| `Remove` of an absent id (seed closed lists) | `INSERT INTO retired_panes` only |
| `Transfer` | `UPDATE panes SET scope, position`; retire the id in the source and un-retire it in the destination; no `closed_panes` row |
| Agent retirement (`retire_agent`) | as `Remove`, with its own reason |
| Channel delete, project close | every pane of the affected scopes becomes a `closed_panes` row before the scopes cascade |

Constraint violations are never the way an edit is refused: every case the
current code treats as a recorded no-op stays a recorded no-op, checked before
any write. Each edit sets `view_scopes.revision` for the scopes it changed and
records its `operation` in `view_operations`. The conflict checks keep their current
semantics: `expected_revision` against the scope's revision, and
`source_update_conflicts` against the stored row. Other derived state that
`write` maintains today (channel auto-title reset and terminal retention pins) observes the changed rows instead of diffing two whole
views.

`SeedView` remains while any window can hold a local copy (until stage 5);
it is applied as individual inserts with the same refusal rules. Because
every window start seeds its open panes, tombstones (`retired_panes`,
`closed_panes`) and empty scopes must not be collected before then: deleting
one would let a diverged window copy re-insert a closed pane.

### Subscribers get deltas

`ServerMessage::WorkspaceModelEdited` carries the edit and its effects
(`workspace_model::delta::EditEffects`): every changed scope's revision before
and after the transaction, the pane ids it closed, and canonical project,
channel, navigation and agent rows. `None` before identifies a new scope;
`None` after identifies a deleted one. A transfer names both scopes and closes
nothing. Channel deletion and project close name every removed scope and pane.
Canonical metadata includes assigned ranks, conditional title changes and the
settled navigation order, so none requires a full-model refresh.

The daemon answers the reads a window needs to apply them.
`ReadWorkspaceView { scope }` returns one scope and the model sequence it is
consistent with. `ApplyWorkspaceEdit` commits an edit and replies with an
`EditReceipt` (its sequence and effects) rather than the model.
`ReadWorkspaceMetadata` returns only the registry identity, projects or agents
a check needs, without loading panes or retired history. Full reads scan
`panes` once, ordered by `(scope, position, id)`. Older CLI clients retain
`ReadWorkspaceModel` and `EditWorkspaceModel` with their original replies;
their model watches are refused because they cannot decode the new
notification.

The initial subscription returns a `WorkspaceSnapshot` with closed identities
from retained tombstones, excluding panes that still have an owner after a
transfer. `ReadWorkspaceSnapshot` reads the same baseline without subscribing.

Execution writes are captured by connection-private TEMP tables and SQL
triggers. Their inventory commits or rolls back with the rows, including
writes made by transaction helpers used by retained actors and automations.
Draining it reads only changed identities. The tables belong to the
connection that wrote the rows, so the workspace writer's public edits, which
publish their own effects and clear their inventory inside their transaction,
cannot erase an execution change still waiting to be announced. These tables
do not change the durable schema or its downgrade contract.

Each window's observer keeps a `delta::Mirror`. It applies a `ChangeView`
when its held revision equals the notification's base revision; otherwise it
reads only the affected scope with `ReadWorkspaceView`. Seeds and execution
changes also read only the scopes they name. The window installs complete
changed views by revision and metadata by per-entity sequence, so an edit
receipt that overtakes an observer notification does not undo independently
delivered changes. A full read happens only on connection or a changed
registry identity. The window keeps closed identities in a set, adds every
notification's closed ids before adoption, and keeps them across reconnects to
the same registry; a changed registry identity resets the set. Until stage 5
adds durable closed history for deleted scopes, the window keeps their
received closures and the existing channel and project deletion fences.

Windows publish through `ApplyWorkspaceEdit`. A revision conflict reads only
the source scope before retrying with the original operation identity and
source descriptor fence. Ownership and lifecycle checks use
`ReadWorkspaceMetadata`.

For settled channel presentation, such as a pane title, the window projects
only the changed scope and refreshes pane chrome. This requires unchanged
membership, source descriptors and filing, complete ownership evidence, and no
pending admission or lifecycle obligation. A retained unavailable browser
surface keeps its error and recovery controls. Repository loads project their
complete affected ownership closure, including aliases and managed panes
outside that repository, and keep structural preparation, ownership evidence,
admission, notification attribution and immediate snapshots. Inconsistent
local placement and uncertain derived worktree membership keep full
reconciliation.

After a settled presentation change, the window delays capturing its saved
snapshot until the autosave debounce expires: 250 ms after the latest change,
capped at one second after the first. Until then it keeps only the original
change times and the registry, workspace and writer identities. The writer
receives those times with the snapshot, so capture does not start another
debounce, and only an accepted queue offer clears this save debt. Ordinary
saves absorb it; flushes, ownership transitions, navigation and shutdown
materialize it before their barriers. Ordered identity checkpoints and
uncertain projections keep their immediate snapshot path.

### Windows write only what changed

The window store holds per-window rows (focus, active scope, per-pane
presentation, layout, utility panes). The session writer receives typed
changes rather than whole `WorkspaceState` snapshots and upserts the affected
rows. The 250 ms debounce stays, applied per row key, so a scroll burst costs
one row write. A clean shutdown still flushes.

Drafts are written through the daemon (`EditDraft { pane, revision, text,
attachments }`), debounced in the window per pane and applied with a revision
check, so a stale window cannot overwrite a newer draft from another window.

### A damaged window database is replaced

SQLite refuses a database with a damaged page, and a window that can't open its
own could neither show its panes nor save. When such a window is opened,
its rows are copied to a new database, those on damaged pages left out, and the
window says so. The damaged file stays beside it as `sessions.sqlite3.damaged`
(`.damaged-2` and so on for later ones, eight at most); nothing deletes it, and
while it is there no transcript is removed as orphaned, since only that file may
name its terminal. A window that is open when a save meets a damaged page
notes it, and is repaired when it is next opened. A failure that may pass, such
as a full disk, leaves everything as it was. So does a start that may only open
a window saved already (`ExistingOnly`), as while an update is undone.

### A damaged daemon registry is replaced

The daemon does the same with `workspace-model.sqlite3`. It looks when the
registry can't be opened, and at the start after a check found damage; that
check reads the whole file once, a minute after each start. A start that belongs
to an update or its way back leaves the file as it is.

What only an index lacks costs nothing. When rows are lost, the registry gets a
new identity, so each window offers what it has open instead of closing what
the registry no longer names. Rows that refer to a lost one go, except that a
channel's lost project comes back under its folder's name. Nothing may run
twice:

- if rows about agents, runs or messages are lost, every unfinished run ends as
  interrupted. If they are runs, messages that waited for an agent aren't sent
  any more, since it may have them;
- if rows about automations are lost, they are also turned off, since what
  they already did can't be told.

The daemon leaves `workspace-model.sqlite3.repaired` with what was lost and
where the damaged file is kept. The first window on this computer to join takes
it and tells the person.

`chats.sqlite3`, `schedules.sqlite3`, `work.sqlite3` and `agent-attention.sqlite3`
are repaired the same way, each on its own, and only the log says so. An
update doesn't put that off. Without the rows that say what an agent was told of
its pull request, no agent counts as handed one, so none is told twice. If some
of what was read from transcripts is lost, it is read again for the
conversations that a session names; the others lose their links to pull
requests. What can't be told is which chats a person had stopped and which
alerts were already shown, if those rows are lost.

## Conversation history retention

Claude and Codex own their transcript and rollout files. Cagents resolves them
using the saved provider session ID, account home and, for Claude, the working
directory. A managed home has the same history ownership as a linked or system
home. An absent Cagents descriptor gives no information about a conversation
opened from a provider CLI or another installation. Cagents applies no
automatic expiry or deletion to provider history or saved conversation
descriptors, including records of closed panes. Closing a pane ends its
presentation and any work covered by that action. The saved history remains.
The same holds for what a Claude transcript omits and cagents keeps in its own
local data directory instead: one small file per confirmed stop or blocked
call, read back with that conversation so it ends as it did live.

The shared store's `panes` and `agents` records and the window stores' `cards`
records carry session descriptors. Retained actor ownership and retirement
records, active upgrade checkpoints and the stopped-session ledger also refer
to provider history. The stopped-session ledger can hold a captured transcript
page that the provider cannot reproduce. Startup prunes that derived data only
after reading the saved session inventory, which includes open panes and agents
as well as window chat descriptors saved before or after provider confirmation.
The current recovery source, the installed source and unrestored presentations
keep their existing protection. An incomplete window read leaves the ledger in
place.

The [user guide](user-guide.md#keep-and-back-up-chat-history) describes
how to inspect and export the provider history and saved descriptors. A future
deletion operation needs an exact preview with account homes, affected saved
sessions and recovery dependencies, a way to export those records before
confirmation, and a fresh ownership check before deletion. Shared homes and
sessions started outside Cagents require provider or user authority over the
files.

## Lifecycle and garbage collection

Live transcripts use the instance's local cache directory so the OS can
reclaim their clean file pages. On Linux the production path is
`${XDG_CACHE_HOME:-$HOME/.cache}/cagents/transcript-caches/`; named development
instances have their own cache namespace. Each Store creates a mode-0700
directory and holds a lease until it closes. If the chat cannot open a
private WAL database there, it uses its runtime directory. A retained helper
keeps its Store and lease through a daemon update, and the new daemon reads
through the helper. The actor journal and spawn settings stay in its runtime
directory.

The Store writes in WAL mode with `synchronous=OFF`. A commit in WAL mode
writes each page it changed whole, and most changes of a working chat touch the
same few pages, so the Store gathers its changes in one open transaction. Each
change has a savepoint of its own and takes only itself back when it fails. The
Store commits when a turn settles, once the WAL passes 1 MiB, before and after a
page of history, and before it hands out a reader with its own connection. When
a turn settles it also truncates the WAL. Once the provider is gone, each change
is committed by itself.

If SQLite gives up the open transaction, as it does when the disk is full, the
chat ends with an error, and opening it again reads it back from the provider's
history. No process reopens a dead Store's database.

An abrupt exit can leave private files on disk across logout or reboot until
the next startup sweep. The runtime sweep continues to clean up old tmpfs
databases after their leases end, subject to the existing journal retention.
Live helpers from an older version keep their existing files until they exit.

On Linux, final retained transcripts use private files in a boot-scoped cache
beside the live transcript cache. If that cache is unavailable, helpers can
publish to the runtime directory. Collection moves older full runtime receipts
once their helper has exited and removes partial writes that never published.
The stopped-store downgrade command restores the old runtime filenames before
an older daemon starts. Helpers use those filenames until a newer daemon takes
ownership again. On macOS the runtime directory is disk-backed and receipts
keep their existing filenames through parked update rollback.

| Data | Kept while | Then |
| --- | --- | --- |
| `closed_panes` chat rows with a provider session or a stopped capture (planned stage 5 store) | retained without an age or count limit | see [Conversation history retention](#conversation-history-retention) |
| `closed_panes` other rows | 30 days, and never while its resource is hosted or pinned | deleted |
| `retired_panes`, empty `view_scopes` | until no window can seed from a local copy (stage 5) | then 30 days |
| `view_operations` | 7 days after `applied_at_unix_ms` (`OPERATION_RETENTION`); conversion from schema 22 starts every existing row's age at the conversion | deleted by the daemon's runtime collector, at most 5000 rows every 10 minutes. `operation_seen` is the only replay guard, and a replay it misses fails the revision check as a *retryable* conflict, so a rebasing client could apply it twice. A window's publisher therefore never resends a pane change more than 24 hours (`REPLAY_LIMIT`) after first sending it, and a test holds the retention at six times that. A pending terminal's insert, whose operation is the pane's id, is sent again by a restarted window regardless of age; that is safe because an insert of a pane the view holds or retired changes nothing |
| Worktree scopes whose project is closed | cascade, after their panes become `closed_panes` rows | deleted with the project |
| `.final` receipt snapshot | until the daemon commits the actor's retirement | rewritten without the transcript and marked `compacted`; the proof fields stay so same-boot readers keep validating, and reading it as a transcript is an error |
| `.final` of an actor that ended without retiring | while same-boot recovery can still need it | kept whole for recovery of a lost Close reply. Linux collects obsolete disk-cache copies on the next boot |
| `.final` and `.retired` receipts | until their ownership row is collected | deleted, `.retired` first; ownership rows need their own lifecycle (below) |
| Live transcript database and inline images | until its Store drops | deleted on close, or swept when unleased after a crash |
| Lists in `chat-commands/`: one per account and folder, and one per account of what is the same in every folder. Private files of names and descriptions, each replaced when a chat there is told another list | while among the 256 newest | the oldest are deleted as one is written. Archiving or forgetting an account deletes its own. Losing one costs nothing: a new chat offers the account's list, or a built-in one, until the provider lists its commands again |
| Runtime chat cache with a drained journal or no journal | until its owner drops | deleted on close, or swept when unleased |
| Runtime chat cache with an undrained, unleased journal | 24 hours after the newest write in the directory | deleted |
| `native_actor_ownerships`, `native_actor_retirements`, `native_actor_cursors` | while the actor may still run (this boot, no committed retirement), a console relaunch names it, or a saved pane, open agent, window card (closed conversations included, since they reopen under their allocation) or update record names its allocation | deleted by the runtime collector once two passes in a row find it unreferenced, at most 512 actors a pass, after removing a current-boot actor's receipts. Census reads narrow by indexed `allocation` and `boot` columns (schema 50), so earlier boots' rows no longer count toward this boot's 4096-row census bound |
| `agent_runs` of a closed agent, with their dispatch claims | 30 days after the run finished; always the agent's first, newest and interrupted runs; any run a command run, automation firing or attention, message, continuation or update record names; every run of an agent whose conversation a pending retained actor claims, since archived history compares its complete run list | deleted by the runtime collector once a day, 1000 runs a transaction |

Collection runs in the daemon on a background thread every 10 minutes and
once at start, each pass bounded in rows so a large backlog drains over a few
passes instead of one long transaction. Terminal output pruning
(`TranscriptPruner`, run beside each window's startup) covers the Cagents-owned
`transcripts/*.log` directory. A saved pane protects its terminal log from
orphan removal. Non-resident logs are also subject to file and directory size
limits. The pruner lists the transcript directory before asking
who owns each file, and never removes one that a terminal or conversation the
daemon holds or is starting writes or carries (`ListResidentTerminals`): the
daemon reserves a terminal, with its transcript path, before its writer creates
the file, while the window that started it saves it later. Owners claim files by
name, not only by terminal id, because a terminal returned from a conversation
appends to its predecessor's transcript. It removes nothing when the daemon
cannot be asked.

Retry and Restart save the previous attempt's log claims in the same
transaction that replaces its terminal ID. The claims use archived terminal
records in a closed workspace reserved for transcript pruning. Older builds
recognize those records, so the logs stay at their original paths and remain
subject to the same retention limits after a downgrade. Each window converts
claims from intermediate builds when it opens its store. Startup pruning also
attempts to convert claims in other windows' stores.

## Attached images

Owned image assets persist separately from disposable preview caches. The
physical-device store is bounded to 4096 images and 2 GiB; accepted images and
persisted drafts are not silently removed to admit new images. Preview memory
and provider-specific input limits still apply.

The images in a bot's instructions are kept here too. The bot's saved definition has
the receipt of each, its ID, number, device, name, SHA-256 and extension, and no path
or bytes. Saving a bot checks each receipt against the store and refuses one that
doesn't match, so a definition from elsewhere can't have a file read. Nothing removes
the images when the bot is changed or removed, since its chats show them.

Inspect the receipts of these images from the user's CLI on the device holding
them. These commands work without a daemon and reject hosted-agent or
remote-device authority:

```sh
cagents chat image-assets list
cagents --json chat image-assets list
cagents chat image-assets remove UUID --sha256 EXACT_SHA256 --acknowledge-history-loss
```

Use the exact UUID and SHA-256 shown by `list` to remove one image. Removal is
explicit and can make that image unavailable in drafts and saved history; it
does not delete the chat or reuse its image number. A stale digest is
refused. The inventory prints labels, UUIDs, hashes and byte counts, without
image bytes, original filenames or private source paths. Omit `--device`, or
use `--device local`; the command always addresses this physical device.
Provider history that does not retain verifiable image data cannot reconstruct
a trusted reference from its label alone.

## Worktree creation

Worktree creation is journaled: a versioned request and an exclusive mutation
identity are recorded before any directory or Git effects, and progress stays
visible through validation, base resolution, Git, and reconciliation. **Cancel**
requests termination once; it does not promise rollback. After a restart,
journal records are rehydrated without replaying commands, and process leases,
the branch's Git lock, checkout identity, and completion evidence are checked.
Only a proven **NotCreated** outcome permits a fresh attempt. When a checkout
failed or was cancelled, Git removes its folder and keeps the branch it made;
the message says so, and creating the worktree again uses that branch.
**OutcomeUnknown** requires manual inspection. The Git ownership lock is held
through the durable Created commit, and a failure to release it is reported
rather than hidden.

## Provider history index

The daemon keeps a persistent index per provider transcript file in its data
directory, keyed by the file's device and inode and validated by its size,
modification time and a hash of the bytes up to the indexed end offset
(maintained incrementally as the index grows). Visibility is not a property of
one record: a later record can retract earlier ones, and the shown branch is
the newest visible leaf of the whole graph. The index therefore stores every
node (uuid, parent, order, byte offset and length, whether it is a message),
the retracted set, and the tool and agent references, and recomputes the chain
from them on load, which is in-memory work over small rows. Opening a
conversation:

1. Validates the index against the file. If the file only grew, indexes the
   appended bytes from the stored end offset.
2. If the indexed prefix changed or the file was replaced, re-indexes from 0.
3. Recomputes the visible chain and serves the newest page by seeking to
   stored offsets.

Reopening a 60 MB conversation then reads the appended bytes and one page,
not the whole file. The request and reply shapes do not change.

## Retiring closed device windows

A fresh device window has its own saved layout on the computer showing the
window. Opening a window removes the layout of one closed over an hour ago. It
keeps those of windows that wait to reconnect, that a failed update can still
open again or that hold text typed outside chats and not sent, and for 30 days
those that hold unsent chat text.

Retire a slot only after you have closed it and no longer need its
layout, drafts, or saved pane references. This operation archives the entire
layout beside the data, outside the saved-window inventory.

New fresh slots begin with `device-w`. Older fresh windows and explicitly named
device windows both have the form `device-<16 hexadecimal digits>`. Keep an
older slot unless you know it was created as a fresh window. Keep any slot still
needed for an update, rollback, startup retry, or reconnect.

1. Finish pending updates, rollbacks, and reconnects. Shut down every cagents
   process that can use this data, including windows, daemons, launchers, and
   their background holders across all runtimes. For local storage, use a
   maintenance boot before the ordinary user sessions start. For shared storage,
   shut down or disconnect every client host and revoke its access at the
   storage server. Keep access disabled until the procedure finishes. An idle
   claim lock, a local process list, or a lazy unmount cannot establish this.
   An older client can already have the claim open and be about to lock it, and
   an updater can release its locks before reopening a slot.
2. Make the original [data directory](configuration.md#files-and-directories)
   available only at an offline maintenance path. Attach it exclusively to the
   maintenance host or rename it on the same filesystem while the clients are
   stopped. Keep the original filesystem objects so retained conversations
   can still verify their account directories. Use a private data directory
   (mode `0700`) and run the command as its owner.
3. Preview a selected slot, then apply. For a known fresh legacy slot, add
   `--legacy-fresh` to both commands.

   ```sh
   cagents device retire-window "$slot" --offline-data-dir "$offline_data"
   cagents device retire-window "$slot" --offline-data-dir "$offline_data" --apply-offline
   ```

   The command moves `windows/$slot` to `retired-device-windows/$slot` and then
   moves `claims/window.$slot.lock` beside it. If interrupted, keep the data
   offline and rerun the same command. Existing archived entries are never
   overwritten. If a conflicting entry is reported, inspect both entries
   while the data is offline.
4. Return the data directory to its original path, then re-enable client
   access. To restore a retired layout later, use the same offline procedure
   and put the archived entries back at their original paths. If a slot has
   since been reopened, keep both versions for inspection.

## Migration

Migration runs once in the daemon on the first start of the version that ships
stage 5, when the update flow has closed every window (the existing full
upgrade path requires this), and inside one transaction. No backup copy is made
of the input stores; they are left as they were.

Inputs: the daemon's views and tombstones, `channels`, `projects`,
`closed_projects`, and the window stores of this device returned by
`instance::window_database_paths()`. `device-*` slots belong to another
device's daemon and are migrated by that device's daemon. Stores that no
running or restorable window uses (inactive snapshots, `recovery-*` slots)
contribute only closed history, never open panes.

A tombstone is user intent unless its reason is "absent from a newer
workspace snapshot", which a window writes for rows it did not mention. That
covers "closed by user", deleted channels, removed projects and worktrees,
and tombstones with no reason. `Existence::Closing` is an unacknowledged
close and is replayed as one.

Rules, per card id:

1. A pane in a daemon view stays in that view. The daemon has been the
   membership authority since view schema 8; a window copy cannot remove it.
2. A pane the daemon closed stays closed: its id is in a view's retired set,
   its channel no longer exists, or its project is closed.
3. A card with a user-intent tombstone in any store and in no daemon view is
   closed. A card open in one store and closed in another is never reopened.
4. A card with a user-intent tombstone that the daemon still holds in a view
   stays open (rule 1), and its pane shows that the close did not reach the
   daemon, with Close as the action. Closing it then is one daemon edit.
5. A card that is open in every active store holding it, in no daemon view,
   and not closed by rule 2 is placed in the view of its saved filing
   (`card_scopes`) if that scope exists. This is the #2429 pane that no view
   held. Without a live scope it becomes a closed pane, which keeps it
   resumable without inventing a placement.
6. Every closed card becomes a `closed_panes` row, with its descriptor when a
   store holds one and its identity alone otherwise.
7. Drafts: per pane, the most recently saved non-empty draft wins; other
   windows' different drafts are kept beside it as notices rather than
   discarded.
8. Per-window state (focus, active scope, layout, presentation, utility panes)
   goes into each window's new store from its own old store.

After a successful migration the old window stores are left untouched and a
marker file beside each records that it was migrated. Every reader that
enumerates window stores today moves to daemon queries in the same stage: the
upgrade inspector (`read_open_migration_sessions`), transcript pruning
(`read_live_terminal_ids`), session links (`read_navigable_session_ids`) and
project removal (`read_project_session_owners`). Enumeration skips migrated
stores, so an old copy can never feed a later upgrade or seed.

## Compatibility and rollback

- `user_version` is the oldest schema that may use the store, not the newest
  that did. From schema 73 on (0.2.20) a daemon needs everything it knows to be
  there exactly as it knows it, and leaves alone what stands on other tables. A
  release that only adds tables leaves the number as it is, and it and the
  release before it take turns on one store, with nothing to convert.
  `schema/additions.rs` lists the added tables and the rules for one:
  - It refers to an earlier table only with `ON DELETE CASCADE` or `SET NULL`,
    since an older daemon deletes rows there without knowing of it. No column,
    index or trigger is added to an earlier table: older daemons refuse the
    store, and on a `STRICT` table a new column also has SQLite check every row
    (`ADD COLUMN` on `agent_runs` took 0.5 s with a cold cache, 6 s with ten
    times the runs, where eight new tables take under a millisecond).
  - A missing row means "not known". An older daemon adds none.
  - A row about something an older daemon can change names the revision it is
    about.
  - A run or an agent that an older daemon would get wrong without the table has
    a row in `holds`: its ID, and the name of the feature it needs. A daemon that
    doesn't know that feature leaves the run in its agent's queue, where it can
    be cancelled, and starts nothing behind it. It doesn't start the provider of
    an agent marked itself either, but one that already runs goes on.
  - `last_opened` names the build that opened the store last, so that one that
    finds another there can look again at what may have changed since.
  - `agent_widenings` keeps what an agent was given by one that isn't its owner:
    in `mode`, the permission mode a plan was approved into, or `NULL` for an
    answer that lasts. No row means nothing is known of. A daemon that doesn't
    know the table takes the owner's prompts as before and adds no row. It
    doesn't clear one when the person chooses the agent's mode either, so after
    the next update they choose it again.
  - `automation_prompts_sent` keeps the permission prompts that wait for an
    automation or that one is deciding, and in `written` whether the person
    wrote in the session while they waited. A look at them adds a row, and so
    does the person writing before one. No row means that neither happened, or
    in a daemon that doesn't know the table. A row stays until the
    prompt is decided, or was gone for five minutes, or for a day where its
    session isn't open. A daemon that doesn't know the table doesn't note what
    the person writes. So if they write in an older one while such a prompt
    waits, an automation may still allow it after the next update.
  - `schema/published.txt` records every definition. A test refuses one that
    changed or went, since the release before needs it.
- Raise the number only for a step that changes, drops or rewrites what earlier
  releases use, in the transaction of its first change. That takes the store from
  every release that doesn't know the new number, so split it: one release stops
  needing the old shape and accepts both numbers, and a later one makes the
  change.
- Up to schema 72 every change was a new number, and a daemon compares the
  store's whole layout with the one it expects, so an older daemon refuses the
  migrated store outright. Restoring the pre-migration
  backup is not a rollback: it discards every daemon write since, including
  native actor ownerships and retirements that running helpers depend on.
  Each schema stage therefore ships a converter back to the previous layout
  (`cagents daemon downgrade-store <version>`, which runs the matched
  `cagentsd --downgrade-store`), run by the installer's rollback path before
  it starts the previous daemon, and tested in both directions on a
  realistic store. The backup is kept only for manual recovery.
- A downgrade step must leave a store the older daemon can edit, not only
  open. Restoring a table the newer schema dropped means restoring its
  invariants too: the view writers of schemas 22 and 23 refuse any edit to a
  view holding a pane without a `channel_work_placement_epochs` row, so a step
  that brings back `channel_work` tables writes one epoch per pane and sets
  the placement clock, as the channel-work migration does.
- Schema 27 retires channel work. Its 27 → 26 converter restores the published
  tables with empty declaration history, one positive epoch for every pane in
  every scope, and a singleton clock at the last allocated epoch (zero when
  there are no panes). The older daemon repairs channel homes on open. A
  further conversion to 23 or 22 keeps these placement rows, so the older view writer
  can edit existing panes. Retired declarations are not recovered by rollback;
  other workspace and execution state survives both conversions. Like the
  schema 18 migration, the converter validates every pane first and refuses
  the whole rollback if one is invalid or both open and closed in its view,
  where the schema 26 daemon would refuse only edits to that view.
- A JSON record can gain something older daemons can't read without the layout
  changing, such as a new enum variant. The step that converts to the last
  schema of those daemons then rewrites it, since a record that fails to decode
  can fail a whole listing. Protocol 325's `Destination::Saved` in
  `agent_runs.request`, an agent started on a saved conversation, is rewritten
  from 68 to 67: the request becomes a new agent's, and the conversation moves
  to a `saved_conversation` field, which older daemons ignore and the upgrade
  puts back. A prompt not yet sent to an agent without a session ends as
  cancelled, with the reason. Daemons at schema 68 read the variant, so between
  them there is nothing to convert.
- `agent_runs.request` also keeps what a new agent's first message carries, in
  an `attachments` field beside the request's own. An older daemon ignores it,
  so a first message still waiting when the person goes back to one is sent
  without its files.
- Schema 69 marks runs that were cut off with their process
  (`agent_run_limits.cut`) and those someone asked to stop
  (`agent_runs.stop_asked`: 1 where someone did, 2 for a run under way at the
  upgrade, of which that isn't known), and keeps the permission mode an agent had when
  last at work, or that a person chose for it since. An older daemon would carry such a run on as one a usage limit stopped,
  so the 69 → 68 step ends each still waiting as interrupted.
- Schema 70 adds `automation_sign_in_waits`, the automation runs that wait for
  an account to be signed in, and `automation_sign_in_notices`, the notice sent
  for each such account, so that many runs waiting for one account make one
  notice, also over a restart. Both also keep the runs refused before they had
  an agent, by automation and reason in place of the account. The 70 → 69 step
  drops both tables, and any pending notice of a chat that couldn't be closed,
  which an older daemon refuses to read. The runs
  stay, and an older daemon starts those yet to start as if they had waited for
  an agent slot.
- Schema 71 adds `automation_steward_queue`, the work marked for stewarding,
  in order, with how each came out and the run that took it. The 71 → 70 step
  drops the table and removes the automations it triggers, which an older
  daemon can't read.
- Schema 72 keeps an agent's sandbox setting (`agent_policies.sandbox`):
  whether every launch of it starts in its provider's sandbox, as the agent
  that started it on the same computer does. `NULL` is an agent an earlier
  version accepted, or one whose setting couldn't be told when it was
  accepted. Its next launch works the setting out from the agents and terminals
  that led to it, and keeps it unless the Work board, which knows the agents a
  person gave their task, couldn't be read. An older daemon drops unknown
  fields from the agent records it saves, but never saves a request again, so
  the 72 → 71 step moves the setting into the agent's first request, from
  which the upgrade takes it back. `agent_policies.within_lead` keeps whether
  an agent on the same computer started it, whose permission mode then bounds
  its first start. The 72 → 71 step drops it, and `NULL` counts as started by
  an agent unless the Work board says a person gave it its task, or its record
  names no permission mode, as earlier versions always gave one to an agent
  that another started. Its sandbox setting is worked out by the same rule. The
  step ends a prompt not yet sent to an agent without a session as cancelled,
  with the reason and the prompt's text, up to 4,000 characters, where `within_lead` is
  set or the agent is an Antigravity one that is to start in the sandbox. Only
  the run's result says so.
- Schema 73 changes nothing the store has. It says that tables may stand beside
  the ones a daemon knows. The 73 → 72 step drops all of those, whichever release
  added them, and ends what `holds` keeps waiting, with everything else that the
  same agent has yet to begin: a prompt not yet sent as cancelled, with the
  reason and its text, and a run waiting to go on after an update as interrupted.
- An added field needs no step: a reader skips it. An automation's
  `account_chosen`, whether someone chose the account it names, is absent from
  definitions saved before it was kept, and an older daemon drops it from those
  it saves. It saves an automation each time it starts a run, so after going
  back a release, one run is enough to lose the choice. Without it, an
  automation that names the default account counts as saved before: once
  updated again, its runs may move to another account while that one can't take
  them, until someone chooses the account again. On any other account, runs
  hold to it as they did before. Protocol
  326's
  `chat::Request::subject` is stored only in JSON (settled permission prompts,
  final chat snapshots), and its `Command::RevisePlan` is never stored, so 325
  reads a store 326 wrote.
- What agents with Full approvals write in `candidates.sqlite3` needs no step
  either; that store stays at version 1. `candidate_feedback_agents` holds the
  lineage and session of the agent that sent a feedback event, and
  `item_comments.by_session` the session whose words a comment has. Without
  them, both are the person's. A daemon from before them ignores both, so after
  going back a release:
  - An agent's feedback reads as the person's. Where it didn't arrive, the app
    offers "Try again", which posts the agent's words as the person's own prompt.
  - A comment of an agent's that is reworded keeps that agent's session. It
    isn't shown there, but the comment reads as the agent's again after the
    next update, with words the person wrote.
  - A steward queue item's `queued_by`, in its JSON, is skipped, and dropped
    when a waiting item is marked again. The item then reads as the person's.
- The wire changes (scope revisions on edits, `ReadWorkspaceView`, draft
  edits) bump `PROTOCOL_VERSION`. Window and daemon versions are a matched set,
  so the in-app update performs a full daemon upgrade, with its existing
  confirmation and checkpoint, when crossing this boundary.
- New windows use a new store file name per slot, so an older UI that is
  restored by rollback finds its own `sessions.sqlite3` unchanged.
- Stages 1 and 2 change no wire contract and no daemon schema; they ship as
  compatible updates. Neither changes a window-store schema either.

## How this resolves the reported problems

- #2429 (closes that do not stick, unreachable panes): there is one membership
  record. A close is one daemon transaction; no window copy can keep or revive
  the pane. Migration rule 4 makes the unreachable pane reachable.
- #2440 (50 s startup with thousands of views): view listings are one query and
  pane searches skip empty views (stage 2); startup stops loading 1700
  tombstoned cards once closed history moves to the daemon (stage 5); empty views
  are collected once no window can seed (stage 5). Projection work scales with
  open panes.
- #1064 (tmpfs transcript caches): orphaned caches are swept continuously with
  bounded retention, and retired receipts shrink to their proof. Bounding a
  live chat's transcript WAL, the other half of #1064, is separate work.
- Save cost: a flush writes the rows that changed; nothing in the steady state
  is proportional to history.

## Alternatives considered

- Keep per-window copies and reconcile harder. Every reconciliation rule so
  far has needed another exception (the `SeedView` closed list, `retired`,
  adoption of re-pointed chat identities). Two writers for one fact keep
  producing divergence; removing the second writer removes the class.
- Event-sourced log as the store. The edit log would be the source of truth
  and views a projection. It makes compaction mandatory and every read a
  fold; the workspace needs current state with a short retry-dedupe window,
  which tables give directly.
- A CRDT document per scope. Windows are online clients of one local daemon;
  there is no partition to merge across, so a CRDT's cost buys nothing.
- Binary descriptors (postcard). Smaller, but positional: see "What is a
  column and what is a descriptor".

## Stages

Each stage is an independently mergeable PR with tests and a before/after
measurement on a realistic-size workspace.

1. Runtime directory (#2481): compact `.final` receipts after the daemon
   commits retirement; reclaim unleased journals 24 h after their last write;
   both at startup and every 10 minutes. Deleting receipts waits for the
   ownership-row lifecycle.
2. Store quick wins without wire or daemon schema changes (#2489): navigation
   metadata is written only when its bytes change, and maps are serialized in
   key order so equal navigation is equal bytes; an unchanged chat skips the
   stored-row identity comparison; the archived-descriptor flag and pending
   admissions no longer cost a query or a scan per card; daemon view listings
   use one query and pane searches read only occupied views. An unchanged
   flush of 1769 cards writes 1 row instead of 16 and 1 WAL page instead of
   5. Deferred: edit-log pruning (see the lifecycle table), single-query card
   load and a `saved_conversations` index (both measured at a few
   milliseconds, within noise), and skipping closed cards before serializing
   them, which stage 5 does properly by dropping closed cards from window
   state.
3. Normalized daemon view schema (`view_scopes`, `view_revision_clock`,
   `panes`, `retired_panes`, `view_operations`), row-level edits, 7-day
   operation retention, and `cagents daemon downgrade-store`, with which a failed
   update converts the store back to the schema it recorded before the
   replacement daemon started; no wire change.
   Conversion keeps every pane a view holds open, in list order. A pane
   listed in two views stays in the one schema 22's index named, and a second
   pane for one resource gives way to the first, as schema 22 resolved both;
   the view a pane leaves retires its id and takes a new revision, so neither
   a stale seed nor a stale edit can bring it back, and a pane that gives way
   loses its retention pin with its placement. Only an unreadable view
   refuses, leaving the store at 22. On a copy of the user's store (1858
   views, 88 panes, 46012 applied operations; `local` profile on fw16,
   medians of 25, two runs each): an edit to the busiest view costs 7 ms and
   29 to 49 KB of WAL instead of 9 to 11 ms and 58 to 82 KB; a window
   re-seeding panes the view already holds costs 6 ms instead of 21 to 24 ms;
   the model read costs 4 ms instead of 5 to 6 ms; open is unchanged at 3 to
   4 ms. Converting once takes 0.4 to 0.7 s and converting back 0.3 s. The
   file's contents shrink from 31.8 MB to 25.0 MB, but the file keeps its
   high-water mark (37.7 MB) as free pages SQLite reuses until the converted
   operations age out. Closed panes and drafts move to stage 5.
4. Deltas to subscribers and per-scope reads (protocol 175). Edges carry
   changed revisions and closed ids, and the daemon serves scope, snapshot and
   metadata reads and edit receipts. Windows apply edges to a held copy, read
   only a scope whose revision does not follow on, and project settled
   presentation changes by scope; uncertain ownership or lifecycle state keeps
   full reconciliation. Window-owned copies remain until stage 5.
5. Daemon-owned closed-pane history and drafts; windows become subscribers
   with per-window stores; migration from all window stores.
6. Persistent provider history index.
