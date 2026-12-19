#!/bin/bash
# A Claude conversation whose agent points the person at a line of code with
# `cagents pane open PATH:LINE`, for native evidence of the editor pane it
# opens beside the agent's own.
#
# Run from a checkout on the build host, with CAGENTS_EVIDENCE_TASK naming a
# scripts/native-evidence task (see "Native evidence" in docs/development.md),
# inside a ready session:
#
#   scripts/native-evidence start after --width 1500
#   tests/fixtures/agent-file-open-scene.sh
#   scripts/native-evidence stop
#
# From a cagents session, give `scripts/native-evidence --remote fw16 pair` a
# steps file that runs it as `CAGENTS_EVIDENCE_TASK=$task
# "$tool/tests/fixtures/agent-file-open-scene.sh"`.
#
# The scene commits src/session.rs to the fixture's project, so it is in
# whichever checkout the agent works in. The conversation's one turn really
# runs `cagents pane open src/session.rs:42` from the agent's directory. It
# shoots, with the side's prefix as native-evidence does:
#
#   file-open   the channel once the turn has answered: with this change, an
#               editor pane right of the conversation, at line 42, and the
#               conversation's composer still focused; before it, the
#               command's refusal in the turn
#
# A state that does not appear within 30 seconds is logged and the scene goes
# on, so a missing state is visible in the log and the shot.
set -u
. "$(dirname -- "$(readlink -f -- "${BASH_SOURCE[0]}")")/lib/fixture-home.sh"
require_fixture_home HOME "${CAGENTS_EVIDENCE_TASK:+$CAGENTS_EVIDENCE_TASK/fixture/home}"
require_fixture_home CLAUDE_CONFIG_DIR "$CAGENTS_EVIDENCE_TASK/fixture/home/.claude"

here=$(cd "$(dirname "$0")" && pwd)
ne=$here/../../scripts/native-evidence
: "${CAGENTS_EVIDENCE_TASK:?name the native-evidence task}"
fixture=$CAGENTS_EVIDENCE_TASK/fixture
config=$fixture/home/.claude
project=$fixture/home/project

log() { printf '== %s file-open %s\n' "$(date +%T)" "$*"; }
shot() {
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    "$ne" shot "$1" >/dev/null && log "shot $1" || log "shot failed: $1"
}

mkdir -p "$config" "$project/src"
{
    printf '%s\n' \
        '//! Keeps a signed-in session fresh.' \
        '' \
        'use std::time::{Duration, Instant};' \
        '' \
        'pub struct Session {' \
        '    token: String,' \
        '    expires: Instant,' \
        '    attempts: u32,' \
        '}' \
        ''
    for line in $(seq 11 35); do
        printf '// Note %d: the session keeps its token until it expires.\n' "$line"
    done
    printf '%s\n' \
        'impl Session {' \
        '    pub fn refresh(&mut self, now: Instant) -> Result<(), Error> {' \
        '        if now < self.expires {' \
        '            return Ok(());' \
        '        }' \
        '        self.attempts += 1;' \
        '        // Retries without waiting, so two windows race for one token.' \
        '        let token = fetch_token(&self.token)?;' \
        '        self.token = token;' \
        '        self.expires = now + Duration::from_secs(3600);' \
        '        Ok(())' \
        '    }' \
        '}'
} >"$project/src/session.rs"
git -C "$project" add src/session.rs >/dev/null 2>&1
git -C "$project" -c user.name=Fixture -c user.email=fixture@example.invalid \
    commit --quiet -m 'Add the session' >/dev/null 2>&1 || log "the session file was already committed"

printf '%s\n' 'cagents pane open src/session.rs:42' >"$config/fixture-run-once"
printf '%s\n' 'Line 42 retries the refresh without waiting, so two windows race for one token. I opened it beside us.' \
    >"$config/fixture-reply.md"
reply='Line 42|race for one token'
prompt='Why do two windows sign out together?'

# A fresh fixture has no project open yet; opening one again is harmless.
"$ne" cli project open "$project" >/dev/null 2>&1 || log "project open failed"
sleep 2
"$ne" cli --json agent spawn --provider claude --model haiku --surface chat \
    --repository "$project" --prompt "$prompt" >/dev/null ||
    log "spawn failed"
opened=
for _ in $(seq 20); do
    sleep 4
    "$ne" drive hover 1,1 >/dev/null 2>&1
    sleep 1
    row=$("$ne" drive observe 2>/dev/null | grep -E 'Open channel Why do two' | head -1 |
        sed -E 's/^ *\[[at][0-9]+\] +([0-9]+), +([0-9]+) +([0-9]+)x([0-9]+).*/\1 \2 \3 \4/' |
        awk '{printf "%d,%d", $1 + $3 / 2, $2 + $4 / 2}')
    [ -n "$row" ] || continue
    "$ne" drive click "$row" >/dev/null 2>&1
    sleep 3
    "$ne" drive observe 2>/dev/null | grep -qE "$reply" || continue
    opened=1
    break
done
if [ -z "$opened" ]; then
    "$ne" shot file-open-did-not-answer >/dev/null 2>&1
    log "the conversation did not answer"
    exit 1
fi
# The editor pane is titled by its file; a build without the command has none.
shown=
for _ in $(seq 30); do
    "$ne" drive observe 2>/dev/null | grep -q 'session.rs' && { shown=1; break; }
    sleep 1
done
[ -n "$shown" ] || log "no pane showed session.rs after 30 seconds"
sleep 2
shot file-open
log done
