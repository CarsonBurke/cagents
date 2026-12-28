#!/bin/bash
# What a phone shows of a busy computer, for native evidence of the Android
# app (mobile/) against a real bridge and daemon: chats waiting on an
# approval and a question, one at work that streams its answer when asked,
# finished and failed ones, terminal agents working and waiting, across the
# projects and channels of tests/fixtures/sidebar-rail-scene.sh.
#
# Run on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md)
# and its session running:
#
#   tests/fixtures/sidebar-rail-scene.sh seed   # once: the projects and channels
#   tests/fixtures/mobile-scene.sh live         # the agents; again, only those missing
#   tests/fixtures/mobile-scene.sh stream       # the working chat streams its answer
#   tests/fixtures/mobile-scene.sh decisions    # optional: more kinds of decision
#   tests/fixtures/mobile-scene.sh timeline     # optional: longer finished and failed turns
#   tests/fixtures/mobile-scene.sh math         # optional: answers with formulas
#   tests/fixtures/mobile-scene.sh history      # optional: conversations nothing has open
#   tests/fixtures/mobile-scene.sh agents       # optional: agents that message one at work
#
# Then pair the phone with scripts/mobile-pair-fixture start ...
# --evidence-task "$CAGENTS_EVIDENCE_TASK", which runs its bridge in this
# fixture, and drive the emulator with scripts/mobile-emulator.
#
# Its chats offer Claude Code's commands, `/compact` among them, and two
# skills (fixture-commands.json in the fixture's config directory).
#
# The working chat, "Fix the invoice rounding drift", plans, runs the tests,
# reads and edits a file, then holds until `stream` (or five minutes) and
# streams its answer slowly enough to capture. It is spawned last, so the
# other agents' frames are settled before the provider's reply files change.
set -euo pipefail
fixture_guard=$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh
if [ ! -f "$fixture_guard" ] && [ -n "${CAGENTS_EVIDENCE_TASK:-}" ]; then
    fixture_guard=$CAGENTS_EVIDENCE_TASK/fixture/bin/lib/fixture-home.sh
fi
. "$fixture_guard"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"

here=$(cd -- "$(dirname -- "$0")/../.." && pwd)
evidence() { "${CAGENTS_EVIDENCE_TOOL:-$here/scripts/native-evidence}" "$@"; }
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
frames=$config/fixture-frames.jsonl
projects=$fixture/projects

channel_id() {
    evidence cli --json channel list --repository "$1" |
        jq -r --arg title "$2" '[.. | objects | select(.title? == $title) | (.id // .channel_id)] | first // empty'
}

# The chat agents an earlier `live` spawned, a line of PROMPT, a tab and the
# agent's ID each, so running it again keeps them rather than showing
# every chat twice. (A chat's title isn't its prompt, so the listing can't
# tell.)
spawned=$fixture/mobile-scene.agents

# titled JSON TITLE: whether a session listing names a session TITLE that
# hasn't exited, as a terminal agent is titled from
# fixture-terminal-turns.json.
titled() {
    jq -e --arg title "$2" 'any(.data.sessions[]; .title == $title and .state != "exited")' <<<"$1" >/dev/null
}

# remember PROMPT AGENT: records that AGENT was spawned for PROMPT, in
# place of any earlier one.
remember() {
    { awk -F '\t' -v prompt="$1" '$1 != prompt' "$spawned" 2>/dev/null || true; printf '%s\t%s\n' "$1" "$2"; } >"$spawned.new"
    mv -- "$spawned.new" "$spawned"
}

# chat PROJECT CHANNEL PROMPT [STATE]: a chat agent that reads the frames
# written just before it, which its first turn opens as it starts. The one
# an earlier run left in the channel stays unless it exited, and says so
# when it is no longer in STATE.
chat() {
    local project=$projects/$1 channel agent listing state spawned_json
    channel=$(channel_id "$project" "$2") || channel=
    [ -n "$channel" ] || { printf 'mobile-scene: no channel %s in %s; run sidebar-rail-scene.sh seed\n' "$2" "$1" >&2; return 1; }
    agent=$(awk -F '\t' -v prompt="$3" '$1 == prompt { id = $2 } END { print id }' "$spawned" 2>/dev/null || true)
    if [ -n "$agent" ]; then
        listing=$(evidence cli --json ls --channel "$channel")
        state=$(jq -r --arg agent "$agent" 'first(.data.sessions[] | select(.agent == $agent) | if .exited then "exited" else .state end) // empty' <<<"$listing")
        if [ -n "$state" ] && [ "$state" != exited ]; then
            printf 'mobile-scene: kept "%s" from an earlier run\n' "$3" >&2
            if [ -n "${4:-}" ] && [ "$state" != "$4" ]; then
                printf 'mobile-scene: it is %s now, not %s; a fresh native-evidence task starts it again\n' "$state" "$4" >&2
            fi
            return 0
        fi
    fi
    spawned_json=$(evidence cli --json agent spawn --provider claude --model haiku --surface chat \
        --repository "$project" --channel "$channel" --prompt "$3")
    # Recorded before anything else can fail, so a run that stops later
    # still keeps this agent rather than starting another.
    if ! agent=$(jq -er '.data.agent.id' <<<"$spawned_json"); then
        printf 'mobile-scene: spawned "%s" but found no agent ID in:\n%s\n' "$3" "$spawned_json" >&2
        return 1
    fi
    remember "$3" "$agent"
    sleep 4
}

# untitled JSON PROJECT: whether a session listing has a live terminal agent
# in PROJECT that nothing names yet.
untitled() {
    jq -e --arg project "$2" 'any(.data.sessions[]; .surface == "terminal" and .project == $project and (.title // "") == "" and .state != "exited")' <<<"$1" >/dev/null
}

