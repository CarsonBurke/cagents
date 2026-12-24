# Native chat capacity

The daemon keeps a bounded number of resident native chat handles that can run
a provider. A pane that only shows saved history, such as one an update paused,
holds no slot, so a full daemon still opens saved conversations. Nor does a
chat whose provider stopped with nothing unsettled; resuming it takes a slot
again. An agent whose console could not reconnect after an update keeps its
slot while it still runs, so Retry on its pane works however many chats were
opened since. This limit is separate from account usage allowances and provider plan
quotas.

## Making room

When a new or resumed chat needs a slot and none is free, the daemon first
stops the provider of one chat to make room. It picks the chat that finished
its last turn longest ago among the Claude chats that:

- no window is showing, preferring one no window has open in a tab;
- have finished a turn and have nothing under way: no turn, request,
  queued message, or background task such as a subagent, a shell command run
  in the background or a monitor, since stopping Claude ends those. A task
  whose end Claude doesn't report keeps its chat until it does;
- the daemon owes nothing: no automation owns them, no message waits for
  them, and their agent has no run or launch unfinished;
- no transition such as a start, close or return to the terminal holds.

The conversation stays open where it was and looks like any finished chat, with
your draft kept. Sending a message starts its process again in place, so nothing
is lost but the idle process. Anything else the provider left running, outside
the tasks it reports, is kept or stopped as closing the chat would decide. The
daemon does this only when a chat needs the slot, never on a timer, and never to
a chat on screen.

The phone keeps showing such a chat as the idle one it is. A message sent from
there resumes it as one from its pane does; when it can't be resumed, the
message stays in the phone's box with the reason.

If no chat qualifies, the daemon refuses the new chat with "No room for another
chat", how many are open, and the limit. The pane keeps the message you wrote
and offers Retry; close a chat you have finished with, then retry. The
refusal's details name the `cagents chat capacity set` command that allows more
at once.

Run `cagents chat capacity` to see used admission slots, resident handles, pending
spawns and the configured limit. Its compact resident table includes completed
handles that ordinary session listings may omit. The table shows at most 4096
rows and reports any omitted count; it does not load transcripts or establish
release eligibility. An agent whose console could not reconnect is listed as
"console disconnected". A pending recovery can refer to an existing resident, so the
used count can be lower than resident plus spawning. `cagents chat capacity set 256` persists a new limit on the
selected daemon. The default is 128; accepted values are 1 through 4096. The
upper bound limits an accidental configuration change and does not guarantee
that the machine can run that many providers. Increasing the limit can increase
memory and process use.

Lowering the limit leaves existing residents and their work untouched. New
admissions wait until usage falls below the limit; exact recovery of an existing
resident that holds a slot does not allocate another. The daemon saves this setting in
`native-chat-capacity.toml` beside its window settings, with a private atomic
replacement. Window settings saves cannot overwrite it. A malformed or unsafe
capacity file causes daemon startup to report an error rather than silently
change the limit. If the atomic replacement succeeds but directory syncing fails,
the new limit takes effect and the CLI reports a durability warning.

Cooperative upgrades and retained recovery inventories use the same 4096-chat
ceiling for stored inventory. Recovery still obeys the destination admission
preference when it creates resident handles, without counting the slots that
agents with a disconnected console keep; set that preference high enough
for the inventory being restored. The checkpoint and each recovery evidence
file still have an 8 MiB limit; source inspection retains its
4 MiB response limit and 30-second deadline. Large launch environments or long
recovery lineages can exceed these byte budgets before reaching the count limit.
An oversized checkpoint refuses the upgrade before stopping source owners; an
oversized recovery report preserves existing evidence and the replay checkpoint.
Reduce the inventory or launch environment and retry. This count bound does not
qualify 4096-provider performance or a multi-pane native upgrade.

## Repair a capacity file that prevents startup

`chat capacity set` needs a running daemon. If this setting prevents startup,
repair it offline on the selected daemon's host. Do this only for the daemon
that failed to start; leave a healthy daemon's configuration alone.

First select the correct application instance. On Linux, the configuration
base is an absolute `XDG_CONFIG_HOME`, or `~/.config` when that variable is
unset or relative. The file is:

- Production: `cagents/native-chat-capacity.toml` beneath that base.
- Development: `cagents-development/native-chat-capacity.toml` beneath that base.

Debug builds and builds with the `development` feature use the development
instance. A remote device uses its own host's configuration base, not the
local CLI's directory.

For a malformed regular file owned by your user, preserve the existing file by
renaming it to an unused backup name in the same directory. Check that the
backup name is absent and use a move that refuses to overwrite an existing
file; do not replace an earlier backup. Then choose one recovery:

- Leave the capacity file absent and start normally to intentionally restore
  the default limit of 128.
- Create a private replacement regular file owned by your user, with mode
  `0600`, containing only `limit = 128` or another chosen integer from 1 through
  4096, then start normally.

If startup reports an unsafe path, inspect the path components and ownership
before repairing them. Do not follow a symlink to edit its target or replace
files whose ownership you have not established. This procedure changes only
the capacity preference; leave saved conversations, drafts and provider files
untouched.

To inspect one handle, run:

```
cagents chat release FULL-CHAT-ID --dry-run
```

An idle activity label alone does not authorize release. The daemon checks the
exact resident, provider state, ownership, transitions, attached readers and
whether saved history can be reopened. The inspection reports why release is
blocked. Running, waiting or unconfirmed work remains protected. Release supports
detached, unmanaged Claude history readers and writers whose provider teardown
has finished successfully. Every cached item, metadata field and body chunk must
be covered by a fresh local history reload before its resident cache can be
released. Its own delegation capability is revoked only after confirmed teardown
and an exact process-identity check. Managed bindings, pending launches and
retained delegated agents block release; use their supported owned-agent close
operations first. Reopening uses read-only history and never starts the provider.

A completed writer may still be blocked: live observation timestamps, unsaved
messages, child transcripts or private image files can make its cache differ
from saved provider history. Those residents remain protected. A finished run
alone does not establish that dropping its cache preserves the full transcript.
The command is not a general cleanup operation for every Idle or completed row.

If inspection confirms eligibility, `cagents chat release FULL-CHAT-ID --yes`
explicitly requests release. The CLI obtains a fresh identity proof and the
daemon checks it again before changing anything. A changed daemon, successor
actor or snapshot generation invalidates the proof. Release drops a resident
handle and its cached transcript; it does not delete saved conversations. A
completed writer holds no slot, so releasing one frees memory rather than
capacity. There is no bulk cleanup, and
nothing is released automatically; [making room](#making-room) only stops a
provider. After capacity becomes available, retry the blocked pane's normal
start or reconnect action.
