# Offline chat composer validation

For how fixtures fit together and how to add a behaviour, see [Fixtures](fixtures.md).

`tests/fixtures/chat-composer-claude.sh` is a fake Claude stream-json executable
for native UI checks. It requires `jq` and bash 5 (on macOS, a newer bash than
`/bin/bash` ahead of it on `PATH`), makes no network requests, and uses a
synthetic account. Its model is named **Fixture Claude**, so a
screenshot of it can't pass for a real provider. Without further files its
composer has everything a real one shows by default: the account with its
usage, the model with its effort levels, the permission mode, and how much of
the context is used. It advertises asynchronous
message support, holds its first
turn busy, acknowledges queued-message removal, and settles on interrupt.
Later turns complete immediately. Busy messages stay queued while the first
turn holds; they start only once it ends by itself (see
`fixture-first-turn-seconds`) or makes way for Send now.
The permission picker can read `get_settings` both idle and during a turn:
the fixture returns an empty effective settings object and no rule sources,
matching its default permission setup. Reading settings keeps the turn active;
this does not simulate editing permission rules or inherited configuration.
As Claude Code does, the fixture refuses `bypassPermissions` unless its process
was launched in that mode, so choosing it restarts the process once the chat is
at rest.

In a terminal pane, such as one a native chat returns to, the same `claude`
runs [`tests/fixtures/claude-terminal.js`](../tests/fixtures/claude-terminal.js)
under `node` instead, which `native-evidence` installs beside it. That
handoff happens when the terminal is the standard input and output and no
`-p`, `--print`, `--input-format` or `--output-format` is given. Run under
node, as an npm installation of Claude Code is, cagents recognizes and
observes the terminal as Claude. `--resume ID` shows that saved conversation's
last messages, or exits 1 if it has none. A bare `--resume` lists the
project's saved conversations to pick from. `/clear` switches to a new
conversation that has no transcript until its first message. Like Claude
Code, it publishes the conversation it holds in `sessions/PID.json`, so
cagents' recovery hint follows `/clear`. Any other line is a prompt that
gets an invented reply in the transcript.