# terminal PROJECT PROMPT TITLE LISTING: Claude Code's interactive CLI in a terminal of
# its own, which the daemon adopts as a terminal agent. (`agent spawn
# --surface terminal` would start a chat with a console view instead.) An
# adopted terminal belongs to no channel; the fixture's interactive claude
# plays the prompt's turns from fixture-terminal-turns.json. One LISTING
# (\`ls --all\`) shows as TITLE is kept rather than started again; with an
# empty TITLE, an unnamed one in the project is.
terminal() {
    if { [ -n "$3" ] && titled "$4" "$3"; } || { [ -z "$3" ] && untitled "$4" "$1"; }; then
        printf 'mobile-scene: kept "%s" from an earlier run\n' "${3:-$2}" >&2
        return 0
    fi
    evidence cli terminal spawn --cwd "$projects/$1" -- claude "$2" >/dev/null
}

cmd_live() {
    # What Claude Code offers to run: its own commands, compaction among
    # them, and two skills, so the phone's composer has something to suggest.
    # An existing file is kept, so a capture can offer something else.
    if [ ! -e "$config/fixture-commands.json" ]; then
        cat >"$config/fixture-commands.json" <<'JSON'
{"commands":[{"name":"compact","description":"Clear the history but keep a summary in context"},{"name":"review","description":"Review a pull request"},{"name":"init","description":"Write a CLAUDE.md for this project"},{"name":"cost","description":"Show this session's cost and duration"}],"skills":[{"name":"release-notes","description":"Draft release notes from the merged pull requests"},{"name":"bisect-regression","description":"Find the commit that introduced a regression"}]}
JSON
    fi
    # Finished: tests run, one file edited, a short answer.
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-done-@TURN@-a","message":{"id":"m-done-@TURN@-a","role":"assistant","content":[{"type":"text","text":"The export drops the last row when the report ends on a page boundary. I'll check the paging."}]}}
{"type":"assistant","uuid":"m-done-@TURN@-b","message":{"id":"m-done-@TURN@-b","role":"assistant","content":[{"type":"tool_use","id":"m-done-@TURN@-edit","name":"Edit","input":{"file_path":"src/export.rs","old_string":"for page in 0..pages - 1 {","new_string":"for page in 0..pages {"}}]}}
{"type":"user","uuid":"m-done-@TURN@-c","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-done-@TURN@-edit","is_error":false,"content":"The file src/export.rs has been updated successfully."}]}}
{"type":"assistant","uuid":"m-done-@TURN@-d","message":{"id":"m-done-@TURN@-d","role":"assistant","content":[{"type":"text","text":"Fixed: the loop stopped one page early. `cargo test export` passes, including a new test for a report of exactly 50 rows."}]}}
{"type":"result","uuid":"m-done-@TURN@-r","subtype":"success","is_error":false,"result":"Fixed the export's last page."}
{"_end":true}
JSON
    chat journal "Markdown export" "Fix the Markdown export dropping its last row"

    cat >"$frames" <<'JSON'
{"type":"result","uuid":"m-failed-@TURN@","subtype":"error_during_execution","is_error":true,"errors":["The test runner crashed: signal 9 (out of memory)."]}
{"_end":true}
JSON
    chat glacier-ml "Eval harness" "Run the full evaluation suite against the new tokenizer"

    # A second failure, so a section holds more than one card to clear at once.
    cat >"$frames" <<'JSON'
{"type":"result","uuid":"m-failed2-@TURN@","subtype":"error_during_execution","is_error":true,"errors":["Chrome failed to start: no display for the login test's browser."]}
{"_end":true}
JSON
    chat atlas "Flaky login test" "Find why the login test fails on CI one run in ten"

    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-approve-@TURN@-a","message":{"id":"m-approve-@TURN@-a","role":"assistant","content":[{"type":"text","text":"The rail badges are drawn twice when a channel has both unread and waiting agents. I've fixed the count; now I need to clear the stale build output before the snapshot tests will pass."}]}}
{"type":"control_request","request_id":"m-permission-@TURN@","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"m-tool-@TURN@","input":{"command":"rm -rf target/snapshots && cargo test -p cagents-ui-kit rail::","description":"Clear stale snapshots and rerun the rail tests"}}}
{"_sleep":3600}
JSON
    chat cagents "Sidebar rail" "Fix the rail badge counting waiting agents twice" waiting

    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-question-@TURN@-a","message":{"id":"m-question-@TURN@-a","role":"assistant","content":[{"type":"text","text":"I found three crash reports for resume on iOS 18. They have different stacks, so I'd like to start with the one that matters most to you."}]}}
{"type":"control_request","request_id":"m-question-@TURN@","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"m-qtool-@TURN@","input":{"questions":[{"question":"Which crash report should I start with?","header":"Report","multiSelect":false,"options":[{"label":"Newest","description":"From this morning's TestFlight build"},{"label":"Most frequent","description":"Seen 40 times this week"},{"label":"Oldest open","description":"Reported by a customer in October"}]}]}}}
{"_sleep":3600}
JSON
    chat ferry "Crash on resume" "Find why the app crashes when resuming from the background" waiting

    # Terminal agents: one at work, one stopped at a permission prompt, and
    # one that hasn't set a terminal title, so nothing names it yet.
    # The first prints enough to read back through.
    jq '."Renew the staging TLS certificates".steps |= .[:1] + [{
            tool: "Bash", args: "./scripts/check-hosts staging",
            result: [range(1; 401) | "edge-\(.)  ok  expires in \(. % 60 + 20) days"]
        }] + .[1:]' >"$config/fixture-terminal-turns.json" <<'JSON'
{
  "Renew the staging TLS certificates": {
    "title": "Renew staging TLS",
    "steps": [
      {"tool": "Bash", "args": "certbot certificates --config-dir ./staging", "result": ["Found 3 certificates", "staging.example.test expires in 6 days"]},
      {"text": "The staging certificate expires in six days. Renewing it now."}
    ],
    "spinner": "Renewing…",
    "elapsed": "1m 12s"
  },
  "Clean up the offline-mode branch": {
    "title": "Offline-mode cleanup",
    "steps": [
      {"tool": "Bash", "args": "git status --short", "result": [" M src/sync.rs", "?? NOTES.md"]},
      {"text": "Two files changed. I'll commit the sync fix and drop the scratch notes."}
    ],
    "permission": {"title": "Bash command", "command": "git clean -fd && git commit -am 'Resolve sync conflicts offline'", "description": "Remove untracked files and commit", "always": "git commands in this project"}
  },
  "Tidy the changelog before the release": {
    "steps": [
      {"tool": "Read", "args": "CHANGELOG.md", "result": ["Read 212 lines"]},
      {"text": "Three entries repeat the same fix. I'll merge them under 4.12."}
    ],
    "spinner": "Merging entries…",
    "elapsed": "24s"
  }
}
JSON
    local sessions
    sessions=$(evidence cli --json ls --all)
    terminal edge-proxy "Renew the staging TLS certificates" "Renew staging TLS" "$sessions"
    terminal journal "Clean up the offline-mode branch" "Offline-mode cleanup" "$sessions"
    terminal atlas "Tidy the changelog before the release" "" "$sessions"

    # The working chat: a plan, a command and an edit, then it waits for
    # `stream` and streams a long answer.
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-work-@TURN@-a","message":{"id":"m-work-@TURN@-a","role":"assistant","content":[{"type":"text","text":"Invoices drift by a cent when a line has more than two decimal places. I'll find where the rounding happens."}]}}
{"type":"assistant","uuid":"m-work-@TURN@-plan","message":{"id":"m-work-@TURN@-plan","role":"assistant","content":[{"type":"tool_use","id":"m-work-@TURN@-todo","name":"TodoWrite","input":{"todos":[{"content":"Reproduce the drift with a failing test","status":"completed","activeForm":"Reproducing the drift"},{"content":"Round once, at the invoice total","status":"in_progress","activeForm":"Rounding once at the total"},{"content":"Check the tax export still matches","status":"pending","activeForm":"Checking the tax export"}]}}]}}
{"type":"user","uuid":"m-work-@TURN@-plan-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-work-@TURN@-todo","is_error":false,"content":"Todos have been modified successfully."}]}}
{"type":"assistant","uuid":"m-work-@TURN@-b","message":{"id":"m-work-@TURN@-b","role":"assistant","content":[{"type":"tool_use","id":"m-work-@TURN@-test","name":"Bash","input":{"command":"cargo test -p billing rounding","description":"Run the rounding tests"}}]}}
{"type":"user","uuid":"m-work-@TURN@-c","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-work-@TURN@-test","is_error":true,"content":"running 4 tests\ntest rounding::single_line ... ok\ntest rounding::many_lines ... FAILED\ntest rounding::zero ... ok\ntest rounding::negative ... ok\n\nfailures:\n---- rounding::many_lines stdout ----\nassertion `left == right` failed\n  left: 10001\n right: 10000\n\ntest result: FAILED. 3 passed; 1 failed"}]}}
{"type":"assistant","uuid":"m-work-@TURN@-d","message":{"id":"m-work-@TURN@-d","role":"assistant","content":[{"type":"tool_use","id":"m-work-@TURN@-edit","name":"Edit","input":{"file_path":"src/invoice.rs","old_string":"lines.iter().map(|l| l.amount.round_dp(2)).sum()","new_string":"lines.iter().map(|l| l.amount).sum::<Decimal>().round_dp(2)"}}]}}
{"type":"user","uuid":"m-work-@TURN@-e","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-work-@TURN@-edit","is_error":false,"content":"The file src/invoice.rs has been updated successfully."}]}}
{"_await":"mobile-stream"}
JSON
    cat >"$config/fixture-reply.md" <<'MD'
