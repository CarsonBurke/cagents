#!/usr/bin/python3
"""What an update must carry on from busy work, checked after it ends.

- An agent's run the update stopped must carry on as the same run (#5571
  part 1): `--expect-continued-run` requires the seeded Codex agent's run,
  running when the update was confirmed, to end Succeeded under its own run
  ID, after a new turn on its own conversation that the update did not send
  before it was confirmed.
- A Claude chat with background subagents (#5571 part 3): `--background-agents`
  seeds `chat-subagents`, whose first turn starts two background agents and
  stays busy. Nothing may refuse after the confirmation. The review either
  names the chat, saying its turn stops or why the update waits for it, or
  carries it on: a carried chat is counted under Keep running, its turn is not
  interrupted and the same run is still running after the update.
- An idle, unviewed TUI holding a modifier (#5564): `--held-tui` starts `vi`
  in the terminal `--hold-modifier` leaves holding one. The update must not
  refuse for it, and the terminal must still be running `vi` afterwards.
"""
import json
from pathlib import Path
import re

import rehearse_update_queued as queued

SUBAGENTS = 'home/.claude/fixture-subagents'
SUBAGENT_CHAT = 'chat-subagents'
SUBAGENT_PROMPT = 'Seeded subagents chat'
# The background agents the Claude fake starts in each turn while
# fixture-subagents exists (subagents_turn in chat-composer-claude.sh).
SUBAGENT_TASKS = ('Map the submission pipeline', 'Plan a retry that fits the time limit')
CODEX_AGENT = 'codex-alpha'
# Refusals #5571 part 3 and #5564 reported after confirmation.
LATE_REFUSALS = re.compile(r'cannot safely interrupt this conversation|finish its turn before updating'
                           r'|still pending and cannot be checkpointed', re.IGNORECASE)
# A review line saying the update stops a conversation's turn.
STOPS_TURN = re.compile(r'current turn[^;]*\bstops?\b|stops this agent.s current turn', re.IGNORECASE)
HELD_TUI = 'exec vi -n\r'
# A review line saying the update waits for a conversation.
WAITS = re.compile(r'\bthe update (?:waits|will wait)\b', re.IGNORECASE)
# The review's count of the agents the update carries, which it lists only
# where one needs explaining.
KEPT_AGENTS = re.compile(r'^\s*Keep running \(\d+\).*\b\d+ agents?\b', re.MULTILINE)


def update_text(update_logs):
    return '\n'.join(Path(path).read_text(errors='replace').replace('\r', '') for path in update_logs)


def agent_record(snapshot, name):
    for key, record in (snapshot.get('agents') or {}).items():
        if (record.get('agent') or {}).get('name') == name:
            return key, record
    return None, None


def wait_outcome(rehearsal, run, timeout):
    """The state an agent run ended in and when, in seconds since the epoch,
    waiting up to TIMEOUT seconds."""
    _, response = rehearsal.cli('agent', 'wait', run, '--timeout', str(timeout), check=False, timeout=timeout+30)
    results = (response.get('data') or {}).get('results') if isinstance(response, dict) else None
    if isinstance(results, list) and results:
        ended = results[0].get('run') or {}
        finished = ended.get('finished_ms')
        return ended.get('state') or results[0].get('outcome'), finished/1000 if finished else None
    return None, None


def continuation(before_run, outcome, codex_events, confirmed_at, finished_at=None):
    """Judge one stopped run's continuation. Returns (evidence, errors)."""
    errors = []
    parent = [event for event in codex_events if event.get('event') == 'request' and event.get('parent')]
    interrupts = [event['time'] for event in parent if event.get('method') == 'turn/interrupt']
    later = [event['time'] for event in parent if event.get('method') == 'turn/start'
             and confirmed_at is not None and event['time'] > confirmed_at]
    evidence = {'run': before_run, 'outcome': outcome, 'finished_at': finished_at, 'interrupted_at': interrupts,
                'turns_started_after_confirmation': later}
    if not before_run:
        errors.append(f'continued run: case-invalid: {CODEX_AGENT} had no running run when the update began')
    if str(outcome).lower() != 'succeeded':
        errors.append(f'continued run: {CODEX_AGENT}\'s run {before_run}, stopped by the update, ended {outcome}, '
                      'not succeeded as the same run')
    if not later:
        errors.append(f'continued run: {CODEX_AGENT}\'s conversation started no turn after the update was confirmed')
    elif finished_at is None or finished_at <= max(later):
        # A run settled when the update stopped it, with the continuation
        # under another run, ends before that turn starts.
        errors.append(f'continued run: {CODEX_AGENT}\'s run {before_run} ended at {finished_at}, not after the turn '
                      f'that continued it started at {max(later)}')
    return evidence, errors