`claude PROMPT` starts on that prompt. When `fixture-terminal-turns.json` in
the config directory holds a turn for it, the terminal takes the turn's
`title`, as Claude Code names it after its task, and the pane draws its tool
calls, diffs and prose, then either a working spinner or, for a turn with a
`permission` entry, a permission prompt. The turn holds until the process
ends, and `sessions/PID.json` reports it busy, then waiting at the prompt, as
Claude Code's `claude agents --json` census does; the fixture answers that
census too, which is how cagents reads a Claude terminal's working and
waiting state. The [website scene](fixtures.md#the-website-scene) uses this
for its `terminals` capture.

From a shell without a desktop session, such as plain SSH,
[`scripts/native-evidence`](development.md#native-evidence) sets up this environment;
you still open the project and start the conversation. From a session cagents
hosts, add `--remote fw16` to run it on the build host
([Native evidence from a cagents session](development.md#native-evidence-from-a-cagents-session)).
By hand, use a new directory beneath the repository's ignored `.worktrees/` for every
run. Keep its HOME, XDG data/config/cache, daemon runtime, and project isolated
from the development application you normally use. For example, from the
checkout being validated:

```sh
fixture_root="$PWD/.worktrees/chat-composer-fixture"
fixture_runtime=$(mktemp -d "$XDG_RUNTIME_DIR/composer.XXXXXX")
mkdir -p "$fixture_root"/{home/.claude,home/.codex,data,config,cache,state,bin,project}
touch "$fixture_root/.cagents-fixture-root"
ln -s "$PWD/tests/fixtures/chat-composer-claude.sh" "$fixture_root/bin/claude"
git init --initial-branch=main "$fixture_root/project"
```

Run the UI through `scripts/run-development`. Prefix both the
runner and every CLI command with the same fixture environment:

```sh
fixture_env() {
  if [ "${CAGENTS_AGENT_AUTHORITY+x}" ]; then
    printf '%s\n' 'This fixture requires a genuine User shell; inherited agent authority was not modified.' >&2
    return 77
  fi
  env HOME="$fixture_root/home" XDG_RUNTIME_DIR="$fixture_runtime" \
    CLAUDE_CONFIG_DIR="$fixture_root/home/.claude" CODEX_HOME="$fixture_root/home/.codex" \
    XDG_STATE_HOME="$fixture_root/state" \
    XDG_DATA_HOME="$fixture_root/data" XDG_CONFIG_HOME="$fixture_root/config" \
    XDG_CACHE_HOME="$fixture_root/cache" PATH="$fixture_root/bin:$PATH" \
    CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" \
    RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" "$@"
}
fixture_env scripts/run-development --debug --log-file "$fixture_root/ui.log"
```

Keep the existing Cargo target/cache configuration when using a worktree; do
not start another build while the runner builds its matched executables. Start a nested
Niri session with `niri-harness start --name composer --root "$fixture_root/niri" --no-window-wait -- sh -c WRAPPER`,
where `WRAPPER` is a shell command that runs the fixture runner script. Before replacing
`XDG_RUNTIME_DIR`, convert the inherited relative `WAYLAND_DISPLAY` to an
absolute path (`$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`). Keep the inherited
`NIRI_SOCKET`, and use only this owned nested session for input and screenshots.
The runtime directory needs a short path because Unix sockets have a path-length
limit; keep it under the original XDG runtime directory rather than the checkout.

After the UI starts, use its newly built `cagents` CLI under the fixture
environment to create the project and synthetic agent:

```sh
fixture_cli="${CARGO_TARGET_DIR:-$PWD/target}/dev-runtime/cagents"
fixture_env "$fixture_cli" project open "$fixture_root/project"
fixture_env "$fixture_cli" --json agent spawn --provider claude --model haiku --surface chat \
  --repository "$fixture_root/project" \
  --prompt 'Can you investigate why the Kaggle submission failed?'
```

Open the resulting chat in the UI and check:

1. Enter a message and choose the **Steer** icon; hover its queued timing icon
   to confirm next-step delivery.
2. Enter a long URL and choose the **Queue** icon; hover its timing icon to
   confirm next-turn delivery. Its preview truncates within the available width
   without hiding its actions.
3. Capture the busy composer, including a separate unsent draft.
4. Recall a queued message with the **Edit** pencil; confirm its text moves into the
   composer and its queued entry disappears. Queue it again if needed.
5. Remove every queued entry, then click the **Stop** icon. Confirm the composer returns
   to its idle send state. Clear the draft and capture that state.
6. Repeat the queued-state checks at a narrow window width, including keyboard
   focus and the split composer toolbar.

Store screenshots under `docs/screenshots/` for PR evidence. Stop the owned
nested session, close its synthetic agent, and stop only its isolated daemon
when finished. The fixture directory can then be removed.

The daemon removes `CAGENTS_*` variables from a provider's environment, so
optional fixture behaviors are switched on by files in
`$fixture_root/home/.claude`, the fixture's Claude config directory. The
reply and error files are read for every prompt; the others take effect from
the provider's next start.

To reproduce resume branching, write an earlier main record's UUID to
`fixture-resume-parent`. Each resumed provider then continues from that record,
keeping the existing transcript and its full turn counter. Remove the file to
resume from the last record again. A missing or private record is refused.
This exercises transcript history and reopening; it does not reproduce why a
live Claude Code process chooses an earlier parent.

To check how an answer renders, copy a Markdown file to `fixture-reply.md`.
Each later turn answers with that file's contents instead of the default
sentence, so replacing the file changes the next answer. A few turns with a
long file give a transcript long enough to scroll.

`/btw` side questions are answered at once, during a turn too, and never
written to the transcript. The default answer repeats the question and counts
the earlier side questions sent with it. `fixture-side-answer.md` replaces it
with that file's Markdown, `fixture-side-error` has Claude refuse with the
file's text, and `fixture-side-seconds`, holding a whole number such as `5`,
delays the answer that long so the waiting card can be seen.

Asked to title the conversation, the fixture answers with the text of
`fixture-title` and adds it to the transcript, as Claude Code does. Without
that file it has no title to give.

Create `fixture-stream-reply` to send that answer in text deltas before its
final record. Its first line may hold the delay between deltas in seconds
(default `0.25`), and its second line the characters per delta (default
`16384`). `0.03` and `24` approximate a live provider's streaming rate, so
several fixture agents give a realistic concurrent load. While streaming,
control requests still take effect and additional prompts receive the usual
queued lifecycle. Interrupt stops the stream and settles the turn without
recording an answer that was never fully sent. As Claude Code does, it records
the stop: a rejected result for each call still open, then the user record
`[Request interrupted by user]` (`… for tool use]` after a call), and ends the
turn with an `error_during_execution` result. Closing stdin finishes the
finite reply. The fixture requires Bash for timed input reads; `python3
tests/chat_composer_streaming.py` checks this duplex protocol without the app
or a live provider.

For provider failure checks, write a diagnostic such as `Failed to
authenticate: OAuth session expired and could not be refreshed` to
`fixture-image-prompt-error`. Any prompt containing an image then settles with
that error before any reply. One Send of text plus images must show one failure
notice.

To check a refused sign-in, write Claude Code's words for one, such as `Failed
to authenticate: this login reached its time limit and cannot be renewed. Run
`claude auth login` to sign in again`, to `fixture-login-refused` in the
account's home. Every prompt then fails with them, marked with the
`authentication_failed` code and kept in the transcript, and usage requests
and account checks are refused the same way. `claude auth login`, which
**Sign in again** runs, takes two seconds, or as many as
`fixture-login-seconds` says, and removes the file; while the home holds a
`fixture-login-fails` it fails instead and leaves the file. Give the account a
`fixture-usage.json` too, so that the check after signing in has an answer to
go by.

To check how a conversation reads after cagents declines one send, write the
name of a [delivery outcome](../src/chat/failure.rs), such as `CROWDED_INPUT`
or `UNAVAILABLE_INPUT`, to `.cagents-fixture-refuse-input` in the fixture
`HOME` (not the provider's home): `scripts/native-evidence env sh -c 'echo
CROWDED_INPUT >"$HOME/.cagents-fixture-refuse-input"'`. A debug build refuses
the next request to Claude, whether a message, an answer, a stop or a setting
change, with that outcome before sending anything, then removes the file, so
the request after it goes through. Production's own refusals usually come with
more: an unavailable conversation's process has also stopped, which this
fixture does not reproduce.

To see a send while it is still on its way, write a number of seconds, up to
8, to `.cagents-fixture-delay-input` in the fixture `HOME`:
`scripts/native-evidence env sh -c 'echo 5 >"$HOME/.cagents-fixture-delay-input"'`.
A debug build holds the next request to Claude that long before admitting it,
then removes the file. With `.cagents-fixture-refuse-input` as well, the
request is held and then refused, as a send that fails after a wait is.

To see a send whose outcome is unknown though it went through, as on a
heavily loaded computer, write a number of seconds, up to 60, to
`.cagents-fixture-late-acknowledgement` in the fixture `HOME`:
`scripts/native-evidence env sh -c 'echo 25 >"$HOME/.cagents-fixture-late-acknowledgement"'`.
A debug build runs the next request to Claude as usual, but confirms it only
that long after taking it, then removes the file. Past the ten seconds the
application waits, the send reads as not confirmed while the message is
already in the conversation. Combine it with
`.cagents-fixture-unanswered-reads` below to keep the conversation from
showing the message meanwhile, as a loaded helper also does.

To see how a conversation reads when Claude stops answering for a while, as
it can on a heavily loaded computer, write a number of seconds, up to 120, to
`.cagents-fixture-unanswered-reads` in the fixture `HOME`:
`scripts/native-evidence env sh -c 'echo 40 >"$HOME/.cagents-fixture-unanswered-reads"'`.
A debug build then leaves every transcript read, and every request for the
conversation's state, unanswered for that long, and
removes the file. A read made during that time waits until the time is up,
then goes through, or fails like a read Claude never answered if its deadline
comes first. Showing the chat again, or anything new in it, makes a read.

To check where a failure is drawn after delivered work, write a diagnostic to
`fixture-delivery-error` instead. Every prompt then gets a reply, a background
command's completion notice, a follow-up, and that error. The notice must
appear once, after the follow-up.

To check recovery after the provider dies mid-turn, as when the system runs
out of memory, create `fixture-stop-on-prompt`. The next prompt gets the start
of an answer, then the provider kills itself with SIGKILL; the file is removed
first, so a resumed provider answers normally. Create an empty
`fixture-launches` as well to record each provider start: a line holds the
conversation ID it resumed, or `new`. After pressing **Resume chat**
on the stopped card, the file ends with exactly one line naming the
conversation that stopped, and no prompt is sent until you send one.
To see a resume that fails, create `fixture-fail-resume` too: the next
resumed start exits before it answers, and the card offers **Try again**. The
file is removed first, so pressing it resumes normally.

With `fixture-stop-without-record`, the fixture acknowledges Stop and ends the
turn with a success result. Its saved transcript contains no stop record.

With `fixture-stop-without-reply`, Stop yields an abort result and the provider
stays connected. The turn ends with a diagnostic after the acknowledgement
deadline. Add `fixture-session-idle` to send an idle frame after the result.

Claude Code 2.1.325 can fold a message steered into a turn (priority `next`)
into that turn as it is stopped, without saying the message started; only its
answer to the Stop, which no longer lists the message as queued, says so. To
reproduce this, create `fixture-stop-takes-steers`: a Stop that cuts a turn
short records each `next` message it holds in the history, ahead of the stop
record. To have the answer come late, write seconds, such as `4`, to
`fixture-stop-answer-seconds`: the stop record comes first, the answer that
long after it, then the turn's result. Nothing else is read meanwhile. The
file is read when a Stop cuts a turn short, and anything but seconds then
makes the provider exit with status 2. The courier
scene's `stopped` case uses both to show a peer message going in above the
"You stopped this turn" notice after the notice has appeared.

Claude Code 2.1 reports `session_state_changed` `idle` once a turn has
settled. Create `fixture-session-idle` to send that frame after a main
turn's reply or stop settles it. A turn stopped with **Stop** must
still read **Stopped** once the idle frame arrives.

A resumed transcript may be damaged, as a crash leaves one. The provider
skips each line that isn't a JSON record, as Claude Code does. It then
goes on from the last record with a UUID it could read, a simplification: Claude Code
follows the `parentUuid` chain to its leaf. A last line cut short without a newline
is ended first, so the next record starts its own line.

A prompt of exactly `/compact` compacts the conversation as Claude Code
does: the stream gets a `compact_boundary` and the summary, and the history
gets a boundary that starts a new parent chain, linked back to the earlier
turns only by `logicalParentUuid`, then the summary and the command recorded
as one run in the terminal, with its output. To offer **Compact** in the composer,
advertise the command in `fixture-commands.json`, such as
`{"commands":[{"name":"compact","description":"Compact"}]}`. Its `skills`,
names or `{"name", "description"}` objects, are listed among the commands
unmarked, as Claude Code lists skills, so the composer offers them as skills;
the commands are marked as Claude Code's own. Reopen the
conversation afterwards to check that the turns before the compaction are
still there, followed by **Context compacted** with the summary inside.

For tool disclosure checks, create `fixture-verbosity`. Each turn emits a
streamed MCP call with a large prompt, a Skill call, a failed MCP call, and a
multiline Bash command. It records complete tool inputs and results in the
synthetic provider history, so the same transcript can be reopened.

In the native chat, expand the activity group and check that the closed MCP
row says `src/app.rs`, the Skill row says `writing-copy`, and neither shows
internal framing. The failed `private.txt` step must retain `Permission denied`.
The shell preview must show `cat <<EOF` without its heredoc payload. Expand
individual steps and verify their complete Input/Output remains selectable
and copyable. Collapse them while the first turn is still busy, stop that
turn, and reopen the saved chat; compare the completed and restored content.
The fixture represents a reproducible payload path, not a captured user
conversation or evidence about the provider's answer prose.

For subagent checks, create `fixture-subagents` before spawning the agent
(`touch "$fixture_root/home/.claude/fixture-subagents"`). Each turn starts
five Agent calls before its answer: Scout keeps working in the background,
Planner hits a rate limit in the background, Builder fails, and two unnamed
Explore agents finish. Open the pane's inspector: its Agents section lists
Planner and Builder under what needs attention, then Scout, then the two
Explore agents, each with its state's glyph, and its count reads 2. Hovering
a row shows its state and task; pressing it opens that agent's transcript
under a header whose "Back to the conversation" (or Escape) returns. A live
agent's Stop, on its row or its header, ends just that agent.

Select Builder from its row. The first turn stays busy, so stop it before
sending another prompt: because Stop also ends Scout and Planner, the first
press only asks, and a second press within a few seconds confirms. The
fixture then reports both as stopped. To see a Stop that leaves them at work,
put `2.1.323` in `fixture-claude-version` before the chat starts: one press
stops the turn, and Scout and Planner keep running. The next prompt starts five more
agents, numbered after the first ones (Scout 2, Planner 2, Builder 2,
Explore 3 and Explore 4); Builder keeps its number and stays selected, and
the finished agents fold behind "N finished" once there are more than three.
Rows hold still while the pointer rests on the section and settle when it
leaves. The scene covers Claude's Agent calls only; it does not exercise
Codex nicknames.

To check Send now, create `fixture-send-now`. Each turn's init then advertises
`interrupt_send_now_v1`, as Claude Code 2.1.296 does, so a prompt sent during
the busy first turn shows **Send now** at the end of its row (**Send all now**
beside the queue heading for several). Pressing it sends the interrupt with
`send_now` and the first queued message's UUID. The file's first line is the
fixture's answer: `delivering` (the default) ends the busy turn as a success
cut short (`terminal_reason: aborted_streaming`) without stopping subagents,
then replays every message still queued into one new turn that answers and
completes them; `stopped` records the stop as an interrupt does, then starts
the queue the same way; `nothing_waiting` leaves the turn running and the queue
where it is; `lost` ends the turn as `delivering` does, then goes idle without
starting what was queued and refuses to give it back, as when Claude Code loses
a message. With a question or permission request open, `lost` becomes `stopped`,
and during a compaction `delivering`; both then send the queue. The second line is the seconds to wait after answering before the
turn makes way (default `0`), so the queue's "Sending now" state can be seen. A
message taken back before the press is not sent. `python3
tests/chat_composer_provider.py` checks each answer without the app.

To check a Send now that waits on a compaction, also create
`fixture-compaction`. The turn that starts the queue after a Send now then
first compacts the conversation by itself, as Claude Code does when the context
is over its limit: it reports the `compacting` status and holds until
`fixture-release.compacted` exists in the config directory (or for five
minutes). The queue reads "Waiting for compaction" in place of **Send now** and
explains the wait on hover, and the status line says Claude is compacting.
Touching the release file writes the boundary and its summary, clears the
status, and starts the queued messages together. Delete the release file before
a later Send now that should compact and hold again. The first line of
`fixture-compaction` chooses the outcome: `success` (the default) or `failed`,
which clears the status with Claude Code's `compact_result: failed`. A Stop
while it holds ends the turn and its queued messages. With `fixture-send-now`
set to `stopped`, the first press stops the busy turn, as in the reported case,
so its "You stopped an earlier turn" marker sits above the compaction.

For a chosen set of tool calls, write `fixture-tools.jsonl`: one call per
line, as `{"name":"Bash","input":{"command":"cargo test","description":"Run
the tests"},"result":"error[E0308]: mismatched types","is_error":true}`.
Every turn emits each call and its result in order, before its answer, and
records them in the synthetic history like the other behaviors.

To see a command the computer stopped for running out of memory, give a
call's line `"out_of_memory":true`, as `{"name":"Bash","input":{"command":"cargo
build"},"result":"Killed","is_error":true,"out_of_memory":true}`. After the
call, the fixture runs a real command that waits to be moved to a cgroup of
its own, limits that cgroup to 32 MiB and writes past it, so the kernel ends
it and cagents reports the stop while the turn goes on. Outside a cagents
process scope, such as a provider started by hand, the command ends at once
and nothing is reported.

Claude Code's permission settings answer with no rules. To stand for a
settings file edited while the app runs, write `fixture-permission-settings.json`
in the config directory as the whole `get_settings` answer, such as
`{"effective":{},"sources":[{"source":"projectSettings","settings":{"permissions":{"allow":["Bash(npm test)"]}}}]}`.
It is read on every request, so an open permissions picker shows the change
the next time the app reads its settings: when the picker opens, or when the
window is returned to while it is open.

To show a call Claude Code's permission check blocked, give its line
`"denied"` with the reason, as `{"name":"Bash","input":{"command":"git
push"},"denied":"Pushing needs your approval"}`. The call then fails with that
reason in place of any `"result"`, and Claude Code's `permission_denied`
advisory reports it before the result, as auto mode's classifier does. The
footer shows "Bash blocked" with the control that resolves blocked
permissions, which opens the permission picker on its Blocked page. Like
other system frames, the advisory is live only: the synthetic history records
the call and its failure, not the advisory.

To show a plan waiting for approval, write the plan's Markdown to
`fixture-plan.md`. Every turn then plans the way Claude Code does: unless the
session is already in plan mode, it calls `EnterPlanMode`, which Claude Code
allows without asking, and reports plan mode. It writes the plan to the config
directory's `plans/`, in a file named after its heading, with `Write`, then
calls `ExitPlanMode` with an empty input, as the model often does, and asks
for the answer only a person may give with the plan Claude Code read from that
file. Approving it reports the mode the answer names, returns Claude Code's
approval text with the plan, and starts on it. Keeping it planning returns the
message as a refused tool result, rewrites the plan with what was asked for
under `## Revised`, and proposes it again in the same turn; the turn's result
lists each refused proposal in `permission_denials`.

For an agent that really does work, put an executable `fixture-work` in the
config directory. Each turn is then that program's: it runs step by step in the
conversation's directory and prints the frames to play, in the form below,
until one ends the turn. The comment above `work_turn` lists what it is given.
[`factory-day.py`](fixtures.md#a-day-of-ten-things-handed-over) uses it.

To replay a provider stream exactly, write `fixture-frames.jsonl`: one
stream-json frame per line, emitted in order on every turn before its answer.
`@TURN@` in any string becomes the turn number, so IDs stay unique across
turns. Assistant and user frames are recorded in the synthetic history; system
frames, such as a background task's `task_started` and `task_notification`, are
live only, as they are from Claude Code. A frame with `"_history": true` is
only recorded, the way Claude Code records a queued notification as a
`queue-operation`. A line `{"_sleep": SECONDS}` pauses the stream, so a running
state can be captured. An assistant frame with `"_streamed": true` has its text
sent in deltas first, at the rate `fixture-stream-reply` sets, so a turn can
stream several messages with tool calls between them. Input that ends during one
cancels the turn. Each turn takes the whole file as it starts, so one file can be
rewritten for the next conversation while earlier ones still replay theirs;
`tests/fixtures/streaming-chats-scene.sh` keeps eight chats streaming that way.
A line `{"_exit": STATUS}` makes the provider exit there with that status, from
0 to 255, mid-turn and without a result, as a crash does. Every turn that reaches the
line exits again: the app doesn't resend the interrupted prompt, but the next
prompt sent after it reconnects replays the same frames. Add `"_once": true` to
exit only the first time a turn reaches that line: the fixture records each
such line's number in `fixture-frames.exited`, so the reconnected provider goes
on, and removing that file arms them all again.

An assistant frame's call to one of cagents' scheduling tools, such as
`mcp__cagents__CronCreate`, is carried out as Claude Code carries it out:
through the MCP server the launch's `--mcp-config` names, which schedules it
in the daemon, and its result follows the call in the stream and the history.
Write no result for it. `tests/fixtures/chat-loop-scene.sh` with
`CAGENTS_LOOP_TOOLS=cagents` schedules a job and a wakeup this way and stops
both from the inspector while a turn runs.

A `control_request` the frames send, such as a `can_use_tool` approval or
question, stays open until the app answers it or the turn settles. To hold
the replay while the request is open, follow it with `_sleep` or `_await`,
or with `{"_answered": true}` to wait for the answer itself, however long it
takes.
A Stop withdraws each request still waiting in the active turn with a
`control_cancel_request` before answering the interrupt, as Claude Code
2.1.296 does. Send now with a queued message also withdraws waiting
requests before replying `stopped`, as observed in Claude Code 2.1.325.
A `nothing_waiting` reply leaves the requests open.

A Stop on an agent the frames started answers as Claude Code 2.1.296 does
for an agent that already sent its notice and is waiting on its own
background work: a `task_updated` frame patching the task `killed`, with no
further notice. `tests/fixtures/waiting-agent-scene.sh` builds a scene on
this: an agent that reports it is waiting, then is resumed, finishes, fails,
is resumed elsewhere, or is stopped from its row in the inspector. Its
`command` scene has the lead leave a build running in the background instead,
and shoots the conversation and the Work board while it runs and once it ended.
`tests/fixtures/message-card-scene.sh` builds another: an agent started in
the background, then messages to it with Claude Code's `SendMessage`, one
short, one long enough to fold, one Claude refuses and one to an agent the
conversation does not list, each answered with the JSON Claude Code returns.

To check model and usage reporting, copy a recorded `initialize` response to
`fixture-models.json`, such as `fixtures/accounts/claude-initialize-models.json`,
the list Claude Code 2.1.296 offered with Fable 5.2. Its `models` replace the
default list, and from the provider's next start each turn's `init` names the
full ID the chosen model resolves to, as Claude Code's does: `opus` runs
`claude-opus-5-5`. The model chosen with `--model` or in the picker is the one
resolved; without either, the conversation starts on the list's `default`
entry, as Claude Code's does. With `fixture-unconfirmed-model` present, the
initialize response and each turn's `init` omit the active model while keeping
the catalog and normal turn activity. Remove it to report the resolved model
on the next turn. The account has used 25% of its five hours and 40% of its
week. To give the account check other figures, write a `get_usage` control
response's inner `response` to `fixture-usage.json`; the account check and
each conversation read it whenever they ask. The context holds 58,000 of the
167,000 tokens it is compacted at. For another amount, write a
`get_context_usage` response to `fixture-context-usage.json`, such as
`{"totalTokens":150000,"maxTokens":200000,"isAutoCompactEnabled":true}`; `{}`
reports none, as an older Claude Code does. To see the
app while a check runs, write a number of seconds, such as `5`, to
`fixture-usage-seconds` as well: the fixture answers that much later, reading
nothing else meanwhile. For reset
consumption evidence, use the [usage reset scene](fixtures.md#usage-reset-evidence),
which keeps these reports and subsequent turn frames in step with its fake
reset state. A live usage change is a
`rate_limit_event` frame in `fixture-frames.jsonl`, such as
`fixtures/accounts/claude-rate-limit-event-fable.json`, which a Fable turn
reported. The login the account check reads is `fixture@example.test` on a
Pro plan; to report another, such as one in an organization, write it to
`fixture-auth-status.json` as below, adding `orgName`.

For multiple synthetic accounts, put an `auth status --json` response in each
account's `fixture-auth-status.json`, such as
`{"loggedIn":true,"email":"account-one@example.test","subscriptionType":"pro"}`.
The fixture reads it from the marked home named by `CLAUDE_CONFIG_DIR`.
Signing in from the app leaves that answer as it is, unless
`fixture-auth-after-login.json` is beside it: `claude auth login` then puts
that one in its place. So `{"loggedIn":false}` in the first and an account in
the second shows an agent that isn't signed in until someone signs in.
Give each account a distinct email so the app treats
the homes as separate sign-ins, and put its usage response in that home's
`fixture-usage.json`. Without an auth file, the fixture keeps its default
`fixture@example.test` identity. Keep all these homes inside the isolated fixture;
never write them into a real provider home.

To hold a conversation's provider at start-up, as a cold start does, create
`home/.claude/fixture-slow-start`. The provider then waits before it reads
anything: the number of seconds on the file's first line, such as `1.5`, or
5 if the file is empty. Anything else makes it exit with status 2 and say so. The app's account check is not delayed. Use this to capture the
starting state, or to check what the app does when a prompt is sent before
the provider answers.

To have the provider acknowledge a message sent during a turn late, as a
stalled one does, write seconds, such as `12`, to
`home/.claude/fixture-queue-seconds`. The provider then says it queued each
such message only that long after it arrives, reading nothing meanwhile.
Anything else makes it exit with status 2. The courier scene's
`COURIER_SCENE_QUEUE_SECONDS` uses this to show a sender's receipt for a
steer it stopped waiting for.

To have the first turn finish by itself, as real work does, write a whole
number of seconds, such as `8`, to `home/.claude/fixture-first-turn-seconds`.
The first turn then stays busy that long, unless it is interrupted first, and
ends successfully, and the next turn then starts every message queued during
it, as Claude Code does. Anything else makes the provider exit with status 2
and say so. Use this to check what happens to prompts and messages that wait
behind an agent's run once that run ends.

Create `home/.claude/fixture-hold-turn` as well to end that turn on a signal
instead: a timed turn whose time is up goes on until the file is removed.
Use this where a test has to see something during the turn first.

Create `fixture-stop-before-queued-turn` to pause after a timed turn ends
with messages queued. A Stop in that gap is acknowledged with the messages
still queued. The fixture then starts the queued turn and keeps it running
so a second Stop can end it.

To see a background command that is slow to stop, write seconds to
`fixture-stop-task-seconds`. A Stop for a task `fixture-frames.jsonl` started
is answered at once, and that long after it the task is reported killed.
Without the file that follows the answer at once. Either way, if the frames
sent a `background_tasks_changed`, the fixture then sends the last one again
without the stopped task.

A request to move a running command to the background, as cagents sends when a
message waits for a long one, is answered with whether `fixture-frames.jsonl`
has that call open. If it has, `fixture-release.backgrounded-CALL` appears, so
a line `{"_await": "backgrounded-CALL"}` holds the frames that move it until it
is asked for.

Create `fixture-keep-queued` to have Claude refuse every take-back, as Claude
Code does when it has already picked the message up. The message stays
queued, and the composer says why it was not taken back.

To have every turn take time, the first included, write a whole number of
seconds to `home/.claude/fixture-turn-seconds`. Each turn then stays busy that
long, unless it is interrupted first, and ends successfully, so prompts queued
behind an agent keep it working. The exception is the turn that takes the
messages the provider itself received during a turn (after a Send now, for
example): it answers them at once. Prompts the daemon holds behind a run reach
the provider one at a time after the run ends, so each of their turns takes
the full time. Anything else makes the provider exit with
status 2 and say so.

While `home/.claude/fixture-turns.jsonl` exists, each turn appends a line when
it starts and one when it ends (`started`, `succeeded` or `interrupted`), and a
`frames` line once it has read all of `fixture-frames.jsonl`, after which
rewriting that file no longer changes what the turn plays. Each line holds the
time, the provider's process ID, the executables of the processes above it, the
conversation, the turn number and the prompts it took. A check can tell from
them which daemon ran a prompt, and when. The file must exist when the provider
starts.

To run a real command, write it as the first line of
`home/.claude/fixture-run-command`, such as `sleep 6001`. Every turn then runs
it as a Bash call in a child of the provider, as Claude's Bash tool does, and
waits for it before answering, reporting its output and exit code. Use this to
check where a provider's commands run and what happens when one is stopped:
from `scripts/native-evidence env`, find the command's cgroup in
`/proc/PID/cgroup`, then stop it as systemd-oomd does, by setting
`user.oomd_ooms` on the cgroup and writing `1` to its `cgroup.kill`.

`home/.claude/fixture-run-once` runs its first line the same way, but only in
the next turn to start, which removes it; that turn runs it instead of
`fixture-run-command`. Agents sharing the fixture configuration can then act
one at a time: write `cagents send SESSION 'Ship it'` there just before giving
the sending agent its turn, and only that agent sends it.

For image preview and viewer checks, copy a PNG to
`"$fixture_root/home/fixture-image.png"` before spawning the agent. Native
launches drop `CAGENTS_*` variables, so the fixture reads the image from its
provider home; `CAGENTS_FIXTURE_IMAGE` overrides the path when the script runs
directly. Each turn then also returns that image as a provider-produced base64
image block, recorded in the synthetic history like other frames. Paste an image into the composer to
cover a user-attached image in the same transcript. Use synthetic images only.

For page cards, `tests/fixtures/artifact-card-scene.sh` has the agent run
`cagents artifact show` on a report in the fixture's project, through
`fixture-run-once`, so the daemon keeps a real copy, beside a refused show of
a Markdown file. It shoots the card, its Open tooltip and menu, and the
window after Open, and logs what the fixture's system opener was handed.

For task-delivery checks, `tests/fixtures/delivery-notices-scene.sh wide` (or
`narrow`, with a session started at 900 pixels wide) opens an invented Claude
transcript containing successful and failed background commands, a Monitor
event, a background agent report and a teammate message. Its shell commands
contain `&&`, `>` and `<`; notification XML escapes them while peer message
bodies retain their literal text. The fixture records the same user frames
for history replay. Capture the closed rows, then expand command details and
the report to check literal output and disclosure. The scene uses only the
native-evidence fixture's provider home and never calls a live model.