The drift came from rounding **each line** to cents before summing. With many
lines of three-decimal amounts, the per-line rounding errors add up, and a
100-line invoice can be off by a cent or two.

## What I changed

- `src/invoice.rs`: the total now sums the exact amounts and rounds **once**,
  at the end, with banker's rounding as the tax export expects.
- `tests/rounding.rs`: `many_lines` builds 100 lines of `0.333` and checks the
  total is `33.30`.

```rust
pub fn total(lines: &[Line]) -> Decimal {
    lines.iter().map(|l| l.amount).sum::<Decimal>().round_dp(2)
}
```

| File | What changed |
|---|---|
| `src/invoice.rs` | Sums the exact amounts and rounds once, at the total, with banker's rounding |
| `tests/rounding.rs` | `many_lines` checks a 100-line invoice of `0.333` totals `33.30` |

> The tax export still rounds each line on its own, so its total can differ
> from the invoice's by a cent.

## Still to check

1. The tax export reads per-line amounts, so it may now disagree with the
   total by a cent. I'll compare both on last month's invoices.
2. Stripe receives the rounded total; nothing changes there.

All four rounding tests pass now. Next I'll run the tax export comparison and
report any invoice whose total moved.
MD
    printf '0.25\n6\n' >"$config/fixture-stream-reply"
    # The release lets the answer stream. The fixture needs an explicit
    # first-turn settlement to report success after the last text delta.
    if [ ! -e "$config/fixture-first-turn-seconds" ]; then
        printf '0\n' >"$config/fixture-first-turn-seconds"
    fi
    rm -f -- "$config/fixture-release.mobile-stream"
    chat billing-service "Invoice rounding" "Fix the invoice rounding drift on large invoices" working
    rm -f -- "$frames"
}