def verify_continued_run(rehearsal, confirmed_at, *, timeout=300):
    root = rehearsal.root
    before = json.loads((root/'records/before/snapshot.json').read_text())
    _, record = agent_record(before, CODEX_AGENT)
    running = record and str(record.get('state')).lower() == 'running'
    run = record.get('run') if running else None
    outcome, finished_at = wait_outcome(rehearsal, run, timeout) if run else (None, None)
    evidence, errors = continuation(run, outcome, queued.read_jsonl(root/'logs/codex-provider.jsonl'), confirmed_at,
                                    finished_at)
    return evidence, errors


def background_review(transcript, turns, before=None, after=None):
    """Judge what the update did with chat-subagents. BEFORE and AFTER are its
    (run, state) when the update began and once it ended. Returns (evidence,
    errors)."""
    errors = []
    lines = [line.strip() for line in transcript.splitlines() if SUBAGENT_CHAT in line]
    started = queued.starts(turns, SUBAGENT_PROMPT)
    pids = {row['pid'] for row in started}
    interrupted = [row for row in turns if row.get('event') == 'interrupted' and row.get('pid') in pids]
    def running(record):
        return bool(record and record[0]) and str(record[1]).lower() == 'running'
    carried_on = (not interrupted and running(before) and running(after) and before[0] == after[0]
                  and bool(KEPT_AGENTS.search(transcript)))
    evidence = {'review_lines': lines, 'tasks_named': [task for task in SUBAGENT_TASKS if task in transcript],
                'interrupted_turns': len(interrupted), 'late_refusals': LATE_REFUSALS.findall(transcript),
                'before': before, 'after': after, 'carried_on': carried_on}
    if not started:
        errors.append(f'background agents: case-invalid: {SUBAGENT_CHAT} never started its turn')
    if interrupted and not any(STOPS_TURN.search(line) for line in lines):
        errors.append(f'background agents: the update interrupted {SUBAGENT_CHAT}\'s turn, which its review did '
                      'not say it would stop')
    elif not interrupted and not carried_on and not any(WAITS.search(line) for line in lines):
        # Saying it keeps working is not enough: its run must still be going.
        errors.append(f'background agents: the update neither carried {SUBAGENT_CHAT}\'s run on (before {before}, '
                      f'after {after}) nor said it waits for it' + ('' if lines else '; its review never named it'))
    if evidence['late_refusals']:
        errors.append(f'the update refused: {", ".join(sorted(set(evidence["late_refusals"])))}')
    return evidence, errors


def agent_run(rehearsal, snapshot, name):
    """NAME's (run, state) now, by its agent ID in SNAPSHOT."""
    key, _ = agent_record(snapshot, name)
    if not key:
        return None
    _, response = rehearsal.cli('--no-start', 'agent', 'status', key, check=False)
    run = ((response.get('data') or {}).get('run') or {}) if isinstance(response, dict) else {}
    return run.get('id'), run.get('state')


def verify_background_agents(rehearsal, update_logs):
    before_snapshot = json.loads((rehearsal.root/'records/before/snapshot.json').read_text())
    _, record = agent_record(before_snapshot, SUBAGENT_CHAT)
    before = (record.get('run'), record.get('state')) if record else None
    after = agent_run(rehearsal, before_snapshot, SUBAGENT_CHAT)
    return background_review(update_text(update_logs), queued.turn_log(rehearsal.root), before, after)


def strings(value):
    """Every string in a JSON response, as the lines of one text."""
    if isinstance(value, str):
        return value
    if isinstance(value, dict):
        return '\n'.join(strings(item) for item in value.values())
    if isinstance(value, list):
        return '\n'.join(strings(item) for item in value)
    return ''


def held_tui_running(snapshot_text):
    """Whether a terminal's screen is vi's: empty lines marked with a tilde."""
    return sum(line.startswith('~') for line in snapshot_text.splitlines()) >= 3
