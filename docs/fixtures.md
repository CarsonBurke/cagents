# Fixtures

Fixtures let you run the real app, its daemon and its CLI against invented
data and offline providers, so you can see, measure and screenshot a change
without a person's workspace or a live model. They are maintained like product
code: when one lacks a state you need, is flaky, leaks processes or refuses a
legitimate use, fix or extend it in your PR, and leave it easier for the next
person.

## Which one to use

| You want to | Use |
| --- | --- |
| Before/after screenshots of the native app | [`scripts/native-evidence`](development.md#native-evidence), or with `--remote fw16` from a cagents session |
| Drive the app by hand for a while, or run several at once | [`scripts/run-development --instance NAME`](development.md#parallel-instances) |
| A chat that answers offline, with tools, subagents, errors or crashes | The synthetic Claude provider, [`tests/fixtures/chat-composer-claude.sh`](chat-composer-fixture.md) |
| GitHub availability, project avatars or a worktree's pull request in the sidebar, offline | The fixture's forge, [`tests/fixtures/fixture-gh.sh`](#an-offline-github), switched on by `home/.config/fixture-forge` |
| A saved Claude conversation damaged by a crash and a huge tool output, to resume | [`tests/fixtures/claude-damaged-history.py`](../tests/fixtures/claude-damaged-history.py)` PROJECT`, run in a session's fixture with `scripts/native-evidence env python3 ...`; it writes the transcript under the fixture HOME's `.claude` |
| A chat whose agent writes a bare `#339` meaning another repository's pull request, while the chat's repository has a #339 of its own | [`tests/fixtures/pull-request-reference-scope.py`](../tests/fixtures/pull-request-reference-scope.py), run through `scripts/native-evidence env python3 ...` before starting a Claude chat in the project; its header says what the turn replays |
| A chat whose agent reports a table naming 42 older pull requests by bare number, some as chains, to time how soon they link | [`tests/fixtures/pull-request-reference-table.py`](../tests/fixtures/pull-request-reference-table.py)` [--delay SECONDS] [--trace]`, run through `scripts/native-evidence env python3 ...` before starting a Claude chat in the project; its header says what it seeds |
| A chat whose inspector lists the pull requests and worktrees it worked on | [`tests/fixtures/conversation-work.py`](#conversation-work), run through `scripts/native-evidence env python3 ...` before starting a Claude chat, or an Antigravity or Muse chat prompted with `work` |
| The website's screenshots, in both themes from one state | [The website scene](#the-website-scene) |
| A project of 256 worktrees whose main checkout holds over 80 open chats, some under placeholder titles, for the sidebar and Candidates at scale | `scripts/native-evidence seed --profile busy-checkout`; see [Fixture workspaces](fixture-workspace.md#profiles) |
| Candidates to triage in three projects: filed, filed by nobody, as pull requests in every state, weeks old, and with agents at work on some | [`tests/fixtures/candidates-triage-scene.sh`](../tests/fixtures/candidates-triage-scene.sh), run from a steps file; its header lists its commands |
| The steward queue: an automation that takes it, with items finished, asking, worked on and waiting | [`tests/fixtures/steward-queue-scene.sh`](../tests/fixtures/steward-queue-scene.sh), run from a steps file after `candidates-triage-scene.sh live`; its header lists its commands |
| A Work board of fourteen GitHub projects, optionally with the account's GraphQL quota spent | [`tests/fixtures/work-board-projects.py`](#many-projects-on-the-work-board), run through `scripts/native-evidence env python3 ...` |
| A pull request review read from cache while GitHub is unavailable, with a restored draft line comment | [`tests/fixtures/offline-review-cache.py`](#an-offline-cached-review), run through `scripts/native-evidence env python3 ...` once the app has started |
| A fresh pull request review, with different casing in the Git remote and the forge | [The live review fixture](#a-fresh-review-from-the-offline-forge) |
| A manual automation run whose acknowledgement never reaches the UI | [The one-shot daemon reply marker](#an-accepted-automation-run-whose-reply-was-lost) |
| An automation run that waits for you with a question, for its row in the sidebar | [`tests/fixtures/waiting-automation-scene.sh`](../tests/fixtures/waiting-automation-scene.sh), run from a steps file; its header lists its commands |
| A bot that a script starts again and again in the same chat, with each message its agent was sent | [`tests/fixtures/kept-chat-bot-scene.sh`](../tests/fixtures/kept-chat-bot-scene.sh), run from a steps file; its header lists its commands |
| Three bots at once: one whose next run waits for a command its chat left running, one that asks a question, and one held until an agent slot is free | [`tests/fixtures/bot-rows-scene.sh`](../tests/fixtures/bot-rows-scene.sh), run from a steps file; its header lists its commands |
| An automation pane opening while focus moves to sidebar search | [The delayed pane-open reply marker](#a-delayed-automation-pane-open) |
| The inert draft copy older windows kept beside a pane whose conversation came back with a new proof (#4115) | [`tests/fixtures/stale-chat-copy.py`](../tests/fixtures/stale-chat-copy.py)` TITLE [DRAFT]`, run through `scripts/native-evidence env python3 ...` with the app window closed; it copies the first chat of the channel titled TITLE |
| A draft storage refuses to start because it holds another identity for the pane, on every Send there (#4014) | [`tests/fixtures/foreign-draft-identity.py`](../tests/fixtures/foreign-draft-identity.py)` TEXT`, run through `scripts/native-evidence env python3 ...` with the window open, a few seconds after typing a draft containing TEXT; then press Send |
| A saved Claude conversation the reader steered, to resume | [`tests/fixtures/claude-steered-history.py`](../tests/fixtures/claude-steered-history.py)` PROJECT`, run in a session's fixture with `scripts/native-evidence env python3 ...`; the steer is saved as Claude Code saves one, as an attachment rather than a message |
| A long saved chat for paging backward and forward | [`tests/fixtures/claude-long-history.py`](../tests/fixtures/claude-long-history.py)` PROJECT`, run through `scripts/native-evidence env python3 ...`; 260 numbered exchanges exceed the retained history window |
| Many agents at once: eight Claude chats streaming for ten minutes, three side by side | [`tests/fixtures/streaming-chats-scene.sh`](performance.md#many-streaming-chats); its header lists its commands |
| A busy workspace: thirty chats in five projects beside a long lived installation's, five streaming, five long, and a 6,000-line file with a large change | [`tests/fixtures/busy-workspace-scene.sh`](performance.md#launching-and-opening-in-a-busy-workspace); its header lists its commands |
| Answered Claude exchanges folding under their Worked for line, with a background helper that is still working, Find inside a fold, or a long conversation going on below a reader who has scrolled back: the helper finishing, and messages arriving after a turn they steered, with what moved on screen printed | [`tests/fixtures/worked-fold-scene.sh`](../tests/fixtures/worked-fold-scene.sh)` [reading]`; in a remote `pair`, a steps file containing `CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/worked-fold-scene.sh" reading`. Its header lists its shots |
| A Codex chat that answers offline, with tool rows, subagent errors or terminal escapes | A [Codex peer](#an-offline-codex), installed by `native-evidence start SIDE --codex PEER` |
| An agent at work with prompts another agent queued for it, beside a message of the person's own, and the Stop that leaves them queued | [`tests/fixtures/queued-for-agent-scene.sh`](../tests/fixtures/queued-for-agent-scene.sh), run as the steps file of a `native-evidence pair`; its header lists its shots |
| A chat whose account runs out in the middle of a turn, then every account, so that it waits | [`tests/fixtures/account-continue-scene.sh`](../tests/fixtures/account-continue-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows`; its header says what it sets up and shoots |
| A chat that the person moves to another account while its own still has usage | [`tests/fixtures/account-move-scene.sh`](../tests/fixtures/account-move-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows`; its header says what it sets up and shoots |
| Removing an account a chat ran on: the question, the chat afterwards, and its next message | [`tests/fixtures/account-remove-scene.sh`](../tests/fixtures/account-remove-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows`; its header says what it sets up and shoots |
| New Codex chats choosing between two accounts, or leaving a default whose allowance is spent (`SPENT_DEFAULT=1`) | [`tests/fixtures/account-route-scene.sh`](../tests/fixtures/account-route-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows`; its header says what it sets up and shoots |
| Automations whose account is out of usage: one that names it and waits, one that starts on another account | [`tests/fixtures/automation-account-scene.sh`](../tests/fixtures/automation-account-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows`; its header says what it sets up and shoots |
| An automation's channel deleted while its run waits for usage or for a sign-in | [`tests/fixtures/automation-channel-scene.sh`](../tests/fixtures/automation-channel-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows`; its header says what it sets up, checks and shoots |
| A scheduled run that was missed | [`tests/fixtures/automation-missed-scene.sh`](../tests/fixtures/automation-missed-scene.sh), run from a `native-evidence pair` steps file after `--codex tool-rows --portal gtk`; its header says what it sets up and shoots |
| Real Codex app-server ownership, saved-history loading or socket behaviour | [An isolated real executable](#a-real-codex-in-the-fixture), selected by `native-evidence start SIDE --codex-executable /absolute/path/to/codex` |
| The status bar's phone popover: paired phones, a connected phone, Tailscale up or down, no SSH server | [The phone host marker](#phone-connection-states), `home/.cagents-fixture-mobile-host`, and the fixture HOME's own `.ssh/authorized_keys` |
| A daemon still restoring after an update, or holding its restore for recovery | [The startup recovery marker](#an-update-restore-in-progress-or-held), `home/.cagents-fixture-startup-recovery` |
| A conversation whose restart the update stopped | [The stopped-restart marker](#a-conversation-the-update-stopped), `home/.cagents-fixture-update-stopped` |
| An Oh My Pi chat whose subagents failed with oversized diagnostics, one retained in full and one only as a preview | [The offline OMP peer](#an-offline-oh-my-pi), installed by `native-evidence start SIDE --omp` |
| An offline ACP agent shaped like Antigravity or Muse, with tools, approvals, stops, saved sessions and sign-in failures | [`tests/fixtures/fake-acp-agent.py`](#an-offline-acp-agent) |
| The start of a chat that another chat or an automation started | [`tests/fixtures/chat-beginning-scene.sh`](../tests/fixtures/chat-beginning-scene.sh), run from a `native-evidence pair` steps file; its header lists its shots |
| What chats are called in their tabs, the sidebar and Resume: one asked something longer than a title, an empty one beside it, and Muse conversations, which Muse names with random words | [`tests/fixtures/chat-names-scene.sh`](../tests/fixtures/chat-names-scene.sh), on a side started with `--acp`; its header lists its shots |
| The offer, after an update, to resume conversations whose work it stopped | [`tests/fixtures/update-resume-scene.sh`](#an-update-that-stopped-work-in-progress), which records an ended update over four offline agents and reopens the window |
| An agent's browser pane: a terminal agent in a channel runs `cagents browser open` with its own authority, against pages that show which profile's cookies they were sent, and drives one over CDP with its own endpoint | [`tests/fixtures/agent-browser-scene.sh`](../tests/fixtures/agent-browser-scene.sh), with the app built `--integrated` (CEF by default); its header lists its commands |
| Importing browser logins: two browsers' profiles with several pages of sites, cookies that are skipped, or only a profile that can't be read | [`tests/fixtures/browser-import-profiles.py`](../tests/fixtures/browser-import-profiles.py), run with the fixture's HOME before **Find browsers**, with the app built `--integrated` |
| A device window, connected to a second daemon on the same computer | [The fixture device](#a-device), `fixture-device`, reached through the fixture's offline `ssh` |
| A device with projects and agent histories of its own, for Resume chat in a device window | `native-evidence seed-device fixture-device --profile build-server --seed 5`; see [A device](#a-device) |
| A day of ten things handed to agents: a usage limit, a restart, a conflict, failed checks and two reviewers' "no", until all ten are merged; or ten things spread over three accounts; or ten items in the steward queue | [`tests/fixtures/factory-day.py`](#a-day-of-ten-things-handed-over), run over plain SSH with a matched `cagents` and `cagentsd`; it needs no compositor |
| Test a script's contract without a compositor or Cargo | The stubbed Python suites in `tests/*.py`, such as `tests/native_evidence.py` |

From a terminal or chat that cagents hosts, your shell carries
`CAGENTS_AGENT_AUTHORITY`. Fixtures that need a genuine User shell refuse it
with exit status 77; never unset, strip or forward it to get past that. Run
them on the build host instead: `scripts/native-evidence --remote fw16 ...`
does every step over SSH, whose login carries no authority, and brings the
screenshots back. See
[Native evidence from a cagents session](development.md#native-evidence-from-a-cagents-session).

## How the pieces fit

A native-evidence session is a stack of isolated layers, each owning its own
directories, so nothing reaches the real desktop, daemon or provider config:

1. **Task directory** (`~/.local/state/cev/TASK`): one per comparison. It
   holds both sides' built executables (`target-before`, `target-after`), the
   fixture data, logs and `shots/`.
2. **Fixture** (`TASK/fixture`): the app's HOME and XDG directories, a
   project repository, and `bin/` with the synthetic `claude`, a `gh` that
   fails until [switched on](#an-offline-github), a `curl` that always
   fails, an `ssh` that reaches only the [fixture device](#a-device), an `xdg-open` that records each link the app opens in
   `state/opened-urls` rather than starting a browser and, for a session
   started with `--codex`, an [offline `codex`](#an-offline-codex), or an
   explicitly selected
   [real executable](#a-real-codex-in-the-fixture). The fixture is mode 0700. `save-seed` keeps it as the data every later start restores,
   so both sides open the same workspace.
   Restoring a seed keeps existing provider homes and transcript files in place,
   including read-only files. Updated files regain the seed's saved permissions;
   fixture symlinks are not followed when preparing files for restoration.
3. **Compositor**: KWin's virtual backend, with its own HOME, hosting a nested
   niri session that `niri-harness` drives (`drive observe`, `drive click`,
   `shot`).
4. **App**: the side's `scripts/run-development`, started from
   an empty environment. Until its window appears, its `cargo` only accepts
   what `build` compiled, so a session never compiles under the native lock.

`stop` ends all of it: the daemon first, then every process whose environment
names the task's runtime directory or fixture HOME, which is the proof that it
belongs to the task.

## A long paged chat

On the build host, run this in a native-evidence session before opening the
saved conversation:

```sh
scripts/native-evidence env python3 "$PWD/tests/fixtures/claude-long-history.py" \
    "$CAGENTS_EVIDENCE_TASK/fixture/home/project" --tool-bytes 4194304
scripts/native-evidence cli project open "$CAGENTS_EVIDENCE_TASK/fixture/home/project"
```

Choose **Resume chat** from the new-tab menu and open **History paging
checkpoints**. Its 260 numbered exchanges include a 4 MiB Bash result every 32
turns, numbered line by line. Each is one command row whose expanded output
shows its first and last lines, with a line between them saying how much is
left out, and whose Copy takes the whole result. Page backward past several of
them, then wheel downward to check that newer history loads as you reach it.
Check that the visible checkpoint stays anchored when the next page arrives.
No provider command is executed.

`--final-bytes N` makes the last answer N bytes of numbered lines, such as
`4194304`, longer than the transcript keeps loaded at once. Opening the
conversation shows that answer's end; scroll up within it and back down to
check that the end stays loaded and the conversation's newest lines are still
there.

To check bare fences and tables in the same long answer, seed a second chat
in that project:

```sh
scripts/native-evidence env python3 "$PWD/tests/fixtures/claude-long-history.py" \
    "$CAGENTS_EVIDENCE_TASK/fixture/home/project" --turns 129 --final-bytes 7900000 \
    --bare-fences --tag bare --title "Bare fenced report"
```

The tag gives this chat its own saved session. Resume **Bare fenced report**
at the end of the conversation, then page back through the answer. The code
comments should stay inside code blocks, and the report tables should keep
their column headings.

Omit `--tool-bytes` for ordinary completed prose. `--scale 64` increases the
paragraph count enough to exercise provider history paging with prose alone.
`--untitled` leaves out the conversation's name and `--first-prompt TEXT`
replaces the first checkpoint, for a channel that only its first prompt can
name, which lies outside the loaded window.
`--working 16` gives each exchange 16 commands, each with the hook records
Claude Code writes around a tool call, and a one-line answer. A saved page of
100 records then holds about two exchanges, as in an agent's long working
session, so opening the conversation shows whether the transcript fills its
window from further pages without the reader asking.
`--find-matches` puts "linker" and "memory" in 7 of the person's messages, 9
answers and the output of 37 commands, over the last few days. Open Find in
the chat and type `linker memory`: the list has the 16 messages, newest first,
and its last line offers the 37 in commands and their output.
The generator writes under `HOME/.claude`; always run it through
`native-evidence env`, which supplies the private fixture HOME. Stop and
`save-seed` after setup to reuse exactly the same conversation on both sides.

## Conversation work

A chat pane's inspector lists the work its conversation did: the pull
requests it created, pushed, edited or updated, the worktrees it edited, and
the pull requests it only mentioned. The daemon reads these from the
provider's own transcript and asks the forge about each.
[`tests/fixtures/conversation-work.py`](../tests/fixtures/conversation-work.py)
prepares a fixture so that the next Claude chat there has all of them. Run it
in a session before starting the chat:

```sh
scripts/native-evidence env python3 "$PWD/tests/fixtures/conversation-work.py"
```

For a chat in a window on [the fixture device](#a-device), add
`--device fixture-device`: the project is then `devices/fixture-device/home/project`,
made if missing, and the provider's frames go in the device's home. The forge
is the fixture's one, so its pull requests then head the device project's
commits rather than this computer's. Open that project on the device before
starting the chat there.

It adds five worktrees of the fixture project under `.worktrees/`, gives the
project the remote `https://github.com/octo-org/fixture-app`, turns the
[forge](#an-offline-github) on with seven seeded pull requests, and writes
[`conversation-work/frames.jsonl`](../tests/fixtures/conversation-work/frames.jsonl)
as the provider's `fixture-frames.jsonl`, with this fixture's paths. Its turn
replays Claude Code `Edit` and `Bash` calls and their output, in the shape
Claude Code records them:

| Work row | What the transcript did | Forge state |
| --- | --- | --- |
| #41 Key the response cache by locale, **Created**, worktree `fix/cache-key` | edited it, committed, pushed and ran `gh pr create`, then left a test uncommitted | open; checks build passed, lint failed, test running |
| #38 Bound the retry budget, **Pushed**, worktree `feat/retry-budget` | edited it, committed and pushed its branch | open, approved, every check passed |
| #44 Count cache misses per locale, **Pushed**, worktree `feat/cache-metrics` | edited it, committed and pushed its branch | merged after `main` was merged into it on GitHub, so its head there is not the worktree's commit; the worktree is shown on its row |
| #35 Drop the legacy cache flag, **Updated** | `gh pr merge 35` | merged; the project never fetched it |
| `docs/locale-notes`, a worktree with no pull request | edited `docs/locales.md`, uncommitted | |
| #47 Page the archive by number, **Edited**, worktree `pr-47-rework` | read it with `gh pr view 47`, added a worktree on a new local branch `pr-47-rework` from its head, edited and committed there without pushing | open, octocat's; its head is the worktree's parent, so the row marks commits not pushed to it |
| #12 and #29, **Mentioned** | named by URL and by `#29` in prose | merged; closed |

All but the mentioned ones can be reviewed: pressing one's row opens it in a
pull request pane, with its files from the forge and its commits fetched by
Git. The project's remote is still github.com, but its Git transfers go to
`fixture-app.git`, a repository beside the project, through a `url.*.insteadOf`
in the project's own configuration. `main` there has #35 and #44, which the
project hasn't fetched. As on GitHub, each pull request records the commit
`main` was at when it was last pushed to or merged: `main` is still there for
#41, and has moved on for the others.

Every Claude turn in the fixture replays the same frames until
`home/.claude/fixture-frames.jsonl` is removed. Running the script again
rewrites the seeds and frames and keeps the worktrees. Run it again with
`--author-pushed` to have octocat push to #47 from elsewhere: its head becomes
a commit the project has not fetched, so the #47 row also marks commits not
pulled here, and keeps its worktree. That commit is nowhere, so #47 can't be
reviewed then. Commit IDs differ between sessions, since the fixture project's
first commit does, so the pushed range in the retry-budget output differs
between Before and After.
Add `--merged N` (up to 110) for a long list: the turn also opens and merges N
more pull requests, #100 onwards, so the Work section folds them.
Add `--prompt TEXT` to have only a turn whose prompt has TEXT in it replay the
work, for a chat whose agent does it.
[`tests/fixtures/inspector-started-scene.sh`](../tests/fixtures/inspector-started-scene.sh)
starts such an agent and shoots the chat's inspector.
`host::work::transcript::tests` checks that the daemon reads from these frames
the pull requests, branches and edited directories the table names, with
their relations.

Add `--survey` for a chat that names many of other people's pull requests at
once: the turn answers with a table of 20, some among the fifty newest, which
the window lists itself, and some older, which link by number alone until
the inspector's list names them. Every one should become a link, with the
inspector open or closed.

An Antigravity or Muse chat can replay the same turn. Start the session with
`--acp`, run the script, then send the chat a prompt that contains the word
`work`. The offline ACP agent reports each step the way Antigravity does: a
shell command with its output, or an edit with its diff. The daemon reads
the chat's work from cagents' own record of the chat, not from a transcript
file. `host::work::items::tests` and `chat::runtime::store::unread::tests`
check that reading.

Mentioned pull requests are listed only once the **Mentioned pull
requests** setting is on; it is off by default.

To see the list arrive late, set a [forge delay](#an-offline-github) of
3 seconds right after preparing the fixture, before the project is opened, so
the app knows none of its pull requests yet; the turn's replay asks GitHub
nothing. The inspector then shows only Source control for several seconds
before Work appears below it, and since every `gh` call waits, the settled
list takes a minute or two. The steps below capture that loading frame
(`work-loading`), the settled list (`work-populated`) and the list with
Mentioned expanded (`work-mentioned`), then remove the delay. The inspector may
already be open when the chat opens, so they toggle it only when it is not:

```sh
# List mentioned pull requests too; the setting is off by default.
evidence drive key ctrl+comma >/dev/null
evidence drive wait 'Interface size' --timeout 15 >/dev/null
# OCR splits the search field's placeholder unpredictably; its icon sits at its left.
search=$(evidence drive --json observe | python3 -c '
import json, sys
runs = json.load(sys.stdin)["runs"]
field = min((r for r in runs if "earch" in r["text"] or r["text"].strip() == "settings"), key=lambda r: r["y"])
print("{},{}".format(round(field["x"] + field["width"] / 2), round(field["y"] + field["height"] / 2)))')
evidence drive click "$search" >/dev/null
evidence drive type Mentioned >/dev/null
evidence drive wait 'Mentioned pull requests' --timeout 10 >/dev/null
evidence drive click 'Mentioned pull requests' >/dev/null
# Settings are saved in the background.
evidence env sh -c 'for _ in $(seq 10); do grep -qsx "show_mentioned_pull_requests = true" "$XDG_CONFIG_HOME"/cagents-development*/settings.toml && exit 0; sleep 1; done; exit 1'

evidence env python3 "$tool/tests/fixtures/conversation-work.py" >/dev/null
# From here GitHub answers 3 s late, so nothing about the project's pull
# requests is known before the inspector opens; the replay asks GitHub nothing.
evidence env sh -c 'echo 3 >"$CAGENTS_EVIDENCE_FIXTURE/home/.config/fixture-forge-delay"'
evidence cli project open '{fixture}/home/project' >/dev/null
channel=$(evidence cli --json channel spawn --repository '{fixture}/home/project' --title 'Locale cache work' |
    python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["channel"]["id"])')
evidence cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository '{fixture}/home/project' --channel "$channel" \
    --prompt 'Key the response cache by locale, finish the retry budget and land the legacy flag cleanup.' >/dev/null
# The turn has replayed once its answer is in the transcript.
evidence env sh -c 'for _ in $(seq 60); do grep -qs work-answer "$HOME"/.claude/projects/*/*.jsonl && exit 0; sleep 1; done; exit 1'

# Open the chat from its sidebar row, by one word of its title.
evidence drive wait 'Locale' --timeout 30 >/dev/null
evidence drive click 'Locale' >/dev/null
evidence drive wait 'Picking' --timeout 30 >/dev/null
evidence drive hover 1,1 >/dev/null
# Open the pane's inspector (Alt+I) unless it already is.
observed=$(evidence drive observe)
if ! grep -Eq 'Source control|Work [0-9]' <<<"$observed"; then
    evidence drive key alt+i >/dev/null
fi
evidence shot work-loading
grep -q 'Bound the retry budget' <<<"$(evidence drive observe)" &&
    echo 'warning: the Work list may have been in place for work-loading' >&2
# Rows arrive one lookup at a time; with every answer 3 s late the settled
# list takes a minute or two.
evidence drive wait 'Bound the retry budget' --timeout 180 >/dev/null
evidence drive wait 'Mentioned 2' --timeout 120 >/dev/null
sleep 3
evidence shot work-populated
evidence drive click 'Mentioned' >/dev/null
sleep 1
evidence drive hover 1,1 >/dev/null
evidence shot work-mentioned
# A seed saved after this should not keep GitHub slow.
evidence env sh -c 'rm -f "$CAGENTS_EVIDENCE_FIXTURE/home/.config/fixture-forge-delay"'
```

`$tool` is the checkout `pair` runs its tool from, which must contain this
script. The seeded chat is a live conversation, so it needs no saved seed; a
`save-seed` after the turn keeps its worktrees and forge, but the chat itself
reopens only while its provider home is the seed's.

## A scoped UI caller

Add `start SIDE --ui-scoped-fixture`, or pass `--ui-scoped-fixture` to a remote
`pair`, to exercise permission refusals in the actual UI. The option starts
the fixture's daemon as User, then adds the hardcoded invalid synthetic
`native-evidence-invalid-session` authority only to the UI runner's environment.
It accepts no credential value and forwards no caller authority. `env` and
`cli` commands retain User authority so a scene can seed its private data.
A later `start` without the option removes that selection; `relaunch` keeps
the current session's selection.

Run it through `--remote fw16` from a hosted session. The ordinary inherited
authority refusal still applies before fixture setup. This fixture tests a
rejected synthetic caller, not the permissions of a valid hosted session.
It uses the same offline providers and isolated provider homes as other
native-evidence scenes.

## The website scene

The screenshots on the website come from
[`tests/fixtures/website-scene.sh`](../tests/fixtures/website-scene.sh), which
builds on the `website` workspace profile. That profile's projects, worktrees,
channels, conversations and pull requests are written out by hand in
[`scripts/fixture_workspace/scenes.py`](../scripts/fixture_workspace/scenes.py),
so that each reads as somebody's work; change the pictures' tasks there. Titles
are at most 45 characters, which the app shows whole.

The scene gives acme-api a channel, **Fix the token
refresh race**, where a Claude Code chat fixes the race and a Codex chat adds
its regression test. It also adds a chat on a second Claude Code account in the
feat-webhook-retries worktree, whose uncommitted `src/api.rs` and `notes.md`
are the review's and the editor's subject. Every Claude Code and Codex login
is invented, and their usage and reset times are in
[`tests/fixtures/website-scene.py`](../tests/fixtures/website-scene.py). Its
`board` step dates the other worktrees and seeds their pull requests on the
[offline forge](#an-offline-github), so the Work board has cards in every
column. `live` also starts two agents that stay busy for 50 minutes, on
acme-api's audit export and billing-service's invoice PDFs, and one in
web-dashboard that waits for its plan's approval, so Active shows agents at
work and one that needs an answer. Every agent has a worktree of its own: one
in a project's main checkout would put a card named `main` on the board.

Run `prepare` on the day you take the pictures. The seeded chats date from it,
while `live` dates the board's cards from the moment it runs. `prepare` and
`hero-prepare` also write the settings the pictures use: the dark theme, usage
meters that show what each account has left, and context meters that show what
a chat has used.

```sh
export CAGENTS_EVIDENCE_TASK=~/.local/state/cev/website
scripts/native-evidence build after .
tests/fixtures/website-scene.sh prepare
scripts/native-evidence start after --width 3000 --height 1900 --acp --codex tool-rows
scripts/native-evidence nested niri msg output winit scale 2
tests/fixtures/website-scene.sh live
```

The hero, the whole window as someone working with several agents sees it,
is a task of its own with no seed but the calm device load. Run
`tests/fixtures/website-scene.sh hero-prepare` once with no session, then
`hero` in place of `live`. It opens five projects with their owners' avatars
and starts nine agents across Claude Code, Codex, Antigravity and Muse: in
acme-api's **Fix the token refresh race**, Claude Code has fixed the race and
opened #148 while Codex is still running the suite; Work's Claude Code stays
busy in the feat-webhook-retries worktree, whose #143 is approved; Side
project's waits for its plan's approval; the rest have finished, unread. The
busy turns hold for 50 minutes, through Codex's `running` script in
[`codex-tool-rows.py`](../tests/fixtures/codex-tool-rows.py) and Claude Code's
`fixture-turn-seconds`. Relaunch once, so the linked accounts and every
allowance show, then open the channel, turn on **Show worktrees**, and expand
Codex's running `cargo test --workspace` row, its tool group, and Claude
Code's **Ran 3 commands**. The row expansions don't survive a relaunch, so
expand them again after each theme change.

```sh
export CAGENTS_EVIDENCE_TASK=~/.local/state/cev/website-hero
scripts/native-evidence build after .
tests/fixtures/website-scene.sh hero-prepare
scripts/native-evidence start after --width 3200 --height 2000 --acp --codex tool-rows
scripts/native-evidence nested niri msg output winit scale 2
tests/fixtures/website-scene.sh hero
```

The hero uses the whole 3200×2000 window. For the other product previews,
capture the dark app at 3000×1900 at scale 2. Both site themes use the same
capture. Keep a full WebP for expansion and export each inline preview as
AVIF and WebP. Check the full window for private information, including
terminal prompts and paths outside the inline crop.

[The screen manifest](../website/screens.json) lists the full image for
each crop, the alternate mobile preview where needed and the pixel origin
for panning to the relevant pane on phones. For each crop, use the current
WebP dimensions and update the origin if the pane moves.

| Preview | Native scene |
| --- | --- |
| Accounts | Open Accounts beside the conversation after seeding [usage history](../tests/fixtures/account-history.py). Open the account picker in a new chat for the detail. |
| Chat and terminal | Switch **Fix the token refresh race** from Claude Code chat to its terminal and keep the same pane width. |
| Editor and review | Open the changed `src/api.rs` beside the feat-webhook-retries chat, first in the editor and then as a working-tree diff. |
| Candidates | Open Candidates beside that chat. To have it fill the window, see below. |
| CLI | Run `tests/fixtures/website-scene.sh cli`, open a terminal in **Fix the token refresh race** with <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd> and press <kbd>Alt</kbd>+<kbd>W</kbd> until it fills the window. The terminal starts your own login shell, whose prompt names you and the build host, so run `exec bash --norc --noprofile`, then `PS1='$ '`, then `clear; cagents ls; cagents account list`. If the last hint breaks inside a word, drag the sidebar's edge until it doesn't, and set the picture's `origin` in `website/screens.json` to match. |
| Devices and sidebar | Open the status bar's device menu for build-server. For the sidebar, open **Dark mode for charts**, whose plan waits for approval, and enable the attention filter. |
| Pull request | Last in the session, run [the fresh review](#a-fresh-review-from-the-offline-forge) with `--live --website`, open its project, then PR #57 from Candidates, and press <kbd>Alt</kbd>+<kbd>W</kbd> until the review fills the window. Type an inline comment on line 23 of `src/cache.rs`. |

At output scale 2, click by pixel (`drive click 2300,1000`), because coordinates taken from
accessibility names are doubled. A chat pane keeps an outline until someone has seen it, so click
each pane once first.

Move the pointer off every control before capturing. Park it with `evidence drive hover 1,1`. A pointer left
over a pane body focuses that pane, because focus follows the mouse, and the
tab highlight then marks it rather than the pane you clicked. To change theme, close the window, set `app_theme` in
the fixture's `config/cagents-development/settings.toml`, and run
`scripts/native-evidence relaunch`: the window comes back with the same panes.
Check that it did, since a relaunch can also open the selected sidebar item
beside them. A few things only settle after a step of their own:

- The accounts linked by `live` appear after the first relaunch.
- For `terminals`, run `tests/fixtures/website-scene.sh terminals` instead of
  `live`, open the **Cut the invoice export's memory** channel in
  billing-service, open a terminal in it with
  <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>T</kbd> and run
  `tests/fixtures/website-scene.sh terminal-agents`, which starts Claude Code
  in it, then open a second and run `terminal-agents` again, which starts
  Codex. One terminal at a time keeps Claude Code on the left. A terminal
  started from the CLI is a pane of no channel, so the agents are typed into
  shells the channel already holds.
- Reset times count down, so read each account again with
  `scripts/native-evidence cli account info --account ID --refresh` just
  before each accounts shot.
- Take Candidates after `live`, with its agents at work. Open it from the title
  bar, wait for the pull requests to load and press <kbd>Alt</kbd>+<kbd>W</kbd>
  until it fills the window, then choose **Open**. Ages there count in minutes,
  so take the dark and light frames close together.
  `tests/fixtures/website-scene.sh board` only dates the worktrees, which `live`
  does too; it starts no agents, so no picture needs it.

To verify that a Claude Code pane keeps its conversation when switched to
the terminal and back, compare the two revisions with the
[`chat-terminal-roundtrip.sh`](../tests/fixtures/chat-terminal-roundtrip.sh)
steps. Use a fresh native-evidence task at the default 1500×900 size.

```sh
scripts/native-evidence --remote fw16 --task /var/tmp/cev/chat-roundtrip pair \
    --before BEFORE_REVISION --after . --steps tests/fixtures/chat-terminal-roundtrip.sh
```

For Codex, the [round-trip steps](../tests/fixtures/codex-terminal-roundtrip.sh)
show the same fixture thread and transcript in the terminal and the restored chat.

```sh
scripts/native-evidence --remote fw16 --task /var/tmp/cev/codex-roundtrip pair \
    --before BEFORE_REVISION --after . --steps tests/fixtures/codex-terminal-roundtrip.sh --codex tool-rows
```

For a terminal whose agent has already exited, the
[ended-terminal steps](../tests/fixtures/ended-terminal-to-chat.sh) check that
switching it to chat continues its conversation in the same place.

## Many projects on the Work board

A long-lived installation has many projects open, most of them on GitHub
under one account. [`tests/fixtures/work-board-projects.py`](../tests/fixtures/work-board-projects.py)
makes fourteen under the fixture's `projects/`, each with the remote
`https://github.com/octo-org/NAME` and a worktree on a pushed branch, and
turns the [forge](#an-offline-github) on with an open pull request, the
viewer's, for every other one. It prints the projects' paths as JSON; open
each, and Candidates fills its **Open** and **Branches** lists. Running it
again keeps the projects and rewrites their seeds, keeping any other
repository's.

`work-board-projects.py rate-limit` spends the account's GraphQL quota
through the forge's `fixture-forge-graphql-reset` switch, as many agents
sharing one GitHub account do, until the start of the hour after next, so a
Before and an After session in the same hour show the same reset time.
`rate-limit off` gives it back. The board reports it once it reads GitHub
again: run `cagents work --all --fresh`, or wait for its next reread while
Candidates is in view. Projects read
before the limit keep their pull requests and say they may be out of date.

```sh
tool_projects=$(evidence env python3 "$tool/tests/fixtures/work-board-projects.py" |
    python3 -c 'import json, sys; print("\n".join(json.load(sys.stdin)["projects"]))')
for project in $tool_projects; do evidence cli project open "$project" >/dev/null; done
. "$tool/tests/fixtures/lib/palette.sh"
palette 'Candidates'
evidence drive wait 'Branches' --timeout 30 >/dev/null
sleep 10    # the first poll of every project
evidence env python3 "$tool/tests/fixtures/work-board-projects.py" rate-limit >/dev/null
evidence cli work --all --fresh >/dev/null
sleep 5
evidence shot work-board-rate-limited
```

## A device

The fixture's `ssh` is [`tests/fixtures/fixture-ssh.sh`](../tests/fixtures/fixture-ssh.sh).
Each directory under `$CAGENTS_EVIDENCE_FIXTURE/devices/` is a host it
resolves; the fixture creates `fixture-device`. Any other host fails as an
unknown name would. It runs the command as a noninteractive SSH login does:
from an empty environment, with the device's own `home/`, XDG directories and
a private runtime directory under the session's, and with the matched
`cagents` of the window that ran it first on `PATH`. A device window therefore
starts and reaches a second daemon, with its own state and image store, over
the same `cagents daemon bridge` a real device uses. OpenSSH multiplexing
options are accepted and every SSH stream runs on its own; a window carries
its daemon connections over one such stream, as it does with a real device.
A device updated sooner or later than the window has another version: make
`devices/fixture-device/installed` a link to a directory with that version's
executables, such as `$CAGENTS_EVIDENCE_TASK/target-before/dev-runtime`, before
anything reaches the device. Point the link elsewhere (`ln -sfn`) to update the
device's end of the link under an open window; a service that runs there keeps
its version.
`ssh -W localhost:PORT` reaches that port on the build host, so a link to
`localhost` in a device window opens a server you run beside the fixture.

Save a profile whose host is `fixture-device` and whose command is the default
`cagents`, through **Connect to a device** or in the fixture's
`devices.json` (under `cagents-development-NAME` for a session started with
`--instance NAME`), then choose it from the window's device menu:

```sh
evidence env sh -c 'printf %s "{\"devices\":[{\"name\":\"fixture-device\",\"host\":\"fixture-device\"}]}" \
    >"$CAGENTS_EVIDENCE_FIXTURE/config/cagents-development/devices.json"'
```

A device starts with an empty home. To give it projects and agent histories
of its own, as a computer someone has worked on for a while has, generate a
[fixture workspace](fixture-workspace.md) into it with the session stopped:

```sh
evidence seed-device fixture-device --profile build-server --seed 5
```

The device's `home/` then holds the profile's projects and its Claude Code
and Codex histories, so **Resume chat** in a window on the device
lists them, read by the device's daemon, and none of this computer's. The
command replaces only that device, keeps the rest of the fixture, and saves
the seed, so both sides of a comparison start with the same histories. The
`build-server` profile's conversations are its own, unlike the `website`
profile's. With another profile, use a seed other than the fixture's own, so
the two computers' conversations differ. Add `--epoch "$(date +%s)"` to date
them from now rather than from a fixed day.

To exercise **Device files** with 20,000 entries, start a native evidence
session with `--ui-trace`. Seed the folder once inside that session:

```sh
evidence env /usr/bin/python3 -c "$(cat tests/fixtures/device-files-large.py)"
```

Open the fixture device's window and choose **Browse device files** from
its device menu. Paste the printed directory into **Directory** and press
Enter. Use the same viewport and scroll gestures for both revisions, then
compare the frame work in their `logs/ui-SIDE.log`. Stop the first session
and run `evidence save-seed` to use the same folder on the other revision.

To see a transfer's progress, slow the link: a positive whole number in
`devices/fixture-device/link-bytes-per-second` paces what this computer sends
the device from the next connection on, so `400000` takes about eight seconds
over a 3 MiB image. `download-bytes-per-second` paces what the device sends
this computer the same way, so `2000000` takes about five seconds over a
10 MiB file a device window opens here. What is sent counts as SSH would
compress it, when it was asked to. An idle connection banks at most a second
of its rate, or enough for one byte if that takes longer, so a transfer that
starts late is still paced. Remove the files for full speed.

For latency on small requests, write a positive number of milliseconds to
`devices/fixture-device/link-delay-ms`. Each new connection delays bytes by
that amount in each direction, in order. For example, `150` adds at least
300 ms to a round trip. The relay bounds its queues, so a slow receiver still
applies backpressure. The delay and bandwidth settings can be used together.

To see what a window and the device say to each other, create the directory
`devices/fixture-device/link-recordings`: each new connection writes what it
carries there. `scripts/device-traffic DIRECTORY` names the messages and says
how many there were, how many of them were distinct and how large they are,
and how many bytes crossed the link for them; `--timeline` lists them with the
time each answer took, and `--from` and `--for` pick out a step. A device packs
what it says, which takes Python 3.14 to read. A recording holds everything
both sides sent, so make one only of a fixture.

The status bar shows a fixed processor, memory and disk load, so a machine's
own doesn't make the two sides' pictures differ: `cpu=18,memory=42,disk=57`,
or what `$CAGENTS_EVIDENCE_FIXTURE/device-stats` holds in that form (each a
whole percent, every part once). The session passes it to the daemon, and to
the fixture device's daemon, as `CAGENTS_DEVELOPMENT_DEVICE_STATS`, which only
development builds read; a daemon given a malformed value refuses to start and
says why in its log.

The app calls the computer `workstation`, not by the build host's name, which
pull requests must not show. `tests/fixtures/neutral-host-name.c`, compiled and
preloaded by the session, answers `gethostname` for the app, its command and
its daemon. Programs those start, such as a shell in a terminal, still get the
real name, so a scene must not show a prompt or command that prints it.

To lose the device, create `devices/fixture-device/unreachable`: from the next
connection on, `ssh` refuses it as it would a computer gone off the network,
while connections already open keep working. Remove the file to bring it back.
A window keeps its connection to the device open, so to lose a device the
window is using, also create `drop`: it ends every open connection at once, as
a cut link does once SSH notices, and refuses new ones while it exists.
`freeze` instead stops open connections carrying anything either way until it
is removed.

A link that a sleep or a change of network took says nothing: writing
`devices/fixture-device/silence-open` ends what the connections open at that
moment carry, for good and without closing them, while later ones work. Write
it again to silence those too.

To have the app believe the computer slept, write how many seconds to
`slept-seconds` in the fixture; for another sleep, write a larger number. Only
the app sees it (`tests/fixtures/slept-clock.c`). The two together are a laptop
woken to a dead link:

```sh
evidence env sh -c 'touch "$CAGENTS_EVIDENCE_FIXTURE/devices/fixture-device/silence-open"
    echo 3600 >"$CAGENTS_EVIDENCE_FIXTURE/slept-seconds"'
```

Leave `silence-open` out for a link that survived. The kernel's own timers
don't move, so the app can notice a pretended sleep a few seconds later than a
real one; measure from the line it logs as it does.

To have SSH turn the connection away for what it can't ask, write what it
would print to `devices/fixture-device/refuses`, such as `Host key
verification failed.` or `me@fixture-device: Permission denied
(publickey,password).`

To make one connection silently lose replies, write the number of initial
reply bytes to keep in `devices/fixture-device/blackhole-next-after-bytes`
before opening it. The next SSH stream consumes the marker, forwards that
prefix, then discards every later reply while the stream stays open. For the
current multiplexed bridge, `28` preserves its greeting and loses the open
acknowledgment and keepalive replies. The pending daemon connection can then
retry on a healthy SSH stream. Arm the marker before opening the device on
an idle fixture so another SSH command doesn't consume it first.

The device's private runtime directory hides this computer's systemd user
manager, so its daemon starts outside a user scope, and a terminal check
after a daemon restart can't rule out another `sshd-session` on this account,
which a real device reached over SSH can. Its terminals' scopes don't depend
on this: they are always created through this computer's manager at
`/run/user/$UID/systemd/private`. To check recovery as a device with a user
manager would, create `devices/fixture-device/user-manager` before the
device's daemon starts. The device's daemon then starts in a transient scope
of this computer's manager too, until it exits, whether `stop` or
`--fresh-daemon` ends it. Anything on the device that runs
`systemctl --user` reaches this computer's manager while the marker exists.
Only on a device without a user manager does the refusal stand, as #7017
tracks.

Whenever the fixture's leftover processes are ended, the user-manager scopes
they ran in are checked afterwards: on `stop`, when a session finishes, and
before each session starts. A scope that lingers empty is stopped, and the
check fails if it survives or its stop times out. A scope that still holds a
process fails the check and is named, without being stopped. The check never
touches the scope it or its caller runs in, or a unit no fixture process was
seen in.

To drop a file-save reply after the write reaches disk, create
`devices/fixture-device/drop-after-published-file` before opening the
device. Write the file's path relative to that device on the first line
and the exact new content on the following bytes. Start with different
file contents and use distinctive new text. The fixture drops the reply
once it has seen those bytes in a request and on disk, then removes the
marker so the editor can reconnect and read the file.

To drop files on the app, run
[`tests/fixtures/file-drag-source.py`](../tests/fixtures/file-drag-source.py)
on the session's compositor with the `file://` URIs to offer, and `drive drag`
from its **Drag files** label. Dropped on a chat in a device window, a file goes to
the device's upload store under `devices/fixture-device/`.

To hold a project open that the daemon has already admitted, as a registry
busy with other work would, create `.cagents-fixture-hold-project-open` in the
`HOME` of the daemon the window uses: the fixture's own, or
`devices/fixture-device/home/` for a device window. A debug daemon in a
native-evidence task keeps every project open it admits waiting before the
registry applies it while the file exists, for at most two minutes. Choose a
folder and press **Open**, then **Cancel** while it waits, and remove the file
to let the daemon go on.

Processes the device starts carry `CAGENTS_FIXTURE_DEVICE_OF`, so `stop`
reaps its daemon with the session's.

## A day of ten things handed over

[`tests/fixtures/factory-day.py`](../tests/fixtures/factory-day.py) walks work
from "do these ten" to ten merged pull requests and counts what that cost the
person. It opens no window, so it takes no native session slot. Its agents
really commit and push, in an invented repository under `/var/tmp`, and its
GitHub is the offline one below. Run it from a person's shell on the build
host with a `cagents` and `cagentsd` built together:

```sh
tests/fixtures/factory-day.py run --binaries DIR --restart killed
```

`--restart` is `update` (the default), `crash` (the daemon dies), `killed` (its
agents die too) or `reboot`, which gives the daemon a new boot ID and an empty
runtime directory. `--night 780` lets up to that many seconds pass after the
restart for cagents to tell agents about a conflict, a failed check or a "no" by
itself before the person looks, and `--patience 780` as long again for each that
turns up later. With no window open cagents reads GitHub every ten minutes, so
less says little. `--keep` leaves the root in place, whose `commands.log` has every command
with its answer and `ledger.jsonl` what every agent did.

It prints JSON. The first four numbers are the measure: how many of the ten
cagents told the truth about after the restart, how many were launched twice,
how many decisions were lost and how often the person stepped in. `turns` and
`sent` say what fewer steps cost. The script's header explains each.

The person in it is a script: it merges what cagents shows nothing against, so
a "no" that cagents doesn't show is merged and counts as a lost decision.

`--accounts one-by-one` or `--accounts at-once` runs another day: ten plain things
over three Claude accounts on Automatic, each handed over once the one before is
at work, or all together.

```sh
tests/fixtures/factory-day.py run --binaries DIR --accounts one-by-one
```

One account's week resets within a day, agents on another start eight helpers
each, and the third was last read nine hours ago and can't be read again. Then an
account runs out, so that its work has to move. It takes about half a minute,
needs nothing set up in cagents and prints how many things were lost or started
twice, how many accounts were emptied before their reset while another had room,
how much of the first account's week expired unused and whether a reset was spent.
`accounts` has the agents and helpers each carried. What an hour's work costs is
the script's own rule, which its header states with every number's meaning, so
compare two builds with it rather than reading the percentages as a provider's.

`--steward` runs a third day: an automation works through ten branches marked for
the steward queue, three at once.

```sh
tests/fixtures/factory-day.py run --binaries DIR --steward --restart crash --out every
```

One asks a question, one fails, one has no worktree, one's pull request merges before
its turn and one's branch goes before it. With three at work an account runs out
(`--out one`, the default) or every account does (`--out every`), the daemon restarts
as `--restart` says, and the channel of a run it cut into is deleted. It exits 1 unless
all ten end as they should with nothing run twice, and lists what didn't in `wrong`;
it also fails if one of those disturbances didn't happen. The one whose
channel is deleted may end failed, saying so, if it was only waiting for its account.
`items` has each one's story. Four can be at work for a while, as the one that asks
gives its place to the next and goes on once answered; `over_at_start` lists those
the queue started beside three others that still held a place.

## An offline GitHub

The app can show a project's owner avatar as soon as `gh` resolves the
repository and confirms sign-in, even if the pull request listing fails.
The fixture's `gh` is [`tests/fixtures/fixture-gh.sh`](../tests/fixtures/fixture-gh.sh),
the same file on both sides. It refuses every command until
`$CAGENTS_EVIDENCE_FIXTURE/home/.config/fixture-forge` exists. That is the
fixture HOME's `.config`, not the app's `XDG_CONFIG_HOME`, which is the
fixture's `config/`, so no app setting can switch it on. The fixture creates
the directory; the forge reads the switch on every call, so a step can turn it
on in a running session. Then it
answers as a gh signed in to github.com as `fixture`, whose repositories have
no pull requests and no review requests except those seeded below:

| The app runs | It answers |
| --- | --- |
| `gh auth status --json hosts`, with or without `--hostname` | a successful `fixture` account for github.com; `{"hosts":{}}` for any other host |
| `gh repo view --json nameWithOwner,url` | the repository of the checkout's first github.com remote, in gh's order (`upstream`, `github`, `origin`, then the rest), or gh's own error when there is none |
| `gh pr list ... --json FIELDS` | `[]`, or the seeded pull requests below; `--author @me` means `fixture` |
| `gh pr view N` | a seeded pull request, or gh's error for an unknown number |
| `gh pr checks N` | gh's `no checks reported` for a seeded pull request; a seed's checks reach the app through `statusCheckRollup` in `gh pr view` and the queries below instead |
| `gh pr create -R OWNER/NAME --base B --head H --title T --body-file -` | adds an open pull request of `H` by `fixture`, numbered after the repository's highest seed, to the seeds and prints its URL; gh's `already exists` error when `H` has an open one into `B` |
| `gh api graphql` | seeded pull requests, then seeded issues, by number for `CagentsNumbered`, with GitHub's `NOT_FOUND` for a number neither has, and what finished each of them for `CagentsIssueStatus`, seeded open pull requests, browser search results and review-request history, and review and checkout data for pull requests with `fixtureReviewFiles`, whose files `markFileAsViewed` and `unmarkFileAsViewed` mark in the seed |
| `gh api graphql` with `mergePullRequest`, and what its commit would say | merges a seeded pull request that is open, at the expected head and ready as its `mergeStateStatus` says, which rewrites the seed, or refuses in GitHub's words; the seed's `fixtureViewerPermission`, `fixtureMergeMethods` and `fixtureMergeMessage` set who may, how, and the message |
| `gh api graphql` with a review write, and `gh api --method POST repos/OWNER/NAME/pulls/N/comments` | starts, submits or discards the viewer's pending review, adds, answers, edits or deletes its comments and published ones, resolves a thread, or posts a comment alone, in the seed's `fixtureReviews` and `fixtureReviewThreads`; GitHub's `NOT_FOUND` for what is gone, `FORBIDDEN` for someone else's comment and `UNPROCESSABLE` for a second pending review or one already submitted |
| `gh api repos/OWNER/NAME/issues?creator=LOGIN&...` | the creator's most recently updated seeded pull request, with an `Etag` that changes when that row does, and gh's `HTTP 304` failure when `If-None-Match` still matches it |
| `gh api repos/OWNER/NAME/pulls/N` and `.../issues/N` | the seeded pull request or issue, through the caller's `--jq`, as a saved command reads what it runs on; `issues/N` answers for pull requests too, and an unknown number is `404 Not Found` |
| `gh api repos/OWNER/NAME/releases` | `[]`; any other REST endpoint is `404 Not Found` |

Anything else, including every other write, fails and names the command. A project
shows as connected to GitHub only when its checkout has a github.com remote,
so add one: `git remote add origin https://github.com/OWNER/NAME`. The fixture
sets `GIT_ALLOW_PROTOCOL=file`, so Git never fetches from or pushes to it.

The sidebar's named `SidebarPullRequests` GraphQL query, with its open and
history pages, and the Work board's `CagentsAuthoredPullRequests`, use seeded
rows too; the board's
lists `fixture`'s seeds, newest `updatedAt` first, and moves each check run's
`workflowName` to `checkSuite.workflowRun.workflow.name`, where GraphQL keeps
it, and its `event`, when the seed gives one, to `checkSuite.workflowRun.event`.
A cancelled check with a later run of the same `name`, `workflowName` and
`event` shows a replaced one, which passes unless the seed's
`mergeStateStatus` says a required check may be missing, as `BLOCKED` does. The
open query computes the aggregate check state from the seed's
`statusCheckRollup`; history omits checks. As GitHub does, the board's open
search lists a hundred checks per pull request with their total and a cursor,
and its `CagentsPullRequestChecks` reads the next hundred from there. Reading
again soon after, the board's `CagentsAuthoredSummaries`, with
`CagentsAuthoredSummariesPage` for further pages, only counts each pull
request's checks by state, and `CagentsAuthoredChecks` lists those of the pull
requests whose counts moved. This exercises the native sidebar's
actual query and decoder without a GitHub account.

To spend the account's GraphQL quota, write the Unix time it resets to
`home/.config/fixture-forge-graphql-reset`. Until then every GraphQL read
fails as GitHub's does: `gh api graphql` with `X-Ratelimit-Remaining: 0` and
the reset in its headers and a `RATE_LIMITED` error in its body, and
`gh repo view` and `gh pr`, which read GraphQL, with gh's rate-limit message
and those headers on stderr. REST, a quota of its own, still answers, as does
`gh auth status`. Remove the file, or let the time pass, to give it back.

Each review write is a line of `home/.config/fixture-review-writes.tsv`:
epoch time, the mutation (`comment` for one posted alone) and what it said,
with `refused` or `limited` before one GitHub didn't make. To spend the quota
partway through a review, write a number of seconds to
`home/.config/fixture-review-limit-after`: the next comment added to a pending
review is taken, and GraphQL's quota is then spent for that long.

To fail only the Work board's authored listing, write what gh should say to
`home/.config/fixture-forge-listing-error`. Every other read still answers;
remove the file for the listing to recover.

To fail the PR browser's open list and repository search without blocking
pagination, write the error to `home/.config/fixture-forge-browser-first-page-error`.
Reads with a cursor, review details and the review-request scan still answer.
Remove the file to allow the browser to refresh its original rows.

To leave the daemon behind its windows, write what gh should say to
`home/.config/fixture-forge-daemon-error`. Every read the daemon makes then
fails, so the Work board and conversation lists keep what they last read, while
the windows' polls still answer; remove the file for the daemon to recover.

For polling evidence, create `home/.config/fixture-forge-trace`. The forge then
appends epoch time, parent PID and operation label to
`home/.config/fixture-forge-requests.tsv` for every command it answers. GraphQL
labels name the operation and repository, and REST labels the method and path,
so daemon Work polling can be counted separately from sidebar and branch
lookups. No query bodies or variables are recorded.

To see what the app shows while GitHub is slow, write a number of seconds,
such as `3`, to `home/.config/fixture-forge-delay`. Every answer then waits
that long first, until the file is removed; anything but a number fails each
call, naming the file. For a conversation's Work list, keep it
around 3 seconds, well under 5: the daemon gives up a pull request lookup
after 5 seconds, including the fixture's own work, and waits 30 seconds or
more before asking again.

Like GitHub, the issues probe moves only with a pull request's `updatedAt` and
the fields of the rows it returns (`per_page` of them, newest first). To make
the Work board, sidebar or review-request scan notice a seeded change, such as
new checks, change that seed's `updatedAt` too, or wait for their five-minute
reread.

Whether or not the switch is on, the fixture's `curl` always fails and Git
reaches only local paths, so a step cannot download a file or clone over https;
copy what it needs from the host's disk instead.

Web links the app hands to the desktop, such as a Work card's pull request,
reach the fixture's `xdg-open` through the desktop portal or the app's
fallback. A local item skips the portal, which refuses `file:` links: a folder
reaches the recorder directly, and a document as the default application for
its type, which the fixture's `config/mimeapps.list` sets for common types. A
program, or a file that isn't a document the app recognizes, is only selected
in the file manager instead. The recorder appends the link to
`$CAGENTS_EVIDENCE_FIXTURE/state/opened-urls`, where a step can check it.

Avatars never come from the network. Put an
image at `$CAGENTS_EVIDENCE_FIXTURE/avatars/OWNER.image`, PNG, JPEG, GIF or
WebP, at most 1 MiB and 1024×1024 pixels. Each time the app resolves a
repository, the forge copies every seed into the app's avatar cache,
`$XDG_CACHE_HOME/cagents-development-NAME/github-avatars/github.com-OWNER.image`
for the evidence task's named instance (`cagents-development` for an unnamed run)
with the owner in lower case, and gives it a fresh modification time, so the
app reads it instead of downloading. Write the seed first, as below. Open
projects with the same owner share the avatar. After a failed avatar lookup,
the next successful GitHub refresh at least 30 seconds later retries it.

Issues a chat names by number come from `home/.config/fixture-forge-issues.json`,
an array of issues each with `number`, `url` (under
`https://github.com/OWNER/NAME/issues/`), `title`, `state` (`OPEN` or
`CLOSED`) and `updatedAt`, and optionally `stateReason` (`COMPLETED`,
`NOT_PLANNED` or `DUPLICATE`), `author.login` and `body`. A number seeded as a
pull request is answered as that pull request.

For `cagents gh issue-status`, a closed issue's `fixtureClosedBy` says what
closed it: the number of a seeded pull request, or a commit's SHA. Without it, a
person did. A seeded pull request into `main` that isn't closed is linked to the
issues its body names after a closing keyword, as in `Closes #12`, and merging
an open one in the fixture closes them.

For a worktree's pull request, `home/.config/fixture-forge-prs.json` holds an
array in the shape `gh pr list --json` prints; `PR_VIEW_FIELDS` in
`crates/cagents-repository/src/github.rs` names every field the app asks for. Each entry needs at least
`number`, `url`, `title`, `state` (`OPEN`, `CLOSED` or `MERGED`),
`headRefName`, `baseRefName`, `updatedAt`, `headRepositoryOwner.login` and
`headRepository.name`; the forge refuses a file without them, naming it,
instead of letting the app fail to read it. Each repository lists the entries
whose `url` is under `https://github.com/OWNER/NAME/pull/`, filtered by
`--state`, `--head`, `--author` and `--limit`, in file order rather than gh's
newest first. Reading the file needs `jq` on the build host.

A seeded pull request belongs to a worktree only when all of these match it:

- `headRefName` is the worktree's branch: `main` in the fixture's project.
- `headRepositoryOwner.login` and `headRepository.name` are the owner and name
  of the remote the branch pushes to: its `pushRemote`, `remote.pushDefault`,
  its upstream's remote, or else `origin` or the only remote.
- `url` is under the project's repository, as above.

The worktree's row then shows a pull request icon in place of the branch
icon, and the branch's tooltip names the pull request, its state and its
checks. Entries that match no worktree still answer `gh pr list`, but nothing
in the sidebar shows them.

The pull request browser lists the open seeds in file order, fifty a page, so
53 open seeds give it a second page. Repository search matches a title phrase,
`@author`, or `#number` within the repository. An entry may also set
`fixtureReviewRequests`, the number of times the reader was asked to review it
(0 if absent). One or more makes it a review request for the reader, labeled
**Needs your review**; two or more make it **Review re-requested**. A request
beyond the browser's loaded pages appears under those filters as its own
request row.

A seed supports evidence of the review itself only with `fixtureReviewFiles`,
as [a fresh review](#a-fresh-review-from-the-offline-forge) has. Without it,
opening the review asks for its conversation, which the forge answers as not
found. Like any failed GitHub read, that pauses the app's GitHub refreshes
for a while. That failure is exactly what
[an offline cached review](#an-offline-cached-review) needs.

A steps file for a sidebar with an avatar and the fixture worktree's pull
request. The avatar step needs ImageMagick's `magick` on the build host. It
turns the switch on before the
project gets its github.com remote, since a read that fails while the remote
is there makes the app wait 30 seconds or more before the next. `{fixture}`
is replaced only on the `--remote` route, in forwarded commands and `pair`
steps; typing these commands into `scripts/native-evidence` on the host
itself, write `"$CAGENTS_EVIDENCE_FIXTURE"` inside `env sh -c` instead.

```sh
evidence env sh -c 'touch "$CAGENTS_EVIDENCE_FIXTURE/home/.config/fixture-forge"'
evidence env sh -c 'magick -size 64x64 gradient:"#2f6feb"-"#a371f7" "png:$CAGENTS_EVIDENCE_FIXTURE/avatars/octo-org.image"'
prs='[{"number": 12, "title": "Teach the sidebar about avatars", "state": "OPEN",
  "isDraft": false, "headRefName": "main", "baseRefName": "trunk",
  "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "fixture-app"},
  "author": {"login": "fixture"}, "updatedAt": "2026-11-02T00:00:00Z",
  "url": "https://github.com/octo-org/fixture-app/pull/12"}]'
evidence env sh -c 'printf "%s\n" "$1" >"$CAGENTS_EVIDENCE_FIXTURE/home/.config/fixture-forge-prs.json"' sh "$prs"
evidence env git -C '{fixture}/home/project' remote add origin https://github.com/octo-org/fixture-app
evidence cli project open '{fixture}/home/project'
# The app reads GitHub in the background; give it time before the shot.
sleep 12
evidence shot sidebar-avatar
```

## A fresh review from the offline forge

Run the review fixture with `--live` in a fresh native-evidence task. It gives
the project the remote `https://github.com/Octo-Org/Fixture-App` while the
forge reports `octo-org/fixture-app` as the canonical name. The forge answers
review context, files, discussion and checkout reads for #57. Git fetches the
base, pull request head and `fix/cache-key` branch from the fixture's local
repository. Add `--discussed` for comments, a review that asks for changes,
checks in every state, labels, reviewers, an issue it closes, and other open
and closed issues to list, read, answer, close and reopen.

```sh
scripts/native-evidence env python3 -I "$PWD/tests/fixtures/offline-review-cache.py" --live
scripts/native-evidence cli project open '{fixture}/home/project'
```

Open Candidates and select **Key the response cache by locale**. The review opens on its description, whose
sections hold a list, a table and code, and should load its two changed files
from a fresh fetch and show the review controls. **Check out pull request**,
in the header's **…** menu, offers the existing `.worktrees/cache-key` checkout. Use the regular cached
fixture below for a read-only review with a draft. The forge enables fresh
review reads per pull request through its `fixtureReviewFiles` array. To supply
canonical casing for another repository, put its `OWNER/NAME` in
`home/.config/fixture-forge-canonical-repository` inside the fixture.

To check out a pull request whose branch was deleted, set
`"fixtureHeadBranchDeleted": true` on its seed and delete the branch from the
fixture's local repository.

To review it in a window on a [fixture device](#a-device) instead, add
`--device fixture-device` once the session has made the device's home. The
project is then `devices/fixture-device/home/project`, made if missing, and
the device's own gh and Git load the review there:

```sh
scripts/native-evidence env python3 -I "$PWD/tests/fixtures/offline-review-cache.py" --live --device fixture-device
scripts/native-evidence cli --device fixture-device project open '{fixture}/devices/fixture-device/home/project'
```

Choose the device from the window's device menu, then open the pull request
from the project as above. **Check out pull request** makes its worktree in
the device's home.

## A delayed automation pane open

To check that the sidebar search keeps focus while a run pane is opening,
start a native-evidence session and run a visible automation. Keep another
tab selected so clicking the run tab will open it. Arm the fixture, click
the run tab, then focus sidebar search while the reply is pending.

```sh
scripts/native-evidence env sh -c 'touch "$CAGENTS_EVIDENCE_FIXTURE/delay-automation-open-pane-reply"'
```

The daemon consumes this marker on the next successful pane-open request from
the window and holds its reply for four seconds. Type into sidebar search
after the reply arrives and check that the query changes.

## An accepted automation run whose reply was lost

Start a native-evidence session with a saved automation that can run against
an offline provider. Before clicking **Run now** and confirming, arm one
reply drop:

```sh
scripts/native-evidence env sh -c 'touch "$CAGENTS_EVIDENCE_FIXTURE/drop-automation-run-now-reply"'
```

The development daemon records the run as usual, consumes the marker and
closes the UI's request connection before sending the acknowledgement.
Wait for the accepted run to finish in **Run history**. Return to the
automation and choose **Retry run** to check that history still has one
row for that run. The marker
applies to the next successful **Run now** from the native UI. Failed
requests, CLI commands and subsequent retries keep their normal replies.

## An offline cached review

A pull request review the app has read before reopens from its local cache
while GitHub can't be reached: its description, files, viewed marks and any
unposted draft, read only until GitHub confirms the review again.
[`tests/fixtures/offline-review-cache.py`](../tests/fixtures/offline-review-cache.py)
prepares that state. Run it once the app has started, since the cache lives in
the app's own session store, and before opening the review; it takes no
arguments:

```sh
scripts/native-evidence env python3 "$PWD/tests/fixtures/offline-review-cache.py"
```

It commits a base and a head to the fixture project, checks the head out as
the worktree `.worktrees/cache-key` on `fix/cache-key`, gives the project the
remote `https://github.com/octo-org/fixture-app` and turns the
[forge](#an-offline-github) on with #57 **Key the response cache by locale**,
which that worktree heads. It then writes #57's review into the store's
`review_cache` tables in one transaction, as the app saves it:
`docs/caching.md` added and viewed, `src/cache.rs` changed and selected, and
a draft comment on line 23 of `src/cache.rs` that was never posted. The diff's
commits are the project's own, so it renders; the forge answers the review's
own queries as not found, so the review stays **Cached for fixture · read
only**, with the failed `gh` read as its notice. The seed's write order is
outside the app's clock, so the app's next save of the review replaces it, and
running the script again rewrites the cache and keeps the commits. Other seeds
in `fixture-forge-prs.json` are kept.

To open the review as a person does, open Candidates (`Ctrl+Shift+K`) and click
#57, "Key the response cache by locale", then `src/cache.rs`, marked **Draft**. The draft's
composer sits under line 23; its buttons are below the fold at the default
height, so scroll the diff to reach them. Don't click a diff gutter in a
revision without the fix for #3417: that starts a comment the cached review has
no authority for, and the app panics. A steps file:

```sh
evidence env python3 -I "$tool/tests/fixtures/offline-review-cache.py" >/dev/null
evidence cli project open '{fixture}/home/project' >/dev/null
evidence drive wait 'Projects' --timeout 60 >/dev/null
evidence drive key ctrl+shift+k >/dev/null
evidence drive wait 'Key the response cache' --timeout 60 >/dev/null
evidence drive click 'Key the response cache' >/dev/null
evidence drive wait 'read only' --timeout 30 >/dev/null
evidence drive click 'Review src/cache.rs' >/dev/null
evidence drive wait 'empty locale' --timeout 30 >/dev/null
evidence shot offline-review
```

The row appears once the daemon has read the project's pull requests.
`tests/offline_review_cache_fixture.py` checks the rows the
script writes against the tables `crates/cagents-window-store` creates, and that the
forge lists #57 at the cached head; the native review is what shows the app
reads them.

## A failed automatic terminal completion

Development builds under `native-evidence` refuse a pending terminal's completion
save while `home/.config/fixture-pending-terminal-save-error` exists in
`CAGENTS_EVIDENCE_FIXTURE`. Create the file before opening a terminal. Its worker
starts normally; the fixture refuses only the edit that clears the pane's pending
flag. Remove the file and use the terminal's existing Try again control to exercise
completion of that same worker.

This simulates a save error in the actual daemon and native UI. It does not
simulate SQLite contention or an execution retirement, and contacts no provider.
The fault is absent from builds without the `development` feature.

`tests/fixtures/pending-terminal-save-scene.sh` exercises this refusal in a
native before/after pair: it types into the shell while saving fails, retries
once while the fault remains, then removes the fault and retries saving. It
records the pending flag and the holder-owned shell's PID/start time to
separate worker launches from the UI's interactive PATH probes. The recovered
shot also checks keyboard focus by typing immediately after Retry save.

The scene checks the exact pane/terminal IDs and pending flag before and after
recovery, as well as the original worker's PID/start time and fixture working
directory. It waits for the selected workspace's empty draft and visible terminal
output before typing. `SCENE_SHOT_PREFIX=narrow-` keeps a second layout's images
separate; the app's responsive inspector state is preserved. Single-word OCR
locators tolerate split text runs. The unique `Retry` locator targets the existing
**Retry save** button even when OCR splits that label into two boxes.

## A copy whose text changed

A message's Copy reads its whole text from the daemon's transcript store,
which refuses the read if the item changed after the snapshot the app copied
from. That happens only when a provider rewrites the item within the few
milliseconds a read takes, so development builds under `native-evidence`
refuse every such read as changed while
`home/.config/fixture-text-copy-changed` exists in `CAGENTS_EVIDENCE_FIXTURE`.
The store's sources stay as they are, so the app has nothing newer to read
and says so beside the Copy that was clicked. Remove the file and the same
Copy succeeds. Only the conversation's own items are refused; a subagent's
copies are unaffected.

```sh
scripts/native-evidence env touch '{fixture}/home/.config/fixture-text-copy-changed'
# Click a finished reply's Copy, and capture what it says.
scripts/native-evidence env rm '{fixture}/home/.config/fixture-text-copy-changed'
```

This covers the store noticing the change first. When the app's snapshot sees
it first, the app reads the item again before the store answers; the unit
tests in `text_copy::tests` cover that order. The fault is absent from builds
without the `development` feature, and contacts no provider.

## An interrupted chat cache read

Start a native-evidence session with the offline Claude fixture. Open a chat
and its **Files changed** panel, then arm either refusal before the panel next
reads: choosing **More files** or a file's edit history, or a new edit the
panel follows by itself:

```sh
# Refuse a read as though the requesting view was hidden.
scripts/native-evidence env touch '{fixture}/refuse-chat-cache-read-hidden'

# On a separate attempt, refuse a read as though its attachment changed.
scripts/native-evidence env touch '{fixture}/refuse-chat-cache-read-attachment-changed'
```

The development daemon consumes the marker on the next visible, attached
Files changed read; text copies, which also run in the background for long
messages, leave it alone. The panel sends a refused read again at once, so a
single marker shows no notice: the refusal is recovered from before it is
drawn. Arm both markers to see the notice the second refusal leaves, with
**Try again**; the panel also reads again by itself with the next edit or
when the chat is next shown. The fixture leaves the cached data, visibility,
and attachment in place.

To give the offline chat a file to review, configure a successful `Edit` in
the synthetic provider's `fixture-tools.jsonl` and send a prompt before opening
the panel, as described in [scripted tool calls](chat-composer-fixture.md).

## A copy whose text is unavailable

While `home/.config/fixture-text-copy-unavailable` exists, the same store
refuses every conversation copy as though its cache no longer held the text,
as after the item was trimmed from it. Removing the file lets the same Copy
succeed again.

```sh
scripts/native-evidence env touch '{fixture}/home/.config/fixture-text-copy-unavailable'
scripts/native-evidence env rm '{fixture}/home/.config/fixture-text-copy-unavailable'
```

## An offline Oh My Pi

`native-evidence start SIDE --omp` (or `pair ... --omp`) installs
[`tests/fixtures/omp-child-errors.py`](../tests/fixtures/omp-child-errors.py)
as the fixture's `omp`, through
[`tests/fixtures/fixture-omp.sh`](../tests/fixtures/fixture-omp.sh). It answers
the app's `omp --mode rpc-ui` requests offline, for one conversation named
"OMP diagnostic fixture" whose two subagents failed. Retained worker's
diagnostic is larger than a child transcript keeps but within what the daemon
retains, so Details shows a shortened preview and Copy details copies the
original. Refused worker's is larger than the daemon retains, so only the
preview remains. Each diagnostic's last line states its byte count, which the
preview leaves out. Send `retry-cannot-start` to add Retry worker, whose
automatic retry fails before another `agent_end`. Its transcript shows the
provider's original failure reason. Without `--omp`, the app sees Oh My Pi
as not installed.

Use the prompt `yield-before-result` in a managed run to replay a prompt that
yields while background work keeps the chat active. The chat shows both
replies, and the run result contains the requested review alone.

Use `late-failed-result` to see a cost-cap notice after the background reply
finishes. `late-failed-result-after-switch` delivers that failure while the new
conversation's turn is still active.

The peer's command catalog lists `wait-for-extension` as an extension
command. Sending `/wait-for-extension` gets the acknowledgement legacy OMP
gives, without `agentInvoked`, then an independent extension delivery and
reply, with token usage, finish and the peer reports idle while the
command's own result is still pending. Creating
`home/.config/fixture-omp-release-extension` in the fixture sends that
command's local-only `prompt_result`; remove the file before holding another.

```sh
evidence cli --json agent send AGENT /wait-for-extension
evidence env touch '{fixture}/home/.config/fixture-omp-release-extension'
```

```sh
evidence cli --json agent spawn --provider omp --surface chat \
    --repository '{fixture}/home/project' --prompt 'Run the offline check.'
```

To replay a late roster reply, run `evidence env touch
'{fixture}/home/.config/fixture-omp-stale-roster'` before opening a new OMP
chat. Records worker should appear under **Finished** after the roster arrives.
Open it there to read its saved reply.

To open a conversation Oh My Pi compacted, run `evidence env touch
'{fixture}/home/.config/fixture-omp-compacted'` before opening a new OMP chat.
It starts from the summary, with 248 messages in its session file: scroll up to
"Survey the lighthouse before anything else.", or find "lighthouse".

## An offline Codex

A session started with `--codex PEER`, or a `pair` given it, has a `codex` on
the fixture's PATH that runs one of the offline app-server peers in
`tests/fixtures`. A plain start installs no Codex; a real executable requires
the separate option below.

| PEER | Script | Each prompt |
| --- | --- | --- |
| `tool-rows` | `codex-tool-rows.py` | plays one turn of MCP, dynamic and function tools, collaboration calls, a hook prompt, image generation, a compaction, a renamed and edited file, and a diff, started then completed |
| `child-errors` | `codex-child-errors.py` | reports subagent diagnostics before a failed turn. `failed-turn`, `retry`, `disconnect`, `closed-after-finish` and `auth-required` pick the neighbouring cases. `pending-approval` leaves the child Quinn waiting on its command approval, so its transcript's bar says it waits for your permission. `delete-with-pending-approval` deletes a child after it asks for command approval. `delete-with-late-approval` sends a second approval after deletion. `request-limit` leaves 130 approvals pending, two more than cagents holds. |
| `terminal-escape` | `terminal-escape-codex.py` | streams terminal escapes; see the script for the file that completes the stream |
| `usage-resets` | `codex-usage-resets.py` | reports invented usage and reset credits; consumes update only its private fixture state |
| `permission-review` | `codex-permission-review.py` | asks to run a command and waits on its approval: "clean" asks to delete old builds outside the worktree, "deploy" to deploy to production, "report" to run a script longer than the card, "notes" to write Markdown from the shell, "build folder" to run a command whose reason has two lines and whose own text names a folder, "backup" to run a command sent with a field Codex doesn't have, "install" to install packages with network access, extra permissions and rules to remember, "mirror" to remember a command and a host too long for one line of a narrow card, "long mirror" to offer a 250-character host rule alongside a one-time approval, "permanent mirror" to offer the same rule without a one-time approval, "change files" to edit, add and delete a file, "change many files" to edit forty, "change a large file" to edit one file and another whose patch is too large for the card to show, anything else to run the tests. A permission request sent to a reviewer, such as the Permission reviewer, is answered in a sentence instead: allow the tests, deny the deletion, and leave the deploy for the person after reading two files. What you write in that chat gets an ordinary reply. With `home/.codex/fixture-user-items`, what each turn was sent shows in its chat too, as it does with Codex. A chat whose title, the first line of its first prompt, includes "take your time" keeps that run deciding for 25 seconds first. One that includes "stop responding" hangs it, and "stop responding once" hangs only the first run, so cagents ends it after six minutes and the next one decides. "crash once" ends the first run's app server mid-turn |

`start` copies the peers and their shared helpers into
`TASK/fixture/libexec/codex`, since the peers load their transport from beside them, creates `home/.codex`, and
installs [`tests/fixtures/fixture-codex.sh`](../tests/fixtures/fixture-codex.sh)
as `bin/codex`. That passes the fixture as the peer's private root and
`$HOME/.codex` as `CODEX_HOME` unless the app names another, and every peer
checks that both are private to you. Each start installs the peer afresh, so a
seed doesn't carry one into a session that didn't ask for it.

In a terminal pane the same `codex`, run without a subcommand, hands over to
[`tests/fixtures/codex-terminal.js`](../tests/fixtures/codex-terminal.js)
under `node`, as an npm installation of Codex runs, so cagents recognizes the
terminal as Codex. `codex PROMPT` starts on that prompt: a turn for it in
`home/.codex/fixture-terminal-turns.json` draws its steps and stays working,
with its rollout held open and the turn unfinished, which is what cagents
reads a Codex terminal's activity from, and it names the terminal after the
turn's `title`; any other prompt gets an invented reply and finishes, and a
chat that then takes the conversation over shows that turn.
[`codex-by-hand-to-chat.sh`](../tests/fixtures/codex-by-hand-to-chat.sh) switches
such a Codex to chat, run from a `pair` with `--codex tool-rows` at 1500x900.

```sh
scripts/native-evidence --remote fw16 --task ~/.local/state/cev/pr1234-rows \
    pair --before origin/main --after . --steps rows.sh --codex tool-rows
```

The peers model the app-server protocol only: no provider, account, model or
network is contacted. The `tool-rows` peer also answers the app's account
check, `codex app-server` over stdio: with an `account/rateLimits/read`
result in `home/.codex/fixture-rate-limits.json`, such as
[`fixtures/accounts/codex-rate-limits-read.json`](../fixtures/accounts/codex-rate-limits-read.json)'s
`result`, the account shows those figures; without one, it reports no usage.
The `usage-resets` peer also exercises account usage and explicit reset
consumption with invented credits. The other peers leave the app's account and
usage-limit handling unexercised, and no peer verifies live account credentials.

With `home/.codex/fixture-saturated-children` present, the `child-errors` peer
starts with 32 followed children and one listed child. Send `Add a subagent`
to exercise retirement while Atlas receives another transcript item. Then send
`Restart Cedar` to see fresh activity from a listed child while all transcript
slots are occupied.

With `home/.codex/fixture-unnamed-child` present, the `tool-rows` peer's
collaboration calls and thread listing report its child without a nickname,
and only the child's own thread read names it Quinn: a child discovered before
Codex named it.

With `home/.codex/fixture-goals` present, the `tool-rows` peer takes `/goal` as
Codex does: an active goal starts the thread's next turn by itself, after an
interrupt too, and is complete after two finished turns. Without it, the peer
refuses the calls as an older Codex would.

With `home/.codex/fixture-nested-child` present, its thread listing also
reports a subagent the child spawned earlier, Ada, which never runs live. Like
Codex, the peer lists a child it hasn't loaded since it started as
`notLoaded`, and refuses to read Ada until the child's own read has loaded it:
the state a restarted daemon restores nested subagents from.

With `home/.codex/fixture-multi-agent-v2` present, each prompt to the
`tool-rows` peer plays a turn of Codex's second multi-agent version instead, as
Codex 0.172 sends one. It starts two subagents, Arendt and Hume, and announces
each only with a `subAgentActivity` item: no `thread/started` and no
collaboration call names either. It waits for both to report, then sends
Arendt a follow-up, whose text Codex keeps encrypted and so never shows, and
Arendt reports again in a second turn before the conversation answers. Each
child's turn history lists all of its turns, newest first, so a reopened chat
reads every report's answer back.
The thread listing names each child, with its agent path, once its turn has
started, so a chat opened before the prompt lists none. Create the marker
before the prompt, as with `evidence env touch
'{fixture}/home/.codex/fixture-multi-agent-v2'` in a steps file.

To see access that outlasts a permission change, start a native session with
`--codex tool-rows`. Before opening a fresh chat, set up its private home.

```sh
evidence env touch '{fixture}/home/.codex/fixture-user-items'
evidence env sh -c 'echo turn >"$HOME/.codex/fixture-turn-access"'
```

Start in **Read only** and send “Check the release notes for breaking API
changes.” While the network request waits, choose **YOLO** in the permission
menu. Leave the approval card to the app, which answers for that turn once
Codex confirms the mode. When the chat says it is checking the release notes,
choose **Workspace write** and reopen the menu. The original turn keeps its
network access until you stop it. The peer makes no network calls.

Repeat in a new **Read only** chat after changing `echo turn` to `echo child`.
This time Quinn asks. The parent finishes once the app answers. Choose
**Workspace write** and inspect the menu while only Quinn runs. Send “Check
our local changes too.” The new turn asks for nothing and you can stop it
without ending Quinn’s work. Stop Quinn separately to end the grant.

With `home/.codex/fixture-elicitation.json` present, each prompt to the
`tool-rows` peer instead asks the app an MCP form, as Codex relays an MCP
server's elicitation: the file's `"message"` and `"requestedSchema"`. The turn
stays working until the form is answered, then says what came back. To ask
whether an MCP tool may run, as Codex does, give an empty object schema, a
`"serverName"`, and `"_meta"` such as
`{"codex_approval_kind": "mcp_tool_call", "persist": ["session", "always"],
"tool_name": "deploy", "tool_params": {"berth": "north quay"}}`.

The `tool-rows` peer also reads an optional `model/list` result from
`home/.codex/fixture-models.json`. Its nonempty `data` array needs a `model`
ID on each entry; `displayName`, `supportedReasoningEfforts`,
`defaultReasoningEffort` and `isDefault` use the app-server's field names.
A new thread reports the requested model or the catalog's default (the first
entry when none is marked), and reports an effort only when the launch chose
one. Model and effort overrides sent with later turns are retained when the
fixture thread resumes. Without the file, it keeps the usual `fixture-mini`
catalog. This exercises catalog and selection handling, without checking
which models or efforts a live account can use. Permissions chosen in the
chat are retained too, and count over `home/.codex/fixture-permissions.json`.
With `home/.codex/fixture-forgets-sandbox` present, a resumed thread has the
sandbox `config.toml` names instead, or read-only, as in Codex 0.157.1.
With `home/.codex/fixture-unconfirmed-model` present, thread start/resume omits
the model field while turns keep their ordinary activity and completion frames.
Remove the marker to report the selected model on the next start/resume.
`home/.codex/fixture-turn-pause` optionally holds a number of seconds from 0
to 300 for the peer's busy turn, instead of its usual six-second pause.
The footer scene uses 20 seconds so native capture can show confirmed running
work without depending on how quickly OCR and screenshot conversion finish.
`home/.codex/fixture-turn-start-delay` optionally holds a number of seconds
from 0 to 30 to hold each `turn/start` response and its turn's notifications.
Codex learns a turn's id only from those, so this shows a message the daemon has
accepted whose turn has not begun, and what is sent meanwhile. The peer accepts
a `turn/steer` naming its active turn. With `home/.codex/fixture-user-items`
present, the peer reports each prompt and steer as a `userMessage` item of its
turn, as Codex does, so the reader's own messages appear in the transcript.
Without it, a sent prompt and its attachments never show, so create it before
capturing anything sent from the composer. With `home/.codex/fixture-unread-steers`
also present, a steer is accepted but not reported, as Codex takes one in only
after the step under way, so pressing Stop shows what becomes of a message Codex
never read.
While `home/.codex/fixture-hold-thread-resume` is present, and for at most 30
seconds, the peer leaves each `thread/resume` unanswered and appends its thread
to that file, as when Codex reads a long conversation it reopens. Remove the
file to let it answer.
`home/.codex/fixture-turn.json` replaces the peer's tool and subagent rows with
one ordinary turn: `{"name", "items", "answer"}` name the thread, list completed
app-server items such as `commandExecution` and `fileChange`, and give the
reply. An optional `"threadId"` UUID keeps the conversation's ID across
captures, `"running"` holds the turn working mid-task, with its `"thinking"`
streamed word by word meanwhile, and `"tokenUsage"` publishes its context
counts. `"failure"` ends the turn on its `"message"` instead of the answer,
after `"retries"` attempts to reconnect. Without the file the thread is named `Offline tool rows`. A thread that
`home/.codex/session_index.jsonl` names, as a seeded workspace's are, keeps
that name either way. The sidebar's row is the `Open channel NAME` target that
`evidence drive click` takes, not screen text. For example, to capture a sent
prompt with a file attached:

```sh
evidence env sh -c 'c=$CODEX_HOME; touch "$c/fixture-user-items"
printf %s "{\"name\": \"Read the budget\", \"items\": [], \"answer\": \"One sheet.\"}" >"$c/fixture-turn.json"'
evidence cli project open '{fixture}/home/project' >/dev/null
evidence cli --json agent spawn --provider codex --surface chat \
    --repository '{fixture}/home/project' --prompt 'Fixture: read the budget.' >/dev/null
evidence drive click 'Open channel Read the budget' >/dev/null
evidence drive wait 'One sheet.' --timeout 20 >/dev/null
evidence drive click 'Attach files and more actions' >/dev/null
evidence drive click 'Attach files or images' >/dev/null
```

With `--portal gtk`, `ctrl+l`, the file's path and `Return` choose it in the
file chooser; then click `Message`, type and press `Return` to send.
Create `home/.codex/fixture-turn-audit.json` containing `[]` to record the last
16 accepted turn IDs and the actual requested model/effort fields, including
only fields present in the request. This private audit excludes prompt input and
helps compare a native selection with the request received by the peer. Writers
share a sibling file lock and replace the JSON atomically, so concurrent fixture
processes using the same private home retain their records up to that limit.

[`tests/fixtures/chat-footer-scene.sh`](../tests/fixtures/chat-footer-scene.sh)
captures a draft, a started conversation, the open model picker and a selected
high effort for Claude and Codex. Run it in a fresh `--codex tool-rows` session,
as `wide` at 1500×900 or `narrow` at 900×900. Prepare a new task once before
capturing: start and stop a side, run the scene as `prepare` while it is stopped,
then `save-seed`. This removes the bootstrap's private account catalog cache,
so both starts probe the prepared catalogs. For a remote `pair`, use a steps
file containing `CAGENTS_EVIDENCE_TASK=$task
"$tool/tests/fixtures/chat-footer-scene.sh" wide` (or `narrow`). The scene
copies the recorded Claude catalog and writes an invented offline Codex
catalog only into the fixture. It exercises the native controls and the
provider protocol peers, without contacting either provider.

For native sign-in controls, prompt the `child-errors` peer with `auth-required`.
It refuses `turn/start` with an explicit authentication error. Put a whole number
of seconds in `home/.codex/fixture-sign-in-seconds` to keep the fake `codex login`
terminal open while **Signing in…** is visible; `login status` stays immediate.
This exercises the app's recovery controls and login-terminal lifecycle without
authenticating an account or contacting a provider. It does not verify provider
credentials or account changes.

### An automatic account switch

The `tool-rows` peer can play a second Codex account. A home's
`fixture-account-email` names the login its account check reports, so a
second linked home is a different account rather than a login conflict. With
`fixture-account-key` in a home, its account is an API key, which has no name and
no plan limits. With
`fixture-rollouts` in a home, a new thread writes a minimal rollout under
`sessions/`, as Codex keeps one; a peer asked to resume a thread it doesn't
know takes it over when its own home has that rollout, as it does once an
account switch has copied it there. The switch copies only the rollout, so the
conversation shows only what follows it. In the home that played the thread,
the peer also keeps its last finished turn beside the rollout, as
`turn-THREAD.json`, and the peer that next resumes the thread there replays it,
as Codex replays a rollout: after the daemon is killed and its Codex servers
with it, a reconnected conversation shows what it had said. It replays only that
last turn unless `fixture-thread-history` is also in the home; then it keeps the
thread's every finished turn and serves them newest first, as many at once as it
is asked for, as Codex pages a resumed thread, so a restarted conversation reads
back to its first prompt, page by page. A turn still under
way then is not kept. What a turn starts with (model, effort and permissions) is
recorded in the rollout too, unless `fixture-settings-unrecorded` is in the home.
Each finished turn is also appended to the rollout as Codex
records it, with an `apply_patch` call and a `FileChange` item for each edit,
so what reads the rollout alone, such as a finished automation run's history,
shows the turn and its edits. Give each home its own
`fixture-rate-limits.json`, with `{"ordinaryUsageAllowed": false}` on the
account that should send its conversations elsewhere, and choose automatic
routing with `cli account default codex automatic`.

To make a running conversation report its own usage limit, add
`fixture-enforce-usage` to its account home and set `ordinaryUsageAllowed`
to `false` after an initial turn. Its next turn fails with Codex's
`usageLimitExceeded` error. Give the alternate's cached usage a near-term
`resetsAt` to let that observation expire before the next send.
`fixture-rate-limits-delay` in the alternate's home delays the stdio usage
reply by up to 30 seconds, so the send can wait, be cancelled, or time out.
If `fixture-rate-limits-audit` exists, the peer appends one line at the start
of each stdio usage read.
`fixture-signed-out` in an account home revokes its login: reads of the account
say that it is signed out, and a turn fails with Codex's own words for it.
`codex logout` writes it. Remove the file to sign the account in again.

To make that switch meet a busy daemon, create `.cagents-fixture-hold-switch`
in the fixture `HOME`. In a debug daemon whose `HOME` is inside a
native-evidence task, a switch that arrives while the file exists finds the
control gate held, as by a long operation such as an update, for at most two
minutes: it waits there for its deadline and is refused. To have the daemon
busy before the switch reaches it, so that even its connection waits, write
`exclusive` to `.cagents-fixture-hold-preflight` instead and run `cli daemon
preflight`; its client gives up after a few seconds, and the daemon keeps the
gate held. Without that word the preflight is held as a slow ordinary request,
which only requests that need the daemon to themselves wait for. Remove the
file to free the daemon. Release builds and any other home ignore both.
[`tests/fixtures/account-switch-busy-scene.sh`](../tests/fixtures/account-switch-busy-scene.sh)
prepares both accounts and plays the refused switch, sending again once the
daemon is free; see the script for its seed and the exit variant. With
`CANCEL=1` the scene cancels the waiting send instead, checks that the message
is still in the composer with nothing reported, frees the daemon and sends it
again. With `VARIANT=exclusive` that cancel lands before the switch reached
the daemon; otherwise the daemon withdraws the switch it was holding.

A switch the daemon refuses for a reason of its own needs no hold. Its
`diverged` variant writes a different copy of each rollout under the second
account's `sessions/`, as a conversation already continued on that account
would leave, so the daemon refuses to overwrite it before closing anything.
The scene then removes the copies and sends again.

### Two accounts' usage summaries

[`tests/fixtures/account-usage-scene.sh`](../tests/fixtures/account-usage-scene.sh)
shows how each summary of an account's usage leads: the chat footer's ring,
the status bar, and the rows of the composer's account picker and of the
status bar's accounts menu. It gives two offline Codex accounts invented
figures through the `tool-rows` peer: `first@invalid` has spent 95% of its
5-hour window and 20% of its week, `second@invalid` 10% and 70%. Start with
`--codex tool-rows --height 900`; a steps file runs `CAGENTS_EVIDENCE_TASK=$task
"$tool/tests/fixtures/account-usage-scene.sh" capture WIDTH`, naming the
session's width. It needs no seed: it links the second account, and for each
theme in `THEMES` (default `light dark`) relaunches the app on fresh figures
and captures the draft, the composer's picker opened with the account
shortcut, and the accounts menu.

### Usage history behind the cached figures

[`tests/fixtures/account-history.py`](../tests/fixtures/account-history.py)
gives every account in an instance's usage cache ten days of invented
history that ends at the figure the cache holds now: bursty use through
working hours, idle nights and weekends, resets where each window's reset
falls, and unobserved nights and evenings. Once the app has read the
accounts, run it on the build host with the instance's cache directory,
such as `"$tool/tests/fixtures/account-history.py"
"$XDG_CACHE_HOME/cagents-development"` through `native-evidence env`; pass
`--days` for a shorter history. It refuses a directory outside a fixture
root.

[`tests/fixtures/account-forecast-scene.sh`](../tests/fixtures/account-forecast-scene.sh)
puts the two accounts of the usage summaries scene behind that history and
captures what the forecasts show: the status bar's accounts menu, an
account's details in it, the Accounts pane, and the pane with the pointer over
its chart where the side draws one. Start with `--codex tool-rows --width 1500 --height 900`; a steps
file runs `CAGENTS_EVIDENCE_TASK=$task
"$tool/tests/fixtures/account-forecast-scene.sh" capture`. It needs no seed,
and for each theme in `THEMES` (default `light dark`) relaunches the app on
fresh figures and fresh history.

## Usage reset evidence

`tests/fixtures/usage-reset-scene.sh` prepares invented Claude and Codex
allowances in a running native-evidence task. Start with `--codex usage-resets`
on both sides. Run these commands on the build host, with
`CAGENTS_EVIDENCE_TASK` naming that task; hosted agents use plain SSH:

```sh
tests/fixtures/usage-reset-scene.sh seed   # once, before save-seed
tests/fixtures/usage-reset-scene.sh serve  # after each start restores the seed
scripts/native-evidence cli account info --account claude/system --refresh
scripts/native-evidence cli account info --account codex/system --refresh
```

`seed` refuses an existing reset state, creates `.cagents-reset-fixture` under
the private fixture root, and populates each private provider home. Claude has
a Fable grant with two resets, an account grant with one, and an available
recurring session reset; the Fable grant is the next usable grant. Session
usage is 82%, weekly usage 96% and Fable
usage 100%. Codex has two reset credits, a session at 90% and a week at 100%.
Counts, timestamps, identities and messages are invented.

`serve` binds a loopback HTTP listener and writes the Claude home's
`fixture-reset-api.json` with its address. The debug-only Claude reset
transport recognizes that marker under the marked fixture root and sends
only the literal fake bearer `cagents-fixture-only`; it does not read real
credentials. The listener accepts only that bearer and the invented
organization. Like Claude's service, it offers reset programs only to
Claude Code's CLI surface: a usage read whose agent is not `claude-cli/…`
gets `cedar_ember` and `juniper_tide` as ineligible with
`ineligible_reason: "surface"` and no grants, and a spend from such an agent
is refused as `{"result": "ineligible", "reason": "surface"}`. Each served
grant reports `percent_used` for the limits it clears, from the current
usage. Its private HOME/runtime lets native-evidence stop identify and end
it with the rest of the task. Start the listener again after restoring a
seed, since an old port does not identify the new session.

Open Accounts and capture the usage view. Spawn a synthetic Claude chat with
`--model fable`: its initial turn reports the Fable limit and stops, providing
the limit-card comparison. Capture the reset confirmation and cancel it first.
On the after side, a confirmed reset updates `fixture-usage.json`, the count,
and the next fake turn's live usage. A Fable reset preserves account windows.
The default Session + Weekly reset preserves Fable. No real reset is consumed.
The recurring session route deliberately has no
server idempotency: `session_post_count` records every submitted POST so a
client contract can verify that an uncertain request is never sent again.

For recovery evidence, `usage-reset-scene.sh mode claude disconnect` makes a
claim persist before closing its connection; the refresh sees the true state,
and replaying the original idempotency key spends nothing further. Use
`mode claude error` for a refusal before spending. Codex accepts those same
modes. `mode claude unconfirmed` spends once but answers HTTP 200 with
`result: unavailable` and `reason: reset_unconfirmed`; the same key then
answers `already_used` without another spend. Restore the seed before each independent comparison so both sides
start with the same counts. For a limited account without a reset action, use
`mode claude depleted` or `mode codex depleted`: these set the relevant window
to 100% and all reset counts to zero, without submitting a consume. Claude
turn frames are refreshed too, so the Fable card stays limited without an
available reset. To hit the limit again while retaining the remaining resets,
use `mode claude limited` or `mode codex limited`. This updates the relevant
usage windows without changing reset counts, prior claims or consume counts.
`mode claude fable-unused` sets Fable usage to 0% and clears the Fable wall
without changing grants, so the Fable reset has nothing to refill and is shown
as "nothing to refill yet" while the account reset stays available.
Use `mode claude availability` to add paused, future, limit-required,
unexplained and unknown-scope resets to the same inventory.
`mode claude unread` answers both reset reads with HTTP 429 while usage still
reads, so an account keeps its earlier usable resets as "last checked" with the
time, and any other as "couldn't be checked";
`partly-unread` refuses only the reset list and still answers the read at a
limit. Any other mode ends that. `mode claude many-limits` uses up the week on
an account whose one reset clears every weekly limit.
Codex then fails a turn only while ordinary usage is blocked; after a fake
reset it emits an ordinary completed assistant reply, so the native flow can
verify that work continues. Mode changes share the service's state lock.

`usage-reset-scene.sh next-grant fable|account` selects one of the two
existing grants as `next_grant_id`. By default, the account grant clears
Session and Weekly. The Fable grant clears its model window. The selector preserves
usage, counts, claims and identity, and rejects missing, exhausted, paused or
unusable grants. It does not submit a consume. As in Claude Code, the next
grant is only the suggested one, so it changes nothing cagents shows or
offers: the service accepts a claim for any usable grant and answers
`ineligible` for a paused or unusable one. Use it to check that cagents
ignores the suggestion; choose scope confirmations with `--scope` or the
reset picker instead.

Run `usage-reset-scene.sh mode claude weekly-fable` on a fresh seed to give the
account grant the Weekly and Fable scopes. Accounts shows both the Fable and
Weekly + Fable grants. In a synthetic Claude chat at the Fable limit, open the
reset picker, select **Weekly + Fable**, and cancel the confirmation. A fake
claim for that grant clears Weekly and Fable and leaves Session usage intact.

For Claude plan-label evidence, `usage-reset-scene.sh plan NAME` accepts
`pro`, `max5x`, `max20x`, `ultra` or `unknown`. It changes the fake profile's
`organization.plan_display_name`, its tier/type metadata, the debug marker's
optional `subscription_type` and `rate_limit_tier`, and the usage report's
legacy subscription type. Email, organization UUID, usage windows, reset
counts and prior claims stay unchanged; the switch never submits a consume.
Refresh account usage after switching plans. The fake auth status and
`get_usage` responses continue to omit display labels and tier metadata,
matching the installed client; the extra information comes from the fake
profile and cached-metadata marker.

For Claude login-change evidence, `usage-reset-scene.sh login EMAIL` accepts
only an address at a reserved example domain, such as `other@example.com` or
the seed's `fixture@example.test`, and changes
only the fake profile and auth-status email, plus the marker's email when
present. Organization UUID, plan, usage windows, reset counts and prior claims
stay unchanged; it never submits a consume. Refresh account usage afterwards.

Pro reports `Pro`. Max cases report the label `Max` with the known cached tier
IDs `default_claude_max_5x` and `default_claude_max_20x`. Ultra reports `Ultra`
while its legacy subscription remains `max`; its profile uses the confirmed
`default_claude_max_20x` tier, `claude_max` organization type and null
`seat_tier`. The unknown case reports `Fixture Horizon`
with the invented `fixture_horizon_unknown_tier`, also retaining legacy
`max`, so a reader can verify that unfamiliar labels are not collapsed into
an older plan. The unchanged default scene reports `Max` without a tier.
Plan switches work before or after starting the fake service and retain its
current loopback address.

The service and Codex peer share `fixture-reset-state.json` files guarded by
file locks. Their offline contracts run with
`/usr/bin/python3 -I -B tests/usage_reset_fixture.py -v`. These verify fake
read/consume behavior and transport ambiguity; they do not qualify the live
Claude endpoint, real Codex credits or the native UI.

## A real Codex in the fixture

Use a real executable when the test depends on Codex's history reader,
thread writer lock or app-server socket behaviour:

```sh
scripts/native-evidence --remote fw16 --task ~/.local/state/cev/pr1234-codex \
    start after --codex-executable /absolute/path/on/fw16/to/codex
```

`--codex-executable` and `--codex` are mutually exclusive. The selected path
must name a readable regular executable ELF on the execution host. Before
waiting for the native lock, the runner reads and snapshots its bytes without
executing it. A queued session keeps that snapshot if the original path is
replaced. Normal fixture preparation installs a fresh copy as
`TASK/fixture/libexec/codex/codex`, with a `bin/codex` link pointing to it.
The copy is mode 0755 and inherits no set-id bits, extended attributes or
capabilities. `TASK/session/codex-executable-installed.json` records the
source path, source/snapshot/copy identities and SHA256 hashes; retain that
receipt with each case's evidence. Each start installs only what it asks for,
so a later plain or fake-peer session cannot inherit the real executable.

Only the executable is copied. The app and provider use the fixture's private
HOME and XDG directories, starting from the runner's empty environment; no
provider config or credentials are imported. For offline history tests, seed
invented data under `TASK/fixture/home/.codex`, configure an offline model
provider there, and keep the rollout's `session_meta.model_provider` equal to
that provider. Use
[`codex-resume-history.py`](../tests/fixtures/codex-resume-history.py) for
turn-framed history and
[`tests/codex_resume_history.py`](../tests/codex_resume_history.py) for a real
app-server example that sends no model prompt. Save the stopped fixture with
`save-seed` before the comparison. This isolates state and credentials; it
does not sandbox the real executable's network access.

## Resume and retirement fixtures

| Need | Helper |
| --- | --- |
| A populated saved Claude conversation before starting a provider | [`tests/fixtures/claude-resume-history.py`](#saved-claude-history) |
| A permanent startup refusal for an already retired synthetic Claude actor | [`tests/fixtures/native-retired-ownership.py`](#a-permanent-retired-actor-refusal) |
| A pane Close the registry refuses and keeps the pane through | [`.cagents-fixture-refuse-close`](#a-refused-pane-close) |
| A terminal that keeps its selection and Find results after a refused Clear scrollback | [`refuse-clear-scrollback`](#a-refused-scrollback-clear) |
| Saved Claude terminals after a reboot, one of them cleared with `/clear` | [`tests/fixtures/cleared-terminal-recovery.py`](#saved-claude-terminals-after-a-reboot) |
| A long Codex turn that lost its connection and failed, then another message after it, and one that failed on an unknown error | [`tests/fixtures/failed-turn-scene.sh`](../tests/fixtures/failed-turn-scene.sh), run as [`reboot-scene.sh`](#a-computer-that-lost-power) is, with `--codex tool-rows`; its header lists its shots |
| A chat whose agent is gone, what a message sent there does, one whose start fails, chats whose daemon aborts under an open window, a long chat read on after its idle agent was stopped, an Antigravity chat read without its agent, and the settings such a chat names | [`tests/fixtures/ended-chat-scene.sh`](../tests/fixtures/ended-chat-scene.sh), run as [`reboot-scene.sh`](#a-computer-that-lost-power) is; its header lists its shots |
| Five agents and a terminal cut off by a power cut or a crash of the background service: at work, with a message queued, with a background command, finished, and waiting for an answer | [`tests/fixtures/reboot-scene.sh`](#a-computer-that-lost-power) |
| A saved terminal whose conversation another terminal holds, after the daemon restarted | [A saved terminal another pane resumed](#a-saved-terminal-another-pane-resumed) |

### A refused pane close

A debug daemon refuses the next pane Close as it refuses one whose pane
changed while closing, when its `HOME` lies inside a native-evidence task and
holds `.cagents-fixture-refuse-close`. The marker is removed, so the Close
after it goes through. Create it between steps, for example with
`scripts/native-evidence env sh -c 'touch "$HOME/.cagents-fixture-refuse-close"'`,
then close a pane to see the window keep it and say so.

### A refused scrollback clear

In a native-evidence session with an ordinary shell, select terminal text and
open Find on a term in scrollback. Run `scripts/native-evidence env sh -c
'touch "$CAGENTS_EVIDENCE_FIXTURE/refuse-clear-scrollback"'` to make the fixture
daemon refuse the next Clear scrollback with a full-queue reply. Choose
**Clear scrollback** from the terminal context menu. The pane, selection and
Find results stay in place and a notice reports the refusal. Choose
**Clear scrollback** again to verify the normal clear.

### Close a hosted legacy Codex actor without removing its pane

The `native-codex-close` example uses the production public control client to
publish, prepare and close one exact legacy Codex actor. This lets the still-saved pane
exercise a normal reconnect refusal after a UI relaunch. Build it through
`scripts/cargo-gate build --locked --no-default-features --example native-codex-close`
before taking the native lock, against the same protocol as the fixture daemon.

Run it only through the task's genuine-user `native-evidence env`, over plain SSH
when hosted. It refuses inherited `CAGENTS_AGENT_AUTHORITY` and requires that the
task marker, HOME, runtime and socket belong to the same private fixture. The
`prepare TARGET.json` mode takes `task`, `socket`, `scope`, `pane`, `native` and
`thread` fields, using the IDs of the already displayed ordinary user pane.
Save its JSON output and pass that unchanged to `close PREPARED.json`.

Start the ordinary empty native session first; `native-evidence cli` requires a
live session. For an initial legacy fixture, create a new channel with
`native-evidence cli channel spawn --repository "$task/fixture/home/project" --title 'Codex Fresh fixture'`,
where `task` is the absolute task directory on the execution host.
Use its channel ID for `scope` and new pane/native UUIDs in the target. Start
only your own isolated Codex listener at
`TASK/old/cagents-codex-NATIVE_UUID/control.sock`. `publish TARGET.json` inserts
one saved descriptor through the normal public model edit, requiring an existing
fixture channel, empty view and hosted-chat inventory, and no agent or resource
identity collision. It fixes the recipe to the private fixture Codex executable,
that legacy remote and the quoted `high` reasoning option. The descriptor has no
host proof, listener ownership or retained capability. Normal UI activation
obtains the real daemon proof and starts the conversation; the helper does not
inject a runtime or start an actor. Once the pane and inventory converge,
`prepare` captures the exact issued descriptor for the checked close.

For a read-only view after Fresh, run `observe TARGET.json` with the same scope
and pane ID. It authenticates as the fixture user, reads the workspace model and
chat inventory, and reports the actual pane, model identity, current native ID
and all inventory entries matching that current ID. The declared old native ID
and thread remain in `target` as request context; they do not constrain this
observation. An empty matching inventory remains an empty array. Observation
requires exactly one canonical Codex pane, but permits its thread, native ID and
owned-listener descriptor to change. It neither starts or attaches a provider
nor proves readiness, confirmed thread identity or listener ownership. These
reads are separate public requests, not an atomic model/inventory snapshot.

The `prepare` and `close` modes still require the saved pane and live inventory
to agree exactly, including the daemon-issued proof and complete recipe. They
reject moved, replaced,
ambiguous or managed-agent targets. Close uses that unmodified listed descriptor,
requires the checked `ChatClosed` acknowledgement, then verifies that inventory
no longer contains the actor and that the saved pane is unchanged. It does not
edit runtime state, recipes, proofs or the saved model. An error after Close can
mean the actor closed but a postcondition failed; inspect the evidence rather
than repeating the mutation.

An independently started app-server is separate from the hosted actor. Stop and
reap only the fixture server you own, recording its identity and socket absence,
before relying on its exit. A later Fresh completion for an unowned legacy
descriptor may use the existing absent-inventory close policy; it is not an
additional retained-close or execution-ended receipt.

### Saved Claude history

Seed a fresh private fixture with a parent-linked conversation before its first
native start:

```sh
fixture=/path/to/new/private/fixture
mkdir -p "$fixture"
touch "$fixture/.cagents-fixture-root"
python3 tests/fixtures/claude-resume-history.py "$fixture" --turns 50
python3 tests/fixtures/check-claude-resume-history.py
```

The generator writes 100 invented messages for 50 turns and prints the exact
thread, transcript and project paths as JSON. It launches no provider and uses
no credentials. It refuses an existing provider home and aliases of the real
account's Claude home. Use a fresh evidence task when its provider home already
exists. Save the stopped fixture with `native-evidence save-seed` so both sides
restore the same transcript and physical provider-home identity, then open its
project and choose **Resume chat** in the app.

### Saved Claude terminals after a reboot

[`tests/fixtures/cleared-terminal-recovery.py`](../tests/fixtures/cleared-terminal-recovery.py)
prepares a seed holding two saved Claude terminals, each launched as
`claude --resume ID`, to restore as they are after the machine restarts. In
one of them, `/clear` has moved Claude Code to a new conversation that has no
transcript yet. The other is still in the conversation it resumed. The
terminals run the synthetic provider's
[interactive form](chat-composer-fixture.md), so the daemon's real foreground
observation records each one's recovery hint. The script launches nothing
itself.

From the build host's User shell, in a fresh task with `TASK` its directory:

```sh
helper=tests/fixtures/cleared-terminal-recovery.py
scripts/native-evidence --task "$TASK" start before
python3 -I "$helper" history "$TASK/fixture"
scripts/native-evidence --task "$TASK" cli project open "$TASK/fixture/home/project"
scripts/native-evidence --task "$TASK" drive click main --settle 2
scripts/native-evidence --task "$TASK" cli terminal spawn --cwd "$TASK/fixture/home/project" -- \
    claude --resume a1b2c3d4-1111-4111-8111-000000003390   # prints the terminal ID
scripts/native-evidence --task "$TASK" cli terminal spawn --cwd "$TASK/fixture/home/project" -- \
    claude --resume a1b2c3d4-2222-4111-8111-000000003390
scripts/native-evidence --task "$TASK" cli terminal write FIRST_TERMINAL_ID $'/clear\r'
python3 -I "$helper" inspect "$TASK/fixture"   # hint_version 2 for the first, 1 for the second
scripts/native-evidence --task "$TASK" stop
python3 -I "$helper" reboot "$TASK/fixture"
scripts/native-evidence --task "$TASK" save-seed
```

The window adopts each CLI-spawned terminal as a pane. Wait until `inspect`
shows the hint versions above before stopping: observation and saving run in
the background. `reboot` stands in for a restart. Each record of the current
kernel boot in the stopped fixture's stores, including the panes' terminal
proofs and the session store's last boot, then names an earlier boot instead.
Nothing else changes. It refuses while anything holds a store open, and
writes `cleared-terminal-reboot.json` once. Every later `start` restores the
two panes as **Terminal unavailable**, and **Try again** relaunches each one.
The terminal then shows the conversation it resumed, or Claude Code's
conversation picker.

For the pane recovery refuses, spawn a third terminal before stopping, with
an option recovery doesn't know beside the conversation it resumes, and
`/clear` it too:

```sh
scripts/native-evidence --task "$TASK" cli terminal spawn --cwd "$TASK/fixture/home/project" -- \
    claude --resume a1b2c3d4-2222-4111-8111-000000003390 --fixture-unrecognized-option
scripts/native-evidence --task "$TASK" cli terminal write THIRD_TERMINAL_ID $'/clear\r'
```

`inspect` shows hint version 2 for it too. After the reboot its pane offers
**Open new terminal**, with **Try again** disabled. Left uncleared, its hint is
version 3, which confirms the conversation the command names, and **Try again**
runs the command again from the beginning, as it does for the same option
without `--resume`.

### A computer that lost power

[`tests/fixtures/reboot-scene.sh`](../tests/fixtures/reboot-scene.sh) starts
five offline Claude agents and a terminal, types a draft, kills everything the
fixture's daemon runs at once, makes each record name an earlier boot as
[above](#saved-claude-terminals-after-a-reboot), and opens the window again. It
shoots the workspace before and after and each chat after, and writes what
`cagents agent list`, `agent status` and `resume --list` say to
`logs/power-SIDE.txt` in the task. Its header lists the agents. Run it from a
steps file:

```sh
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reboot-scene.sh"
```

`reboot-scene.sh crash` leaves the boot as it is, so only the background
service and what it ran died.

### A saved terminal another pane resumed

A pane whose terminal is gone, while another terminal runs its conversation
under a daemon that adopted that terminal after a restart, as after an update
handoff or a crash. Start from a seed holding a saved Claude terminal that
resumed the Ordinary conversation of
[`cleared-terminal-recovery.py`](#saved-claude-terminals-after-a-reboot),
then, in a session of either side, with `TASK` the task's directory on the
build host and `SIDE` the session's side, `before` or `after`:

```sh
scripts/native-evidence --task "$TASK" drive click main --settle 3   # the saved pane
scripts/native-evidence --task "$TASK" cli terminal spawn --cwd "$TASK/fixture/home/project" -- \
    claude --resume a1b2c3d4-2222-4111-8111-000000003390
pkill -KILL -f "^$TASK/target-$SIDE/dev-runtime/cagentsd"
scripts/native-evidence --task "$TASK" cli terminal list   # a new daemon lists the spawned terminal
```

Killing only the daemon leaves the spawned terminal's holder running outside
the new daemon's process tree, which adopts it. **Resume session** on the
saved pane is refused while that terminal runs its conversation, and
**Close** removes the pane and leaves that terminal running.

### A permanent first-start refusal

[`tests/fixtures/native-account-registry.py`](../tests/fixtures/native-account-registry.py)
creates an invalid private accounts registry so an ordinary first **Send** can
exercise a permanent startup refusal. It prepares an empty home, then faults
only a registry whose Claude default was selected through the real public CLI.
It neither registers an account nor changes a pane, recipe, proof or runtime.
No provider or daemon is launched by the helper.

Use your own isolated `native-evidence` task from a genuine User shell on the
build host. The fixture's HOME, config and data directories must already exist.
Prepare the home, then link it and choose the exact account ID returned by the
CLI:

```sh
python3 tests/fixtures/native-account-registry.py prepare "$TASK/fixture"
scripts/native-evidence --task "$TASK" cli account link claude \
    "$TASK/fixture/data/cagents-development/accounts/claude/55555555-6666-4777-8888-999999999999"
# Substitute the actual claude/UUID returned by account link:
scripts/native-evidence --task "$TASK" cli account default claude claude/RETURNED_UUID
```

This is a linked account in the isolated installation's managed namespace,
not a sign-in or imported credential. The public link command does not check
login or execution readiness. Use the offline fixture provider only. Verify
that the ordinary new draft actually selected this account and captured that
exact `CLAUDE_CONFIG_DIR`; a project override can differ from the global
default. The helper verifies the registration and default, not the UI choice.

```sh
python3 tests/fixtures/native-account-registry.py fault "$TASK/fixture"
# Send the invented first message once and capture the refusal and recovery.
python3 tests/fixtures/native-account-registry.py restore "$TASK/fixture"
```

Malformed TOML produces `InvalidData` during the selected managed home's
startup authorization. A System-default Claude launch skips this registry
check, so corrupting the file alone does not establish the intended failure.
The existing public account selection must precede the fault.

The helper refuses inherited agent authority, symlink aliases, real provider
homes, unsafe ownership or modes, and ambiguous or unselected registrations.
It takes the application's `accounts.toml.lock`, exclusively saves a mode-0600
`fixture/original-account-registry.json` backup, and compares the registry's
exact inode, owner, mode and bytes before writing invalid TOML in place.
Restore accepts only the same helper revision, fixture and home identities,
registry identity, and exact fault bytes. It restores the original bytes and
writes `fixture/restored-account-registry.json`. It never overwrites an
unknown replacement or rearms a used backup.

The registry write and JSON receipt are separate operations. A command can
fail after changing the file. Preserve its error and backup, inspect the exact
current bytes and identity, and stop the task if its state is uncertain. Do
not rerun blindly, delete a backup, or treat a missing restore receipt as proof
that the file was not restored. The lock serializes cooperating application
writers; it does not authorize concurrent manual edits.

The focused checks use invented temporary directories and TOML only:

```sh
python3 -I -B tests/native_account_registry.py -v
```

### A permanent retired-actor refusal

[`tests/fixtures/native-retired-ownership.py`](../tests/fixtures/native-retired-ownership.py)
creates a deliberate saved-recipe conflict so the real daemon can refuse a
startup permanently. Use it only in your own isolated `native-evidence` task,
after the synthetic Claude actor has exited and normal daemon retirement has
completed. The caller must establish that its provider process is reaped;
the helper checks the saved retirement receipt, not kernel process liveness.
It does not retire actors, stop processes, acquire a native lease or launch a
provider.

From the build host's genuine User shell, with the task's current fixture and
exact invented conversation UUID:

```sh
python3 tests/fixtures/native-retired-ownership.py \
    ~/.local/state/cev/TASK/fixture CONVERSATION_UUID
# Exercise the pane's normal Try again once; the daemon reads the conflicted recipe.
# Capture the diagnostic and available controls, then undo only this fault:
python3 tests/fixtures/native-retired-ownership.py \
    ~/.local/state/cev/TASK/fixture CONVERSATION_UUID --restore
```

The helper recognizes only schema 22 shared views or schema 23 to 31
normalized panes with descriptor format 1. It requires one current committed
Claude pane for that exact thread, matching ownership source and proof, and a
completed retirement. It appends one `--fixture-recipe-mismatch` argument to
that retired ownership row using SQLite compare-and-swap. The card, transcript,
provider home and retirement receipt stay as they were. This is synthetic
database fault injection, not a claim that a provider produced the conflicting recipe.

Before changing the row, it exclusively creates a private mode-0600
`fixture/original-retired-ownership.json` backup. Restore accepts only that
helper revision's recorded original and faulted strings, the same database
inode, owner and mode, and unchanged pane, retirement and faulted row. It
restores that one row by compare-and-swap and writes
`fixture/restored-retired-ownership.json`; repeated or stale restores refuse.
Injection is once per fixture. Do not delete the backup or edit it to rearm a
fault or get past a refusal.

The SQLite change and JSON report are separate writes. If either command
fails, inspect its backup, report and exact ownership row before taking any
further action: a missing report does not prove the database was unchanged.
Do not rerun blindly, overwrite the backup or relax a guard. Stop your task
and use a fresh fixture when its state cannot be established safely.

The offline checks open only invented in-memory SQLite databases or temporary
backup files, and need neither Cargo nor a native session:

```sh
python3 tests/fixtures/native-retired-ownership.py --self-test
python3 tests/native_retired_ownership.py -v
```

## Adding a provider behaviour

The synthetic Claude provider reads switches from files in its config
directory, `$CAGENTS_EVIDENCE_FIXTURE/home/.claude` in a native-evidence
fixture, because the daemon removes `CAGENTS_*` variables from a provider's
environment. To add one:

1. Pick a file name `fixture-WHAT`. A file that exists switches the behaviour
   on; a file whose contents matter (a reply, a delay, frames) is read on every
   turn, so replacing it changes the next turn. A behaviour that should happen
   once, such as a crash, records that it has, as a `"_once": true` frames
   line does in `fixture-frames.exited`, so the resumed provider behaves
   normally; removing the record arms it again.
2. Add it as a function beside the others in
   `tests/fixtures/chat-composer-claude.sh` and call it from the turn loop.
   Emit what Claude Code emits, and record assistant and user frames in the
   synthetic history with `emit_record`, so a reopened chat shows the same
   transcript.
3. Before inventing a frame shape, find the parser that consumes it in `src/`
   and copy the shape the real provider sends. A fixture that emits frames the
   real provider never sends tests nothing.
4. Document it in [chat-composer-fixture.md](chat-composer-fixture.md): the
   file, what each turn does with it, and what the app must show.
5. Test it by running the script directly with crafted standard input and
   checking its output frames, and check the app's rendering through
   native-evidence.

For anything beyond a few frames, `fixture-frames.jsonl` replays an exact
stream with no code change: one frame per line, `@TURN@` for unique IDs,
`{"_sleep": SECONDS}` to hold a running state, `{"_exit": STATUS}` to crash
mid-turn, and `{"_end": true}` to end the turn on the frames' own result. A
`fixture-slow-start` file holds a conversation's provider at start-up. See
[the synthetic provider](chat-composer-fixture.md) for each.

## Reasoning and step rows

[`tests/fixtures/reasoning-row-scene.sh`](../tests/fixtures/reasoning-row-scene.sh)
loads an offline Claude conversation into the actual native app. Its reasoning
is interleaved with three successful commands, a mixed Read/Search/Edit/MCP
group, a failed command and a group with an acknowledged background command.
It includes finished empty reasoning, active empty reasoning and a live thought
that gains a new last line. The Edit input maps to the app's Changes item;
its patch is synthetic. None of the described commands or tools executes.

`activity` opens its own named workspace and loads
[`activity.jsonl`](../tests/fixtures/reasoning-row-scene/activity.jsonl): an
empty thought, a command and a background command, then a second empty thought
that stays live for 30 seconds while that command group is still running, then
a newer command that runs for 25 seconds in a group of its own. It captures the
working turn at both points, waits for the answer, and captures the finished
turn.

```sh
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" activity
```

`tool-cards` replays
[`tool-cards.jsonl`](../tests/fixtures/reasoning-row-scene/tool-cards.jsonl):
a call to a tool named `cagents` that Claude Code doesn't have, an MCP call
whose input has a list and multi-line text, and a `sleep` the harness
blocked. Both failures come back wrapped in `<tool_use_error>` tags, as
Claude Code sends them. It captures the turn with the cards closed, then
open.

`narration` replays
[`narration.jsonl`](../tests/fixtures/reasoning-row-scene/narration.jsonl):
an empty thought, then two passages of progress prose, each followed by a
command, then the answer. As some models send it, the prose arrives as
thinking blocks whose server signature names them narration; the signatures
are real ones and the text is invented. The first passage's frame also lists
it in `narration_block_indexes`, and the second is known only by its
signature. The scene captures the finished turn, where the prose should read
as the agent's commentary rather than as thinking rows.

`settled-notices` replays
[`settled-notices.jsonl`](../tests/fixtures/reasoning-row-scene/settled-notices.jsonl):
a command, a second one left running in the background, then four more while
it ends. Its ending arrives as Claude Code sends one that lands mid-turn:
a `task_notification` frame as it ends, then the queued notification replayed
as a user frame once it reaches the model. The scene captures the finished
turn with its work closed, then open; that work should read as one group,
with no notice row between its commands.

```sh
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" settled-notices
```

`agents` has the lead start a background command and three background
subagents, one of which finishes before the lead answers, so two subagents
and the command are still working after the lead has finished. `plan` needs a session started with
`--codex tool-rows`: its Codex turn publishes a plan with a step in progress
beside the running tool, collaboration and event rows, stays working for 40
seconds through `CODEX_HOME/fixture-plan`, then finishes.

```sh
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" agents
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" plan
```

For a short comparison against main after the background-notice changes, run
`refresh-core` then `refresh-notices` in one fresh 1200x900 native session on
each revision. Build both revisions before starting either session, use
`--ui-trace`, and keep the same scale and theme. These modes capture seven
states: working reasoning with finished durations, expanded failed/running
commands, narrow working reasoning, collapsed notices, expanded background
command outcomes, a full monitor event, and expanded finished/failed reports.

```sh
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" refresh-core
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" refresh-notices
```

`refresh-core` uses the original reasoning frames and waits for the latest live
line before capturing. Its narrow state adds an unsent blank thread, as below.
`refresh-notices` opens a separate named workspace and loads
[`notices.jsonl`](../tests/fixtures/reasoning-row-scene/notices.jsonl), derived
from the delivery-notices fixture. It preserves successful and failed
background command notifications, extends the monitor log beyond its preview,
and adds a failed Agent report beside the finished report. A peer message
mentions a failure without being a failed report. Its explicit synthetic
sender ID also exercises sender captions. Every call, acknowledgement and
notification is recorded input: no command, child agent or monitor executes,
and no live provider is contacted.
All provider files stay under the evidence task's private home.

Allow about five minutes for the seven captures, then reserve three minutes
for live review. Hand the session to the reviewer by six minutes even if a
locator needs manual completion. Check whole-row targets, keyboard disclosure
retention,
hover/fade continuity and wheel scrolling before stopping. Keep bounded
CPU/RSS samples and the task's UI trace; this fixture has one working actor,
one finished actor and an unsent draft, not a large concurrent workload.

If Before filters empty reasoning, its failed command shares the preceding
mixed step group; After keeps a separate group boundary. The expanded outcome
screens then show different surrounding disclosures and should be labeled as
supplementary states, not presented as a matched pair. The other six states
still provide matching comparisons. During the refreshed native run, the
notice title's leading icon contaminated its OCR spans, and an exact filename
wait failed despite the command being visible. The locators now use the
distinguishing interior words `pool result` and `summary`; the latter does not
depend on how OCR splits filename punctuation.

Run `wide`, `narrow`, then `web` in the same 1200x900 session on each side:

```sh
export CAGENTS_EVIDENCE_TASK=$HOME/.local/state/cev/my-step-rows
scripts/native-evidence start before --width 1200 --height 900 --limit 900 \
    --ui-trace --codex tool-rows
tests/fixtures/reasoning-row-scene.sh wide
tests/fixtures/reasoning-row-scene.sh narrow
tests/fixtures/reasoning-row-scene.sh web
scripts/native-evidence stop
```

`wide` captures empty active, expanded and updated live reasoning, followed by
expanded mixed tools and failed/running commands. `narrow` reuses that
conversation, adds an unsent blank thread with Ctrl+T, focuses its native tabs,
and uses Alt+W to select one-third width preferences (three cycles on the
hosted chat, one on the draft). The panes share the docked workspace at roughly
270px each. It captures reasoning and the expanded mixed tools at that width.
The blank draft sends no prompt and starts no provider.

`web` can also run immediately after a fresh `start --codex tool-rows`,
without a core conversation. It creates a named workspace through the CLI,
spawns its synthetic Codex actor explicitly there, and opens that workspace
through the native command palette. Its dedicated app-server `webSearch` item
contains two invented results. It captures collapsed and expanded rows at the
550px docked chat width. No web request is sent.

Keep the native window at 1200x900: in a pane with no room to dock it, the
inspector floats over a side of the transcript. Run `wide`
then `narrow` once per session. The ancillary modes `web`, `coordination` and
`diagnostics` each use a separate named workspace and can run independently;
they need no core reasoning actor or close request. For a remote `pair`, its
steps file contains:

```sh
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" wide
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" narrow
CAGENTS_EVIDENCE_TASK=$task "$tool/tests/fixtures/reasoning-row-scene.sh" web
```

For the neighboring disclosure controls, run `coordination` and `diagnostics`
in that same session or in a fresh ancillary-only session. `coordination`
atomically stages
[`coordination.jsonl`](../tests/fixtures/reasoning-row-scene/coordination.jsonl)
and starts another offline Claude conversation. It captures folded cards, the
full Agent prompt, raw tool call, full SendMessage body and delivered report.
The report comes from a completed task notification; the child transcript is
also populated by a live child frame. Exercise the raw Input block's hover
Copy action and the footer's Transcript link during live review. The report's
Copy action is checked against its final `REPORT_END` paragraph where that
control exists. The diagnostic mode switches the offline Codex peer to
`fixture-row-diagnostics`, emitting an original root error followed by a failed
turn. It captures Details closed/open and checks Copy details through the
nested compositor's private clipboard, leaving Details open for live review.
Neither mode reaches the host clipboard.

`launch-report` needs a session started with `--codex tool-rows`. It shows an
agent Claude Code waited on and one it couldn't start, then a background
agent's first report folded into the row that started it, for Claude Code and
then for Codex's second multi-agent version: a Claude chat stages
[`launch-report.jsonl`](../tests/fixtures/reasoning-row-scene/launch-report.jsonl),
whose agent reports through a task notification, and a Codex chat plays the
`fixture-multi-agent-v2` turn. It captures each chat closed and with its
launch row open, and, where the open row still has one, the raw tool call.

The OCR locator joins adjacent spans on the same visual line, so split control
labels and end markers still identify the intended row. Repeated outer/nested
rows keep distinct indices, and separate panes are never joined. Run its
source contracts with
`python3 -I tests/fixtures/reasoning-row-scene/test_locate.py`.

All provider settings and transcripts stay inside the task's private fixture;
no live model, provider account or real provider home is used. Stop afterward:
the final thought deliberately stays active for 600 seconds. Run the ancillary
scenes separately when a longer live review is needed. The background command
is a recorded protocol acknowledgement, not a sleeping process.
`--ui-trace` retains UI-thread summaries and calls over 50ms. Compare these and
bounded CPU/RSS samples during the same captures, and exercise hover/scroll
while the latest-line delta arrives. This short fixture has one working
conversation, a blank draft and later a second synthetic conversation; it does
not establish performance for long histories or many concurrent agents.

## Adding a scene to evidence

`examples/shared-removal-fixture.rs` scripts a competing window for shared
Close races. Build it with `scripts/cargo-gate build --locked
--no-default-features --example shared-removal-fixture`, then copy the executable
to the evidence host. Run it through `native-evidence env`, after opening the
fixture project, with the side's protocol number and `unconditional` for the
old ID-only removal or `conditional` for source-checked removal. It refuses an
environment outside native-evidence.

The fixture creates a channel named **Shared Close race**, a repository pane
and a short-lived shell pane. It captures Close, releases the original worker,
replaces the terminal in the same card, then delivers the delayed removal at
the new revision. The unconditional case must remove the replacement; the
conditional case must preserve it. Open the channel and capture the settled
state. This exercises the real daemon's mutation API and the native UI's
projection, using fixture shells and no model provider. The competing window
and delayed request are scripted; unit tests cover the UI's capture and queue.

For a real native stale Close gesture, run `prepare-live` instead. Open **Native
Close race**, open the original terminal's Close confirmation, then run
`replace-live` before confirming it. The fixture stops its own original shell
and publishes another worker under the same terminal ID and recipe. Confirm
the old native dialog and inspect the surviving replacement and refusal state.
The private scene file prevents delivering the replacement twice. These modes
use a sleeping fixture shell and no model provider; stopping native-evidence
cleans up its workers. Exercise a fresh native Close afterward as well.

For a saved completed pane with no resident worker, use `prepare-completed`.
The helper starts, finishes and releases its fixture shell before seeding its
ended descriptor. Prepare it through `env` while the UI is stopped, then use
`start SIDE --keep-state`: a running window can adopt the temporary worker
before the helper places its saved pane. Open **Shared Close race** and close **Original terminal**
once. Its pane should disappear without starting a replacement or needing a
retained final screen. This exercises the completed-source absence proof;
fixtures do not exercise live provider cleanup.

Write the scene as steps, not as instructions in a PR comment, so the next
agent can rerun it:

```sh
evidence cli project open '{fixture}/home/project'
evidence env sh -c 'printf "%s\n" "# Findings" "The cache key ignores the locale." \
    >"$CAGENTS_EVIDENCE_FIXTURE/home/.claude/fixture-reply.md"'
evidence drive click 'Open repository'
evidence shot channel-prs
```

`scripts/native-evidence --remote fw16 --task DIR pair --before origin/main
--after . --steps FILE` runs such a file on both sides; options such as
`--width 1200` or `--portal gtk`, for a scene that attaches a file through the
real file chooser, go to each side's `start`. Prepare data that both
sides need once, then `save-seed` it, rather than repeating slow setup in each
side's steps. `{fixture}` in a steps file means the fixture's root on the
host. `pair` can wait 30 minutes for a native slot, so run it in the
background rather than under a short command timeout, and run `clean` once the
PR merges to remove the task's checkouts from the host.

## An offline ACP agent

[`tests/fixtures/fake-acp-agent.py`](../tests/fixtures/fake-acp-agent.py)
speaks the Agent Client Protocol over stdio the way Antigravity's `agy acp`
does, with its configuration options for model, thinking level and mode and
its older `models` and `modes` lists. Run as `muse...` or with
`FAKE_ACP_SHAPE=muse`, it copies Muse 1.4.24 instead: its four modes, a
`-contributor` model beside each ordinary one, a reasoning option only on
`muse-spark-1.2` (offering only `xhigh`), a two-word session name sent as
soon as a session opens, which its session log marks as automatic, and usage
with no context size. Either shape lists
`/compact` and `/review` as its commands and `/commits`, `/solve-task` and
`/writing-copy` as skills, in the one list ACP gives both. It ignores its
arguments, so a launch recipe written for the real agent runs it unchanged,
except two of Antigravity's. Like `agy`, a process started with
`--app-data-dir DIR` keeps its conversations apart from the ones it lists
otherwise, so the account check's own sessions are not listed as the reader's.
One started with `--cli_dir_name DIR` reads its settings there and exits with
an error when there are none, so a chat that lost its private settings fails.
Standalone runs set `HOME` and `FAKE_ACP_STATE` to paths under a marked
fixture root. It contacts no model, account or network.

In the Antigravity shape, `agy --print /usage --output-format json`, with
slash commands enabled as the account check enables them, prints quota the way
Antigravity 1.5.20 does: two model pools, Gemini Models and Claude and GPT
models, each with a weekly and a 5-hour allowance partly used and resetting
from now. It refuses the command without those options, so a check that would
send `/usage` to a model as a prompt fails here.

In the Muse shape, three account commands answer the way `muse` does, so the
fixture can stand in for `muse-upstream` on a fixture `PATH`:

| Command | The fixture |
| --- | --- |
| `usage --json` | prints an allowance, Muse's no-allowance report while `no-allowance` is marked, or exits 1 with `not logged in` when signed out |
| `logout` | signs out: every later `session/new`, `session/load` and prompt answers Muse's `log in to Muse before opening a session` |
| `login` | prints a made-up device code, waits `FAKE_ACP_LOGIN_SECONDS` (default 2), and signs back in |

Signing out is a `signed-out` file under `FAKE_ACP_STATE`, so it lasts
across processes until `login`. With `FAKE_ACP_AUTH_FILE` set, `login` also
writes that file and `logout` removes it, as Muse keeps its `auth.json`.

It keeps sessions as JSON lines under `FAKE_ACP_STATE`, so `session/load`
replays a conversation from an earlier process and `session/list` lists
it, newest first, with its directory, title and last activity. Point it at
the fixture's own directory; without it, sessions go to a directory in the
system's temporary directory. It also answers
`session/fork`, which the Antigravity, OpenCode and Mistral Vibe shapes
advertise and which copies a whole conversation into a new one. Create
`no-fork` under `FAKE_ACP_STATE` to have it refuse.

With `FAKE_ACP_PRESENCE=1`, it locks a conversation while it has one open,
where the real agent does under `$HOME`: Antigravity's
`~/.gemini/antigravity-cli/presence/ID.lock`, which stays behind unlocked
once it closes, and Muse's `.session.lock` in the conversation's dated
directory under `~/.local/share/muse/sessions`. The Resume chat
picker reads these locks to say a conversation is open elsewhere. Set it
only for a `$HOME` that is the fixture's own; `fixture-acp.sh` sets it when
that is so. In the Antigravity shape it then also saves the steps of a
conversation where and as `agy` does,
`~/.gemini/antigravity-cli/conversations/ID.db`, which cagents reads once no
agent runs.

The first of these words a prompt contains chooses what it does:

| Word | The agent |
| --- | --- |
| `thoughts` | streams several short thoughts, one of three paragraphs, between three commands, as Antigravity reports its progress, then answers. In the Antigravity shape these are narration; Muse's stay reasoning rows |
| `tools` | updates a plan, runs `ls -1` and edits `notes.md` with a diff |
| `work` | replays the [conversation work](#conversation-work) turn: its messages, shell commands with their output, and edits with their diffs |
| `edits` | edits three files in one step (a two-hunk change to `src/config.rs`, a new `src/error.rs` and a deleted `docs/legacy-config.md`), then rewrites `src/handlers.rs` with a long patch |
| `permission` | asks to edit `config.toml` with allow once, allow always and reject options, then acts on the answer |
| `hold` | runs a long step and thinks until stopped |
| `unshown` | waits for an answer it asked nobody for, refusing messages sent into the turn as Antigravity refuses them then, until stopped |
| `background` | starts a build in the background, says it is waiting, and stays silent until the build ends after `FAKE_ACP_BACKGROUND_SECONDS` (default 20); Stop fails the build |
| `foreground` | runs `cargo test` in the foreground and waits for it, `FAKE_ACP_FOREGROUND_SECONDS` (default 8) or until `release-foreground` exists; a message sent meanwhile is read only after the command returns. Stop fails the command |
| `status` | starts a subagent, which stays at work without reporting, then streams a long Markdown status reply under one message ID; the subagent's usage arrives mid-reply, inside a code span. A message sent meanwhile joins the transcript after the whole reply, before its answer. `FAKE_ACP_STATUS_CHUNK_SECONDS` (or `acp/agy/status-chunk-seconds`) paces each 12 characters (default 0.08); `FAKE_ACP_STATUS_HOLD_SECONDS` (or `acp/agy/status-hold-seconds`) holds the reply there until a message arrives |
| `subagent` | starts a Release Checker subagent as Antigravity 1.5.17 does, whose `make check` asks for approval under its own session ID. Once allowed, it runs for two seconds and reports. Deny leaves the checks unrun. Stop fails them. A loaded conversation replays only the call that started it. Add `parallel` to start two roles and have the one whose prompt gives no command ask first. Add `late` to start two roles and have only Release Checker stream steps, with its command first appearing in the approval request. Add `recorded` to give the two roles no matching command in their prompts, with Release Checker identifiable by its saved invocation result. Add `idle approval` or `idle question` for a Release Checker request after the parent prompt has replied |
| `fleet` | in the Antigravity shape, starts `FAKE_ACP_FLEET` Track Checker subagents (default 26), each with its own conversation on disk and nothing of it streamed, as a parent steered for hours does. All but the last three report back within seconds, one of them failing, while the parent holds the turn for `FAKE_ACP_FLEET_SECONDS` (default 600), answering steers. Stop ends it |
| `long` | runs `FAKE_ACP_LONG_STEPS` rounds (default 160) as Antigravity's long turns do, each a streamed thought and two commands, so the transcript grows past its window while the reader scrolls; Stop ends it, and a steer is answered between rounds |
| `garbage` | writes a line that is not JSON between two parts of its answer |
| `files` | asks the client to read a file and reports the error it got |
| `mode` | moves to the next mode and reports it |
| `title` | names the conversation |
| `refuse` | ends the turn as a refusal |
| `auth` | answers that sign-in is required |
| `allowance` | refuses the turn as a login with no usage allowance |
| `/compact`, at the start | compacts the conversation |

Anything else gets a thought and `Fake answer to: ...`.

A prompt sent during a turn is handled the way Antigravity 1.5.17 handles
one. The running prompt ends at once with `end_turn`. The turn then goes
on under the new prompt, answers it with `Fake answer to: ...`, and ends
with that prompt's reply. As Antigravity 1.5.25 does, the agent echoes
nothing of the new prompt and reads it only at its next model response, after
the running step's commands return and any response it was writing reports
its usage. It saves the prompt for a later load only once it reads it; a stop
before then forgets it. In Muse's shape, a prompt sent
during a turn is refused because a prompt is already running.

These variables add failures:

| Variable | Effect |
| --- | --- |
| `FAKE_ACP_AUTH=initialize`, `new`, `load`, `list` or `prompt` | that request answers that sign-in is required |
| `FAKE_ACP_LIST_PAGE=N` | `session/list` answers `N` conversations a page, each with the `nextCursor` of the next |
| `FAKE_ACP_LIST_ORDER=oldest` | `session/list` answers the oldest conversation first instead of the newest |
| `FAKE_ACP_NO_LOAD=1` | the agent does not offer to load a session |
| `FAKE_ACP_NOISE=1` | a banner line that is not JSON comes before the first reply |
| `FAKE_ACP_REPLAY=N` | loading a session first replays `N` invented exchanges |
| `FAKE_ACP_LOG=PATH` | every frame the agent receives is appended to `PATH` |
| `FAKE_ACP_BACKGROUND_SECONDS=N` | how long the `background` turn's build runs |
| `FAKE_ACP_FOREGROUND_SECONDS=N` | how long the `foreground` turn's command runs |
| `FAKE_ACP_LONG_STEPS=N` | how many rounds the `long` turn runs |
| `FAKE_ACP_FLEET=N` | how many subagents the `fleet` turn starts |
| `FAKE_ACP_FLEET_SECONDS=N` | how long the `fleet` turn holds after its subagents report |
| `FAKE_ACP_WORK=PATH` | the Claude Code transcript a `work` prompt replays. The installed `agy` and `muse-upstream` read the fixture's `home/.claude/fixture-frames.jsonl`, which `conversation-work.py` writes |
| `FAKE_ACP_AUTH_FILE=PATH` | the sign-in record Muse's `login` writes and `logout` removes; only ever a fixture's own file |
| `FAKE_ACP_VERSION=V` | the version `initialize` reports; the default, `fixture`, stands for a current one |

These files under `FAKE_ACP_STATE` switch states that last across processes:

| File | Effect |
| --- | --- |
| `signed-out` | every new or loaded session and every prompt answers that sign-in is required |
| `no-allowance` | every prompt is refused as a login with no usage allowance, and Muse's `usage --json` reports none |
| `no-images` | `initialize` advertises no inline images, as some ACP agents don't; files still go as links |
| `permission-options.json` | the array of options for a `permission` prompt. Each option has an `optionId`, a display `name` and a `kind`. Only the kind decides whether the edit goes ahead, even for an `allow_once` named `deny` |
| `hang-probe` | a session opened by the account probe (`--app-data-dir`) never answers, as one that times out |
| `keyring-locked` | Antigravity's sign-in is in a desktop keyring left locked by a boot with no graphical login: every new or loaded session and every prompt answers that sign-in is required, unless `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` is set and the reported version is 1.5.18 or later |
| `keyring-only` | Antigravity's sign-in is in the desktop keyring alone, as it was before cagents kept it in a file: an `agy` that keeps it in a file (the variable set, 1.5.18 or later) answers that sign-in is required until `agy acp --login` with the variable set removes the marker |
| `version` | the version Antigravity's `initialize` reports, such as `1.5.15`, in place of `FAKE_ACP_VERSION` |
| `quota-unavailable` | Antigravity's `/usage` answers that no quota summary is available for the account |
| `quota-hangs` | Antigravity's `/usage` stalls for 30 seconds, past the account check's deadline |
| `background-seconds` | in the native-evidence fixture only, how long a `background` prompt's build runs, where `FAKE_ACP_BACKGROUND_SECONDS` cannot reach the app's agent |
| `long-steps` | in the native-evidence fixture only, how many rounds a `long` prompt runs, in place of `FAKE_ACP_LONG_STEPS` |
| `foreground-seconds` | in the native-evidence fixture only, how long a `foreground` prompt's command runs, in place of `FAKE_ACP_FOREGROUND_SECONDS` |
| `release-foreground` | ends a running `foreground` prompt's command at once, and is removed, so each release ends one command |

Run with `--app-data-dir DIR`, as the Antigravity account probe runs
`agy acp`, it saves each new session's files under `~/.gemini/DIR` the way
agy does (`conversations/ID.db`, `brain/ID/`, `annotations/ID.pbtxt` and
`implicit/ID.pb`), so a test can check that a probe leaves none behind.

`native-evidence start SIDE --acp` (or `pair ... --acp`) installs it into the
fixture as `bin/agy-acp` and `bin/muse-upstream`, through
[`tests/fixtures/fixture-acp.sh`](../tests/fixtures/fixture-acp.sh). Its
`bin/agy` is compiled from
[`tests/fixtures/agy-terminal.c`](../tests/fixtures/agy-terminal.c): run in a
terminal pane, it is an offline interactive `agy` that holds the presence lock
on the conversation it is in, as agy does, from its first message or `/clear`
(or at once for `--conversation ID`), and saves each message where the ACP
agent loads it, so the pane can switch to native chat, and in the step log
agy keeps (`brain/ID/.system_generated/logs/transcript.jsonl`), which
`cagents transcript` reads. Like an agent that
delegates, each message also opens subagent conversations' databases
(`FAKE_AGY_SUBAGENTS` of them, 3 unless set) that stay open without a
presence lock. It refuses a `--conversation`, `--resume` or `-r` value that
is not a UUID. `/release` lets go of the lock while `agy` keeps running, as an
agent on its way out briefly does. Every other launch,
`agy acp` among them, goes on to `bin/agy-acp`. There is also a
`bin/muse` that runs `muse-upstream` behind root options as a reader's own
wrapper might. Each keeps its sessions in the fixture's `acp/agy` or
`acp/muse`, and logs the frames it receives to `frames.log` there, so a check
can read which settings and prompts cagents sent. Muse starts signed in, with
the fixture's `config/muse/auth.json`. While `acp/agy/signed-out` exists,
`agy` answers every new or loaded session that sign-in is required, and the
app's sign-in, `agy acp --login`, removes it and writes the sign-in file that
**Resume chat** checks:

```sh
evidence env touch '{fixture}/acp/agy/signed-out'
evidence env touch '{fixture}/acp/agy/quota-unavailable'
evidence env touch '{fixture}/acp/muse/no-allowance'
evidence env touch '{fixture}/acp/muse/no-images'
```

Create `no-images` before opening the chat. Once the agent initializes, the
composer refuses images and still attaches other files.

Cagents keeps Antigravity's sign-in in a file, so `acp/agy/keyring-locked`
changes nothing on its own. It shows a locked keyring only to an older
Antigravity, or to a revision from before cagents kept the sign-in in a file.
`acp/agy/keyring-only` shows the first conversation after upgrading to one that
does, which needs one sign-in from cagents:

```sh
evidence env touch '{fixture}/acp/agy/keyring-locked'
evidence env sh -c "echo 1.5.15 > '{fixture}/acp/agy/version'"
evidence env touch '{fixture}/acp/agy/keyring-only'
```

A conversation started outside cagents is one the fake agent saved without
the app: run the fixture's `agy acp` (or `muse-upstream acp`) and open a
session with `session/new`, or write an entry into `acp/AGENT/index.json`
(`{"ID": {"cwd": DIRECTORY, "title": TITLE, "updatedAt": RFC3339}}`), which
`session/list` lists as it is. `session/load` replays it only once
`acp/AGENT/sessions/ID.jsonl` holds its session updates, one a line; an
empty file loads it with no history.

`acp/AGENT/slow-list` delays each listing by 12 seconds. To exercise a
refresh, open Resume chat once to cache the results, close it, add
the marker, then reopen it more than 10 seconds after the first listing.

A plain start installs neither, so Antigravity and Muse are not installed.

The ACP adapter's runtime test in `crates/cagents-chat-host/src/chat/runtime/tests.rs` drives it
through a real pipe.

### Recover a queued draft after a broken pipe

The offline Antigravity fixture can reproduce a prompt that fails after it
has moved from the queue into the transcript. Start it through the native
development runner.

```sh
evidence() {
    scripts/native-evidence --remote fw16 --task "$HOME/.local/state/cev/6501-acp-queue" "$@"
}
evidence build after HEAD
evidence start after --acp --width 1500 --height 900
evidence cli project open '{fixture}/home/project'
evidence env rm -f '{fixture}/acp/agy/release-broken-pipe'
```

Start an Antigravity chat in the fixture project and send
`Reproduce a broken ACP pipe.` Wait for `Ready for a queued follow-up.` Type
`Review the queued draft.` and choose **Queue for the next turn**. In the
busy Antigravity composer, Ctrl+Shift+Enter selects Queue when the main
button offers Steer. Verify the message appears in the queue, then release
the provider and capture the recovered draft.

```sh
evidence env touch '{fixture}/acp/agy/release-broken-pipe'
evidence drive wait 'back in your draft' --timeout 30
evidence shot queued-draft-recovered
evidence stop
```

The fixture closes stdin before it sends the first turn's successful reply.
In the resulting pane, the follow-up appears in the composer, the recovery
banner says it was undelivered, and the transcript contains the first turn.

## Saved Codex history

For saved Codex turns in the Resume chat picker, use
[`tests/fixtures/codex-resume-history.py`](../tests/fixtures/codex-resume-history.py).

Create a fresh marked root before saving the seed:

```sh
fixture=/path/to/new/private/fixture
mkdir -p "$fixture"
touch "$fixture/.cagents-fixture-root"
/usr/bin/python3 tests/fixtures/codex-resume-history.py "$fixture" --turns 3
```

The generator creates one invented conversation under `$fixture/home/.codex`
and prints its thread ID, rollout path and working directory as JSON. It
requires a fresh Codex home. For native
evidence, use that home with a real Codex executable and the ordinary development
runner. The generator does not install or launch Codex, sign in, or call a model.

Each user message has a `task_started` event before it, and each turn ends with
`task_complete`. The rollout also includes the user and agent message events
that Codex consumes for history. Model `response_item` records alone can leave
the native history empty even though the Resume picker finds the conversation.
`/usr/bin/python3 -I -B tests/codex_resume_history.py -v` checks the fixture;
set `CAGENTS_TEST_CODEX` to an absolute native Codex executable to also verify
`thread/resume` and `thread/turns/list` without starting a model turn. That
optional check gives Codex fresh HOME, config and cache directories and an
unreachable local model endpoint. It compares the original incomplete fixture
shape with the corrected one, including message contents and turn identities.

## When a fixture fails

Every refusal names its cause and the next command. The common ones:

| Message | Cause and fix |
| --- | --- |
| `requires a genuine User shell` (exit 77) | You are in a cagents session. Add `--remote fw16`. |
| `task directory must be outside Git ancestry` | Recovery storage refuses to live in a checkout. Use `~/.local/state/cev/NAME`. |
| `changed since its build; run: build SIDE CHECKOUT` | Evidence must show what was built. Build again. |
| `has not been built, or its unused build was reclaimed` | `scripts/prune-build-dirs` removed an idle target. Build again; a shared slot recompiles only what changed. |
| `refusing to compile ... while holding the native lock` | Something in the session asked Cargo for a build that `build` didn't do. Build first; keep builds out of a session. |
| `every native slot stayed busy` | Other sessions hold every slot. The message names the slot files; `scripts/lock-holders` given them shows whose. |
| `a session may hold a native slot for at most 1800 seconds` | `--limit` asked for longer. Capture in one short session, or split a long measurement across sessions. |
| `memory-capped: stopped` | The session exceeded its memory limit; the log names the process. |
| `session: lost` in `status` | Its supervisor was killed. `stop` ends what remains. |
| `the SIDE side is running on HOST; stop it before rebuilding` | A side's checkout can't change under its session. Run the `stop` it names, then build. |
| `task NAME on HOST belongs to OWNER` | Another agent's task has that name on the host. Give your task directory another name, such as your PR's. |
| `... is not a task this route started` | A task of that name exists on the host without an owner: someone runs it there directly, or an earlier version of the route started it. If it is yours, run the command the message gives on the host; otherwise rename yours. |
| `codex: the fixture has no Codex peer` | The session started without `--codex`, but something ran `codex`. Start it with `--codex tool-rows`, `child-errors` or `terminal-escape`. |
| `fixture requires private owned root/runtime directories` | A Codex peer found the fixture or runtime directory readable by others. `start` makes both private; if you changed their modes, start again. |
| `this task directory is the host's own` | You are on the build host. Run `scripts/native-evidence` without `--remote`. |

If a fixture fails in a way that doesn't point to the fix, that is a fixture
bug: make the message say what is wrong and what to do, and add a test for it
beside the others in the fixture's contract suite.

## Phone connection states

The phone popover reads this computer's network, SSH server and running
mobile bridges. In a native-evidence task, a JSON file at
`home/.cagents-fixture-mobile-host` stands in for all of them; paired phones
still come from the fixture HOME's `.ssh/authorized_keys`, which pairing also
writes, and what each may do from the fixture's daemon. A line added while
that daemon runs shows as not allowed until **Allow** or
`scripts/native-evidence cli mobile allow SHA256:...` allows it, by its key's
fingerprint as `cli mobile phones` lists it; one already there when it first
starts is allowed what it says:

```sh
scripts/native-evidence env sh -c 'cat >"$CAGENTS_EVIDENCE_FIXTURE/home/.cagents-fixture-mobile-host" <<EOF
{"name":"workstation","port":22,"listening":true,
 "host_key":"SHA256:I7uYBbsuJDf9UOOdWpjHuU7LQcImmvDuSC3TnbMc5jo",
 "tailscale":{"name":"workstation.tail4a1c.ts.net","addresses":["100.101.102.103"]},
 "lan":["192.168.1.20"],"connections":["100.88.1.4"]}
EOF'
```

Every field is optional. `tailscale` set to `null` reports Tailscale as
installed but not connected, and leaving it out reports it as not installed.
`listening` set to `false` reports no SSH server, `maybe_blocked` lists those of
`lan` where the firewall blocks SSH from some addresses, `blocked` lists network
addresses the firewall blocks SSH on while it allows SSH over Tailscale, and
`connections` lists the addresses of connected phones. Leave `connections`
out to show the phones really connected, as when a real phone pairs with the
fixture over an SSH server that reads the fixture HOME's `authorized_keys`. The file is read each time the popover checks
again, every two seconds while it is open, so it can be changed while the
session runs. Debug builds whose `HOME` is in a native-evidence task read it;
other builds and homes ignore it.

## A new terminal that cannot open

In a native evidence session, open a project and wait for its shared workspace
view to load. Create one of these empty files in the window's fixture home, then
open a terminal in the project.

| File in fixture home | What to check |
| --- | --- |
| `.cagents-fixture-terminal-insert-refused` | The workspace refuses the pane before the shell starts. The pane stays open with Copy details, no transcript, and Try again. Try again can then open the shell. |
| `.cagents-fixture-terminal-insert-unqueued` | The first Insert goes unqueued. A later edge carrying no changed rows prompts the window to queue it again. The terminal starts once. Start the session with `--workspace-trace` to see the reconciliation. |
| `.cagents-fixture-terminal-insert-fenced` | The view says another session already owns the terminal. The pane cannot start a duplicate. |

For example, refuse the next terminal with the following command.

```sh
scripts/native-evidence env sh -c 'touch "$HOME/.cagents-fixture-terminal-insert-refused"'
```

The development window consumes each marker once. The last two cases deliver
fixture workspace updates to that window. The daemon's stored workspace and
other windows still use the real model. Production builds and homes outside a
native evidence task ignore these files.

## An update restore in progress or held

After an update, the new daemon restores the conversations the old one ran.
While it restores, and if a restore fails and is held for recovery, it
admits only some requests, and windows and panes have to say why. To show
those states without a failed installed update, create
`.cagents-fixture-startup-recovery` in the fixture `HOME`:

```sh
scripts/native-evidence env sh -c 'echo restoring >"$CAGENTS_EVIDENCE_FIXTURE/home/.cagents-fixture-startup-recovery"'
scripts/native-evidence env sh -c 'echo "retained: Codex server did not open its local socket within 15 seconds" >"$CAGENTS_EVIDENCE_FIXTURE/home/.cagents-fixture-startup-recovery"'
```

`restoring` reports a restore still in progress. `retained: REASON` reports a
restore held for recovery with that reason, and `retained` alone reports a
Codex listener that never opened its socket. While the file exists, a debug
daemon whose `HOME` is inside a native-evidence task answers `StartupState`
that way and gates requests as it does for a real startup recovery. The file
is read on each request, so it can also be written or removed while the
session runs. A daemon that is still starting takes no notice of it until it
has started. Remove it to end the hold; the daemon then reports ready, as one
that finished restoring does. No owner is actually retained, so this shows
what clients are told and admitted, not how a real restore adopts its owners.
Release builds and any other home ignore it. Save a seed with open chats
first, so panes have saved conversations to wait for.

### A conversation the update stopped

When a conversation's restart after an update fails, the daemon stops it and
refuses to reattach its pane until the conversation is started again. To show
that state, start a session with `--codex tool-rows`, create `fixture-rollouts`
in the fixture's `home/.codex` so the peer can resume the conversation later,
and open a Codex conversation. Close the app window, so no window reopens the
conversation by itself, then create `.cagents-fixture-update-stopped` in the
fixture `HOME`, optionally naming the provider's reason, and stand in for the
update: checkpoint and stop the daemon, and start the next one, which restores
from that checkpoint:

```sh
scripts/native-evidence env sh -c 'echo "Codex server exited before opening its local socket" >"$HOME/.cagents-fixture-update-stopped"'
scripts/native-evidence cli daemon prepare-upgrade --yes
scripts/native-evidence cli daemon start
scripts/native-evidence cli daemon status
scripts/native-evidence env sh -c 'rm "$HOME/.cagents-fixture-update-stopped"'
```

While the file exists, every conversation a debug daemon in a native-evidence
task restarts from an update's checkpoint fails with that reason before
anything starts. The daemon stops it and records it as it does a real failed
restart, and `daemon status` names it. Retained conversations, which are
reattached rather than restarted, are unaffected.

Then `relaunch --restore-existing-only` opens the recovery window that `daemon
recover-update` opens, which only reattaches; an ordinary window starts the
conversation again by itself. To capture both sides from the same stopped
conversation, `stop` the session instead, keep the fixture with `save-seed`,
and start each side with `--restore-existing-only`, so its first window is
that recovery window too.

## A read-only native update review

Development UI builds under `native-evidence` read
`home/.config/fixture-update-review.json` in `CAGENTS_EVIDENCE_FIXTURE`.
A session's start clears the fixture, so a window only finds the file it
starts with in a seed: in a running session, copy
`tests/fixtures/update-review.json` there with mode 0600 (`evidence env` gives
the path), then `stop`, `save-seed`, and start each side. A window that already
shows a fixture review picks up a replaced file at its next status poll. The example includes
running work, a blocked conversation, a daemon notice, a paused terminal and
two chats with the same title that only their names tell apart.
The file must contain a job named `fixture-update-review`: either awaiting
confirmation with a daemon preview, waiting for idle after confirmation
(`tests/fixtures/update-waiting.json`, which the header shows as a waiting
update with its popover), or ended (`Failed` or `Cancelled`) with no
confirmation, to show how a review ended. Replace the waiting job with one
whose sessions resume instead of waiting to show the list shrinking at the
next status poll. `tests/fixtures/update-waiting-terminal.json` waits for a
conversation and for a terminal whose program has not read its input yet. `tests/fixtures/update-review-background.json` is a review that
interrupts a conversation with named background tasks and waits for one whose
provider cannot stop its own. Decisions fail before looking up an
installation. While the session runs, replace the blocked review with one whose
blockers are empty and whose sessions continue to show the update becoming
available at the next status poll, or with an ended one to show the window that
watched the review receive its outcome. Remove the file to end the fixture
review.

To show what the header offers when a newer release exists, also copy
`tests/fixtures/update-release.json` to `home/.config/fixture-update-release.json`
(mode 0600) before starting. The development build's update check, which
otherwise never runs, reports that release as available at startup and on
"Check again". Under native evidence, `apply` refuses every release, so
"Update to" and "Retry update to" fail without installing anything.
To show how macOS offers that release, through its installer, also create an
empty `home/.config/fixture-update-installer`: About then says the release is
available and offers "Copy installer command" instead of "Review update".

This loads data into the actual native dialog and supports scrolling and Copy
details. It does not run providers, inspect a live update inventory, perform an
update, or exercise cancellation/recovery. The grouped Paused heading belongs
to the CLI review; the native dialog marks each such pane "Comes back paused".

## An update that stopped work in progress

An ended update job in `home/.config/fixture-update-review.json` can carry
the census's `in_flight` outcomes, which the window reads at startup to offer
resuming the conversations whose work didn't survive.
[`update-resume-scene.sh`](../tests/fixtures/update-resume-scene.sh) builds
one over real offline conversations. Run it as a steps file: `prepare` in a
running session opens the fixture project and starts four Claude agents in a
"Release checks" channel; then `stop` and `save-seed`. `shots`, in each side's
session, records a completed update in which one conversation was restarted
without its subagent and background command, one had its turn interrupted,
one was ended with a queued message, and one kept running. It then restarts
only the app window, which reads the update as a window opened after one
does, and captures the offer. Where the offer exists, it resumes one
conversation, shows the message that conversation received, and dismisses
the rest. A session's start reopens the seeded conversations under new ids,
which is why the update is recorded inside the session that shows it. The
offer is made once per update: what was resumed or dismissed is kept in the
record every window shares, `update-resume.sqlite3` in the data directory,
until the next `start` restores the seed.

Use `rewritten-shots` to check how the offer handles Claude rewriting saved
prompts. The CI conversation continues before Claude rewrites its stopped
prompt. The Settings conversation only rewrites an older prompt. The offer
should include Settings and omit CI.

## A disk that is full or doesn't answer

`tests/fixtures/storage-scene.sh [full|stalled|opening]` replaces a native-evidence
session's daemon with one whose disk is full, or whose writes wait, for the
fixture's own directory only. It sends, spawns and renames from the CLI and the
window, makes a channel, then gives the disk back and looks again. Without a
word it does both of these. `opening` instead ends the window and its daemon,
opens cagents while the disk is full, and presses Try again once there is room.
What each command answered, and how long it took, is in the
task's `logs/storage-*.txt`.

The disk is `tests/fixtures/storage-fault.c`, preloaded into the daemon, and
with `opening` into the window too:
write `full` or `stalled` to `$HOME/.cagents-fixture-storage` to change it while
the session runs, and remove the file to give it back.

## A refused shared-view seed

[`seed-refusal-scene.sh`](../tests/fixtures/seed-refusal-scene.sh) creates an
offline Claude conversation with an unsent launch-note draft. Its `refuse`
step closes only the UI, keeps the daemon and provider alive, then uses
[`seed-refusal-registry.py`](../tests/fixtures/seed-refusal-registry.py) to
remove that channel's shared view and, on a registry from before schema 27,
its active channel-work placement mappings. It keeps the monotonic clocks,
actor/history records, window retention pins and other scopes. The helper
then adds a trigger that published-schema admission does not recognize. While armed, the real registry can refuse all writes, before
the trigger's channel-conditional body runs. The native notice reports the
registry's schema-mismatch reason, not the trigger body's SQLite sentence.
The fixture does not inject UI state, replace transport or weaken schema checks.
Dropping the trigger restores admission; the selected panes can register again.

Run the scene on the native-evidence host, with both fixture scripts in the
same directory. When comparing a revision that predates the scripts, copy them
into the evidence task's `tools/` directory and use that copy on both sides.
Keep the helper outside the before and after checkouts so their recorded source
stays unchanged. Build both revisions before taking a native slot.

```sh
export CAGENTS_EVIDENCE_TASK=$HOME/.local/state/cev/seed-refusal
export CAGENTS_EVIDENCE_TOOL=/path/to/checkout/scripts/native-evidence
scene=$CAGENTS_EVIDENCE_TASK/tools/seed-refusal-scene.sh

# Once, with a native session running; every later start restores these bytes.
bash "$scene" seed
"$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" stop
"$CAGENTS_EVIDENCE_TOOL" --task "$CAGENTS_EVIDENCE_TASK" save-seed

# After starting either side at the comparison's width:
# Observe the closed inspector's notices icon and set its point. Passing the
# point to refuse clears unrelated transient headless-desktop notices.
export NOTICE_CONTROL_POINT=$observed_point
bash "$scene" refuse wide
# On the fixed side:
bash "$scene" notice wide
bash "$scene" retry wide
```

`refuse` captures the saved draft before opening notices. `notice` checks the
existing warning control's tooltip and captures the refusal and Try again action.
`retry` removes the fixture refusal, presses Try again and waits for the saved pane
to reopen. Repeat with `narrow` in a new session at the narrower viewport;
both widths restore the same seed. To avoid taking another native slot, a
1500×900 session can instead use `native-evidence nested niri msg action
set-column-width 900` and return to `1500`; first confirm the actual app-window
size with `drive observe`. Capture the full native window. The manifest retains
the requested headless viewport and separately records the actual image size;
report the latter for a resized capture. Apply identical geometry on both sides.
The notices icon's position depends on that
viewport and the inspector state, so observe it instead of reusing a guessed
point. Stop immediately after capturing the states.

The helper refuses a HOME or data directory outside the private evidence
fixture. Its offline contracts cover selected-view/placement cleanup, foreign-key
cascades, unchanged unrelated rows and monotonic clocks, and refusal to modify
an unrelated home or missing channel. A separate direct-SQL check exercises the
conditional trigger body only; it does not test daemon schema admission. Real
registry refusal and successful recovery must be checked in the native app:

```sh
python3 -I -B tests/fixtures/test_seed_refusal_registry.py -v
```