# Decisions the phone's sheet reads differently, beside live's one approval
# and one question: a long command with a session grant, a patch, a chat
# holding several requests at once (a multi-select question, a form of two
# questions and an approval), as Claude asks parallel tool calls, and a
# command with flags that widen what it does.
cmd_decisions() {
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-long-@TURN@-a","message":{"id":"m-long-@TURN@-a","role":"assistant","content":[{"type":"text","text":"The webhook signatures fail because the test keys rotated. I'll replay last night's failed deliveries against staging with the new secret."}]}}
{"type":"control_request","request_id":"m-long-@TURN@","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"m-long-tool-@TURN@","input":{"command":"STRIPE_WEBHOOK_SECRET=$(op read 'op://staging/stripe/webhook-secret') ./scripts/replay-webhooks --since 2026-12-04T18:00:00Z --until 2026-12-05T06:00:00Z --status failed --endpoint https://staging.billing.example.test/webhooks/stripe --concurrency 4 --dry-run=false | tee /tmp/replay-$(date +%s).log","description":"Replay last night's failed Stripe deliveries against staging"},"permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"./scripts/replay-webhooks:*"}],"behavior":"allow","destination":"localSettings"}]}}
{"_sleep":3600}
JSON
    chat billing-service "Stripe webhooks" "Replay the Stripe webhooks that failed overnight"

    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-patch-@TURN@-a","message":{"id":"m-patch-@TURN@-a","role":"assistant","content":[{"type":"text","text":"Deltas for a closed message are still applied, which duplicates its last line. I'll drop them where they arrive."}]}}
{"type":"control_request","request_id":"m-patch-@TURN@","request":{"subtype":"can_use_tool","tool_name":"Edit","tool_use_id":"m-patch-tool-@TURN@","input":{"file_path":"crates/cagents-ui-transcript/src/stream.rs","old_string":"    fn apply(&mut self, delta: Delta) {\n        let item = self.items.entry(delta.item).or_default();\n        item.text.push_str(&delta.text);\n    }","new_string":"    fn apply(&mut self, delta: Delta) {\n        // A closed message is whole; a late delta would repeat its end.\n        if self.closed.contains(&delta.item) {\n            return;\n        }\n        let item = self.items.entry(delta.item).or_default();\n        item.text.push_str(&delta.text);\n    }"}}}
{"_sleep":3600}
JSON
    chat cagents "Transcript pipeline" "Fix the duplicated last line after a message closes"

    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-many-@TURN@-a","message":{"id":"m-many-@TURN@-a","role":"assistant","content":[{"type":"text","text":"The release notes draft is ready. Before I publish, I need a few answers and one command."}]}}
{"type":"control_request","request_id":"m-many-@TURN@-q1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"m-many-q1-@TURN@","input":{"questions":[{"question":"Which platforms should the notes cover?","header":"Platforms","multiSelect":true,"options":[{"label":"iOS","description":"Version 4.12, in review"},{"label":"Android","description":"Version 4.12, rolled out to 20%"},{"label":"Web","description":"Deployed Tuesday"},{"label":"Desktop"}]}]}}}
{"type":"control_request","request_id":"m-many-@TURN@-q2","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","tool_use_id":"m-many-q2-@TURN@","input":{"questions":[{"question":"How should the search change be described?","header":"Search","multiSelect":false,"options":[{"label":"As a new feature","description":"Search now covers attachments"},{"label":"As a fix","description":"Search no longer misses attachments"}]},{"question":"Who should be credited?","header":"Credits","multiSelect":false,"options":[{"label":"The whole team"},{"label":"Nobody by name"}]}]}}}
{"type":"control_request","request_id":"m-many-@TURN@-cmd","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"m-many-cmd-@TURN@","input":{"command":"gh release create v4.12.0 --notes-file RELEASE_NOTES.md --draft","description":"Create the draft release on GitHub"}}}
{"_sleep":3600}
JSON
    chat atlas "Release notes" "Write and publish the 4.12 release notes"

    # A command whose flags widen what it does, so neither the phone's line
    # nor one tap can stand for it.
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-flags-@TURN@-a","message":{"id":"m-flags-@TURN@-a","role":"assistant","content":[{"type":"text","text":"The soak test needs the real network and runs for a while, so I'll start it outside the sandbox and keep working meanwhile."}]}}
{"type":"control_request","request_id":"m-flags-@TURN@","request":{"subtype":"can_use_tool","tool_name":"Bash","tool_use_id":"m-flags-tool-@TURN@","input":{"command":"./scripts/soak --target staging --minutes 9","description":"Run the staging soak test","timeout":600000,"dangerouslyDisableSandbox":true,"run_in_background":true}}}
{"_sleep":3600}
JSON
    chat billing-service "Stripe webhooks" "Soak-test the staging billing API"
    rm -f -- "$frames"
}

# Turns long enough to read as the desktop's timeline does: a finished one
# that plans, reads, searches, runs a failing then a passing test, edits two
# files and adds a third, then answers with a wide code block; and one that
# fails partway, after its first steps.
cmd_timeline() {
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-tl-@TURN@-a","message":{"id":"m-tl-@TURN@-a","role":"assistant","content":[{"type":"text","text":"The tax export rounds each line, so its total can differ from the invoice's by a cent. I'll make it round once, as the invoice now does."}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-plan","message":{"id":"m-tl-@TURN@-plan","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-todo","name":"TodoWrite","input":{"todos":[{"content":"Find where the export rounds","status":"completed","activeForm":"Finding where the export rounds"},{"content":"Round once, at the export total","status":"completed","activeForm":"Rounding once at the total"},{"content":"Compare last month's invoices","status":"completed","activeForm":"Comparing last month's invoices"}]}}]}}
{"type":"user","uuid":"m-tl-@TURN@-plan-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-todo","is_error":false,"content":"Todos have been modified successfully."}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-b","message":{"id":"m-tl-@TURN@-b","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-read","name":"Read","input":{"file_path":"src/tax/export.rs"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-b-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-read","is_error":false,"content":"     1\tuse rust_decimal::Decimal;\n     2\t\n     3\tpub fn export_total(lines: &[Line]) -> Decimal {\n     4\t    lines.iter().map(|l| l.tax.round_dp(2)).sum()\n     5\t}"}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-c","message":{"id":"m-tl-@TURN@-c","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-grep","name":"Grep","input":{"pattern":"round_dp\\(","path":"src","output_mode":"content"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-c-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-grep","is_error":false,"content":"src/invoice.rs:14:    lines.iter().map(|l| l.amount).sum::<Decimal>().round_dp(2)\nsrc/tax/export.rs:4:    lines.iter().map(|l| l.tax.round_dp(2)).sum()"}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-d","message":{"id":"m-tl-@TURN@-d","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-test1","name":"Bash","input":{"command":"cargo test -p billing tax_export","description":"Run the tax export tests"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-d-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-test1","is_error":true,"content":"running 3 tests\ntest tax_export::matches_invoice ... FAILED\ntest tax_export::empty ... ok\ntest tax_export::single ... ok\n\ntest result: FAILED. 2 passed; 1 failed"}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-e","message":{"id":"m-tl-@TURN@-e","role":"assistant","content":[{"type":"text","text":"It fails as expected: the export's total is a cent above the invoice's. Rounding once fixes both."}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-f","message":{"id":"m-tl-@TURN@-f","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-edit1","name":"Edit","input":{"file_path":"src/tax/export.rs","old_string":"pub fn export_total(lines: &[Line]) -> Decimal {\n    lines.iter().map(|l| l.tax.round_dp(2)).sum()\n}","new_string":"pub fn export_total(lines: &[Line]) -> Decimal {\n    // Round once, at the total, as the invoice does.\n    lines\n        .iter()\n        .map(|l| l.tax)\n        .sum::<Decimal>()\n        .round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven)\n}"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-f-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-edit1","is_error":false,"content":"The file src/tax/export.rs has been updated successfully."}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-g","message":{"id":"m-tl-@TURN@-g","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-edit2","name":"Edit","input":{"file_path":"src/tax/mod.rs","old_string":"use rust_decimal::Decimal;","new_string":"use rust_decimal::{Decimal, RoundingStrategy};"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-g-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-edit2","is_error":false,"content":"The file src/tax/mod.rs has been updated successfully."}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-h","message":{"id":"m-tl-@TURN@-h","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-write","name":"Write","input":{"file_path":"tests/tax_export_matches.rs","content":"use billing::{invoice, tax};\n\n#[test]\nfn the_export_total_matches_the_invoice() {\n    let lines = fixtures::lines(100, \"0.333\");\n    assert_eq!(tax::export_total(&lines), invoice::total(&lines));\n}\n"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-h-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-write","is_error":false,"content":"File created successfully at: tests/tax_export_matches.rs"}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-i","message":{"id":"m-tl-@TURN@-i","role":"assistant","content":[{"type":"tool_use","id":"m-tl-@TURN@-test2","name":"Bash","input":{"command":"cargo test -p billing","description":"Run the billing tests"}}]}}
{"type":"user","uuid":"m-tl-@TURN@-i-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tl-@TURN@-test2","is_error":false,"content":"running 12 tests\n............\ntest result: ok. 12 passed; 0 failed"}]}}
{"type":"assistant","uuid":"m-tl-@TURN@-j","message":{"id":"m-tl-@TURN@-j","role":"assistant","content":[{"type":"text","text":"The export now rounds once, at its total, so it matches the invoice on every one of last month's 1,284 invoices.\n\n```rust\npub fn export_total(lines: &[Line]) -> Decimal {\n    lines.iter().map(|l| l.tax).sum::<Decimal>().round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven)\n}\n```\n\nAll 12 billing tests pass, including the new `the_export_total_matches_the_invoice`."}]}}
{"type":"result","uuid":"m-tl-@TURN@-r","subtype":"success","is_error":false,"result":"The tax export rounds once, at its total."}
{"_end":true}
JSON
    chat billing-service "Tax export" "Make the tax export total match the invoice"

    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-tlf-@TURN@-a","message":{"id":"m-tlf-@TURN@-a","role":"assistant","content":[{"type":"tool_use","id":"m-tlf-@TURN@-read","name":"Read","input":{"file_path":"eval/tokenizer.py"}}]}}
{"type":"user","uuid":"m-tlf-@TURN@-a-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tlf-@TURN@-read","is_error":false,"content":"     1\timport sentencepiece as spm"}]}}
{"type":"assistant","uuid":"m-tlf-@TURN@-b","message":{"id":"m-tlf-@TURN@-b","role":"assistant","content":[{"type":"tool_use","id":"m-tlf-@TURN@-run","name":"Bash","input":{"command":"python -m eval.drift --old v3 --new v4 --sample 5000","description":"Measure the tokenizer drift"}}]}}
{"type":"user","uuid":"m-tlf-@TURN@-b-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tlf-@TURN@-run","is_error":true,"content":"Traceback (most recent call last):\n  File \"eval/drift.py\", line 41, in <module>\n    old = spm.SentencePieceProcessor(model_file=args.old)\nOSError: Not found: \"v3\": No such file or directory"}]}}
{"type":"result","uuid":"m-tlf-@TURN@-r","subtype":"error_during_execution","is_error":true,"errors":["API Error: 529 Overloaded. The model is busy; try again in a few minutes."]}
{"_end":true}
JSON
    chat glacier-ml "Tokenizer drift" "Measure how far the v4 tokenizer drifts from v3"

    # At work: it read, searched and ran a test that failed, said why, and
    # holds on a second run of the tests, which stays running.
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-tlw-@TURN@-a","message":{"id":"m-tlw-@TURN@-a","role":"assistant","content":[{"type":"tool_use","id":"m-tlw-@TURN@-read","name":"Read","input":{"file_path":"src/webhooks/verify.rs"}}]}}
{"type":"user","uuid":"m-tlw-@TURN@-a-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tlw-@TURN@-read","is_error":false,"content":"     1\tpub fn verify(secret: &str, payload: &[u8], header: &str) -> bool {"}]}}
{"type":"assistant","uuid":"m-tlw-@TURN@-b","message":{"id":"m-tlw-@TURN@-b","role":"assistant","content":[{"type":"tool_use","id":"m-tlw-@TURN@-grep","name":"Grep","input":{"pattern":"STRIPE_WEBHOOK_SECRET","path":"src"}}]}}
{"type":"user","uuid":"m-tlw-@TURN@-b-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tlw-@TURN@-grep","is_error":false,"content":"src/webhooks/mod.rs:12"}]}}
{"type":"assistant","uuid":"m-tlw-@TURN@-c","message":{"id":"m-tlw-@TURN@-c","role":"assistant","content":[{"type":"tool_use","id":"m-tlw-@TURN@-t1","name":"Bash","input":{"command":"cargo test -p billing webhooks::verify","description":"Run the signature tests"}}]}}
{"type":"user","uuid":"m-tlw-@TURN@-c-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-tlw-@TURN@-t1","is_error":true,"content":"test webhooks::verify::rotated_secret ... FAILED\n\ntest result: FAILED. 5 passed; 1 failed"}]}}
{"type":"assistant","uuid":"m-tlw-@TURN@-d","message":{"id":"m-tlw-@TURN@-d","role":"assistant","content":[{"type":"text","text":"The verifier only tries the newest secret, so deliveries signed before the rotation fail. I'll accept the previous secret for a day and run the tests again."}]}}
{"type":"assistant","uuid":"m-tlw-@TURN@-e","message":{"id":"m-tlw-@TURN@-e","role":"assistant","content":[{"type":"tool_use","id":"m-tlw-@TURN@-t2","name":"Bash","input":{"command":"cargo test -p billing webhooks","description":"Run the webhook tests"}}]}}
{"_sleep":3600}
JSON
    chat billing-service "Stripe webhooks" "Find why Stripe webhook signatures fail after the key rotation" working
    rm -f -- "$frames"
}

# An answer with math: in its lines, on lines of its own, in a list and a
# table, one formula no typesetter knows, and dollar signs that are none; and
# one whose formulas are wider than a phone.
cmd_math() {
    cat >"$frames" <<'JSON'
{"type": "assistant", "uuid": "m-math-@TURN@-a", "message": {"id": "m-math-@TURN@-a", "role": "assistant", "content": [{"type": "text", "text": "Warmup matters because Adam's second moment starts from few samples. With $\\beta_2 = 0.999$, the estimate at step $t$ is biased by a factor of $1 - \\beta_2^t$:\n\n$$\n\\hat{v}_t = \\frac{v_t}{1 - \\beta_2^t}, \\qquad\nv_t = (1 - \\beta_2) \\sum_{i=1}^{t} \\beta_2^{t-i} g_i^2\n$$\n\n## What I set\n\n1. Scale the step by \\(\\min(1, t / T_w)\\), so $\\eta_t \\le \\eta_{\\max}$ until step $T_w$.\n2. Keep `$LR_MAX` in the run's config, beside `$HOME/runs`.\n3. The two sweeps cost $5 and $10.\n\nThe loss is the usual one:\n\n\\[\n\\mathcal{L}(\\theta) = -\\frac{1}{N} \\sum_{n=1}^{N} \\log p_\\theta(y_n \\mid x_n) + \\frac{\\lambda}{2} \\lVert \\theta \\rVert_2^2\n\\]\n\n| Warmup | Loss at $t = 10^4$ | Spread $\\sigma$ |\n|---|---:|---:|\n| $T_w = 500$ | 2.31 | 0.04 |\n| $T_w = 2000$ | 2.27 | 0.01 |\n\nOne I can't typeset stays as written: $\\notacommand{x}$.\\\nSo 2,000 steps it is, where $\\frac{\\partial \\mathcal{L}}{\\partial \\theta}$ stays bounded."}]}}
{"type":"result","uuid":"m-math-@TURN@-r","subtype":"success","is_error":false,"result":"Set a warmup of 2,000 steps."}
{"_end":true}
JSON
    chat glacier-ml "Eval harness" "Work out how long the learning rate should warm up"
    cat >"$frames" <<'JSON'
{"type": "assistant", "uuid": "m-wide-@TURN@-a", "message": {"id": "m-wide-@TURN@-a", "role": "assistant", "content": [{"type": "text", "text": "Yes. With the scores left as they are, every row of the weights still sums to one:\n\n$$\n\\operatorname{Attention}(Q, K, V) = \\operatorname{softmax}\\left(\\frac{Q K^\\top}{\\sqrt{d_k}} + M\\right) V, \\qquad \\sum_{j=1}^{n} \\frac{\\exp(q_i^\\top k_j / \\sqrt{d_k})}{\\sum_{l=1}^{n} \\exp(q_i^\\top k_l / \\sqrt{d_k})} = 1\n$$\n\nIn one line, $\\operatorname{Var}(q^\\top k) = \\sum_{i=1}^{d_k} \\operatorname{Var}(q_i k_i) = \\sum_{i=1}^{d_k} \\operatorname{Var}(q_i) \\operatorname{Var}(k_i) = d_k$, so dividing by $\\sqrt{d_k}$ keeps the scores near one."}]}}
{"type":"result","uuid":"m-wide-@TURN@-r","subtype":"success","is_error":false,"result":"The weights still sum to one."}
{"_end":true}
JSON
    chat glacier-ml "Tokenizer drift" "Do the attention weights still sum to one with the mask added?"
    rm -f -- "$frames"
}

# An agent that other agents write to while it works, and which the person
# then asks for more: the first exchange is behind the person, the second at
# work with three helpers, so its status has more to say than a phone's bar
# has room for.
cmd_agents() {
    local prompt="Get the 4.12 release ready to tag" agent
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-rel-@TURN@-a","message":{"id":"m-rel-@TURN@-a","role":"assistant","content":[{"type":"text","text":"I'll check what is merged since 4.11 and whether the suites pass."}]}}
{"type":"assistant","uuid":"m-rel-@TURN@-log","message":{"id":"m-rel-@TURN@-log","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-log-t","name":"Bash","input":{"command":"git log --oneline v4.11.0..main","description":"List what is merged since 4.11"}}]}}
{"type":"user","uuid":"m-rel-@TURN@-log-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-rel-@TURN@-log-t","is_error":false,"content":"a1c9e02 Search covers attachments\n7be4410 Fix the crash on resume\n0d2f3b8 Round invoices once"}]}}
{"type":"assistant","uuid":"m-rel-@TURN@-read","message":{"id":"m-rel-@TURN@-read","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-read-t","name":"Read","input":{"file_path":"RELEASE_NOTES.md"}}]}}
{"type":"user","uuid":"m-rel-@TURN@-read-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-rel-@TURN@-read-t","is_error":false,"content":"     1\t# 4.12"}]}}
{"type":"assistant","uuid":"m-rel-@TURN@-b","message":{"id":"m-rel-@TURN@-b","role":"assistant","content":[{"type":"text","text":"Three changes are in. The iOS suite is still running, so I'll write the notes meanwhile."}]}}
{"type":"user","uuid":"m-rel-@TURN@-m1","message":{"role":"user","content":"Another Claude session sent a message while you were working:\n<cross-session-message from=\"uds:/tmp/fixture-m1.sock\" from-name=\"iOS suite\">\nThe iOS suite **passes**: 412 tests in 9 minutes.\n\n- `ResumeTests` failed once and passed on the second run.\n- The crash on resume no longer happens on iOS 18.\n\nI kept the logs in `build/ios-412`.\n</cross-session-message>"}}
{"type":"assistant","uuid":"m-rel-@TURN@-edit","message":{"id":"m-rel-@TURN@-edit","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-edit-t","name":"Edit","input":{"file_path":"RELEASE_NOTES.md","old_string":"# 4.12","new_string":"# 4.12\n\n- Search covers attachments\n- The app no longer crashes when it resumes"}}]}}
{"type":"user","uuid":"m-rel-@TURN@-edit-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-rel-@TURN@-edit-t","is_error":false,"content":"The file RELEASE_NOTES.md has been updated successfully."}]}}
{"type":"assistant","uuid":"m-rel-@TURN@-test","message":{"id":"m-rel-@TURN@-test","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-test-t","name":"Bash","input":{"command":"./scripts/check-notes RELEASE_NOTES.md","description":"Check the release notes"}}]}}
{"type":"user","uuid":"m-rel-@TURN@-test-r","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"m-rel-@TURN@-test-t","is_error":false,"content":"All 2 entries link to a merged change."}]}}
{"type":"user","uuid":"m-rel-@TURN@-m2","message":{"role":"user","content":"Another Claude session sent a message while you were working:\n<cross-session-message from=\"uds:/tmp/fixture-m2.sock\" from-name=\"Android suite\">\nOne of 388 Android tests fails: `SearchTest.findsAttachment`. It waits for the index two seconds, and the emulator took three. I raised the wait and it passes.\n</cross-session-message>"}}
{"type":"assistant","uuid":"m-rel-@TURN@-c","message":{"id":"m-rel-@TURN@-c","role":"assistant","content":[{"type":"text","text":"4.12 is ready to tag: both suites pass and the notes cover all three changes."}]}}
{"type":"result","uuid":"m-rel-@TURN@-end","subtype":"success","is_error":false,"result":"4.12 is ready to tag."}
{"_end":true}
JSON
    chat atlas "Release notes" "$prompt"
    agent=$(awk -F '\t' -v prompt="$prompt" '$1 == prompt { id = $2 } END { print id }' "$spawned")
    cat >"$frames" <<'JSON'
{"type":"assistant","uuid":"m-rel-@TURN@-d","message":{"id":"m-rel-@TURN@-d","role":"assistant","content":[{"type":"text","text":"I'll have the three store listings checked side by side while I tag the build."}]}}
{"type":"assistant","uuid":"m-rel-@TURN@-h1","message":{"id":"m-rel-@TURN@-h1","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-h1-t","name":"Agent","input":{"description":"Check the App Store listing","prompt":"Check the App Store listing.","subagent_type":"general-purpose","run_in_background":true}}]}}
{"type":"system","subtype":"task_started","uuid":"m-rel-@TURN@-h1-s","task_id":"m-rel-@TURN@-h1-task","tool_use_id":"m-rel-@TURN@-h1-t","task_type":"local_agent","description":"Check the App Store listing"}
{"type":"assistant","uuid":"m-rel-@TURN@-h2","message":{"id":"m-rel-@TURN@-h2","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-h2-t","name":"Agent","input":{"description":"Check the Play Store listing","prompt":"Check the Play Store listing.","subagent_type":"general-purpose","run_in_background":true}}]}}
{"type":"system","subtype":"task_started","uuid":"m-rel-@TURN@-h2-s","task_id":"m-rel-@TURN@-h2-task","tool_use_id":"m-rel-@TURN@-h2-t","task_type":"local_agent","description":"Check the Play Store listing"}
{"type":"assistant","uuid":"m-rel-@TURN@-h3","message":{"id":"m-rel-@TURN@-h3","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-h3-t","name":"Agent","input":{"description":"Check the website","prompt":"Check the website.","subagent_type":"general-purpose","run_in_background":true}}]}}
{"type":"system","subtype":"task_started","uuid":"m-rel-@TURN@-h3-s","task_id":"m-rel-@TURN@-h3-task","tool_use_id":"m-rel-@TURN@-h3-t","task_type":"local_agent","description":"Check the website"}
{"type":"user","uuid":"m-rel-@TURN@-m3","message":{"role":"user","content":"Another Claude session sent a message while you were working:\n<cross-session-message from=\"uds:/tmp/fixture-m3.sock\" from-name=\"iOS suite\">\nThe build is uploaded to TestFlight. Apple takes about ten minutes to process it, and I'll say when testers can install it.\n</cross-session-message>"}}
{"type":"assistant","uuid":"m-rel-@TURN@-tag","message":{"id":"m-rel-@TURN@-tag","role":"assistant","content":[{"type":"tool_use","id":"m-rel-@TURN@-tag-t","name":"Bash","input":{"command":"git tag -s v4.12.0 -m 'Atlas 4.12' && git push origin v4.12.0","description":"Tag 4.12 and push the tag"}}]}}
{"_sleep":3600}
JSON
    evidence cli agent send "$agent" "Tag it, and check the store listings" >/dev/null
    sleep 4
    rm -f -- "$frames"
}

# saved ID AGE DIRECTORY TITLE [PROMPT REPLY]...: a conversation Claude Code
# keeps of DIRECTORY, last changed AGE ago, which no agent or pane has open.
saved() {
    local id=$1 age=$2 cwd=$3 title=$4 folder transcript parent=null number=0
    shift 4
    folder=$config/projects/$(jq -Rr 'gsub("[^a-zA-Z0-9]"; "-")' <<<"$cwd")
    transcript=$folder/$id.jsonl
    mkdir -p "$folder"
    while [ $# -gt 0 ]; do
        number=$((number + 1))
        jq -cn --arg id "$id" --arg cwd "$cwd" --argjson parent "$parent" --arg turn "$id-$number" --arg prompt "$1" --arg reply "$2" '
            {type: "user", uuid: ($turn + "-prompt"), parentUuid: $parent, sessionId: $id, cwd: $cwd, message: {role: "user", content: $prompt}},
            {type: "assistant", uuid: ($turn + "-reply"), parentUuid: ($turn + "-prompt"), sessionId: $id, cwd: $cwd, message: {id: ($turn + "-reply"), role: "assistant", content: [{type: "text", text: $reply}]}}'
        parent="\"$id-$number-reply\""
        shift 2
    done >"$transcript"
    jq -cn --arg id "$id" --arg title "$title" '{type: "ai-title", sessionId: $id, aiTitle: $title}' >>"$transcript"
    touch -d "$age ago" "$transcript"
}

# Conversations from before, for the phone's Resume conversation: across
# projects and a worktree, one found only by what was said in it ("cent"),
# and one whose folder is gone.
cmd_history() {
    saved 5b0e6a10-0000-4000-8000-000000000001 "3 hours" "$projects/billing-service" "Quarterly revenue report" \
        "Build the quarterly revenue report from the ledger" \
        "The report groups the ledger by month and currency. Its totals match the dashboard for the last two quarters." \
        "The third quarter is off by a cent. Find out why." \
        "One refund was converted at the rate of the day it was paid out rather than of the sale. I listed it at the end of the report and left the ledger as it is."
    saved 5b0e6a10-0000-4000-8000-000000000002 "2 days" "$projects/atlas" "Offline map tiles" \
        "How large would offline tiles for one city be?" \
        "About 140 MB for zoom levels 0 to 16. Dropping level 16 brings it to 38 MB, and streets stay readable."
    saved 5b0e6a10-0000-4000-8000-000000000003 "6 days" "$projects/atlas-feature-search" "Search inside attachments" \
        "Plan how search could cover attached PDFs" \
        "Extract the text when a file is attached, keep it beside the note, and index both together. Scanned pages would need OCR, which I would leave for later."
    saved 5b0e6a10-0000-4000-8000-000000000004 "3 weeks" "$projects/glacier-ml" "Learning rate warmup" \
        "Compare a warmup of 500 and 2,000 steps" \
        "2,000 steps ends 0.4% lower in validation loss across three seeds, and the runs spread less."
    # Claude Code can't go on in a folder that isn't there.
    saved 5b0e6a10-0000-4000-8000-000000000005 "5 weeks" "$projects/atlas/prototypes/globe" "Globe view prototype" \
        "Sketch a globe view with the existing tiles" \
        "The sketch renders at 60 frames per second on a laptop. The poles still need their own tiles."
}

case ${1:-} in
    live) cmd_live ;;
    decisions) cmd_decisions ;;
    timeline) cmd_timeline ;;
    math) cmd_math ;;
    history) cmd_history ;;
    agents) cmd_agents ;;
    stream) touch "$config/fixture-release.mobile-stream" ;;
    *) sed -n '2,30p' "$0" >&2; exit 2 ;;
esac
