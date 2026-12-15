#!/usr/bin/python3
"""The Permission reviewer's move from its own feature to a built-in automation.

Published 0.2.9 through 0.2.12 ran the Permission reviewer as a feature of its
own: its own store file, daemon request and `cagents permission-reviewer`
command. Its successor is a built-in automation (#7964). The first time the
newer daemon starts, it carries over a reviewer that was on, with its reuse
time, decisions and per-session opt-outs, and closes the agents the reviewer
kept open, while the update is still adopting the carried chats.

`--permission-reviewer` sets that up through OLD's own command: it sets a
reuse time other than the default, turns the reviewer on and opens a Codex
chat whose turn asks to run the tests. The reviewer agent approves that
request. The seed then turns the reviewer off for that chat. After the update,
NEW must have the built-in Permission reviewer, on, with that reuse time, every
decision and opt-out, and every agent the reviewer kept open closed. The
comparison accepts the closing of those agents, their conversations and their
channel, and nothing else.
"""
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import time

EVIDENCE = 'permission-reviewer.json'
# PERMISSION_REVIEWER_ID and PERMISSION_REVIEWER in src/automations/builtin.rs:
# the built-in keeps the reviewer's old automation ID.
AUTOMATION = '7065726d-6973-7369-6f6e-726576696577'
BUILTIN = 'permission-reviewer'
# Not the default 30, so that the built-in's reuse time shows it was carried over.
REUSE_MINUTES = 45
CHANNEL = 'Permission rehearsal'
AGENT = 'codex-reviewed'
# rehearsal-codex.py's PERMISSION_PROMPT: the turn asks to run the tests and
# waits for the approval, which the reviewer gives.
PROMPT = 'Permission rehearsal: run the test suite'
LEGACY_STORE = 'home/.local/share/cagents/permission-review.sqlite3'
MODEL_STORE = 'home/.local/share/cagents/workspace-model.sqlite3'


def data(response):
    """A `--json` reply's data, or None when the command refused."""
    if not isinstance(response, dict) or response.get('ok') is False:
        return None
    return response.get('data')


def chat_session(agent):
    session = (agent or {}).get('session')
    chat = session.get('Chat') if isinstance(session, dict) else None
    return chat.get('id') if isinstance(chat, dict) else None


def reviewer_sessions(rehearsal, *args):
    """The live conversations of agents, by agent, from `sessions --all`, or
    None when it can't be read. The person can't read an automation's agent
    with `agent status` ("This caller does not own the agent"), but every
    conversation is listed, its agent's beside it."""
    _, listing = rehearsal.cli(*args, 'sessions', '--all', check=False)
    rows = (data(listing) or {}).get('sessions')
    if not isinstance(rows, list):
        return None
    return {row['agent']: row for row in rows if isinstance(row, dict) and row.get('agent')
            and str(row.get('state') or '').lower() != 'exited'}


def read_only(path):
    """A read-only connection that sees the live WAL (records.stores)."""
    return closing(sqlite3.connect(Path(path).as_uri() + '?mode=ro', uri=True, timeout=5))


def legacy_store(root):
    """The agents and opt-outs OLD's reviewer kept in its own file, as NEW reads them
    (read_legacy_from in crates/cagents-host/src/host/automations/builtins.rs)."""
    with read_only(root/LEGACY_STORE) as db:
        row = db.execute('SELECT record FROM config WHERE key = 0').fetchone()
        config = json.loads(row[0]) if row else {}
        opt_outs = sorted(session for session, in db.execute('SELECT session FROM opt_outs'))
    agents = [(config.get('reviewer') or {}).get('agent'), *(config.get('retiring') or [])]
    return {'config': config, 'agents': [agent for agent in agents if isinstance(agent, str)],
            'opt_outs': opt_outs}


def carried_opt_outs(root):
    with read_only(root/MODEL_STORE) as db:
        return sorted(session for session, in db.execute('SELECT session FROM automation_prompt_opt_outs'))


def seed(rehearsal, spawn, alpha, *, timeout=120):
    """Turn OLD's reviewer on and have it decide a prompt; returns the evidence
    saved in EVIDENCE, whose `errors` say what could not be set up."""
    errors = []
    evidence = {'errors': errors}
    for name, argv in (('permission-reviewer-configure',
                        ['permission-reviewer', 'configure', '--provider', 'codex',
                         '--reuse-minutes', str(REUSE_MINUTES)]),
                       ('permission-reviewer-enable', ['permission-reviewer', 'enable'])):
        if spawn(name, argv)['exit']:
            errors.append(f'{name}: OLD refused `cagents {" ".join(argv)}`')
            return evidence
    # It answers only prompts that arrive after it first looks, which it does
    # as soon as it is turned on.
    time.sleep(2)
    placed = spawn('permission-reviewer-channel', ['channel', 'spawn', '--repository', alpha, '--title', CHANNEL])
    channel_id = ((data(placed['response']) or {}).get('channel') or {}).get('id')
    chat = spawn('permission-reviewer-chat', ['agent', 'spawn', '--provider', 'codex', '--surface', 'chat',
                                              '--name', AGENT, *(['--channel', channel_id] if channel_id else []),
                                              PROMPT], 'alpha')
    agent_id = ((data(chat['response']) or {}).get('agent') or {}).get('id')
    evidence['reviewed'] = {'agent': agent_id, 'channel': channel_id}
    if not agent_id or not channel_id:
        errors.append(f'{AGENT}: the chat whose prompt the Permission reviewer answers did not open')
        return evidence
    session = decision = state = None
    deadline = time.monotonic()+timeout
    while time.monotonic() < deadline:
        _, status = rehearsal.cli('agent', 'status', agent_id, check=False)
        status = data(status) or {}
        session = chat_session(status.get('agent'))
        state = str((status.get('run') or {}).get('state') or '').lower()
        if session:
            _, history = rehearsal.cli('permission-reviewer', 'history', '--session', session, check=False)
            decisions = data(history)
            decision = next((row for row in decisions or [] if isinstance(row, dict)
                             and row.get('session') == session and row.get('outcome') == 'Approved'), None)
            if decision and state == 'succeeded':
                break
        time.sleep(1)
    evidence['reviewed'].update(session=session, state=state)
    evidence['decision'] = decision
    if not decision or state != 'succeeded':
        errors.append(f'the Permission reviewer did not approve {AGENT}\'s request to run the tests within '
                      f'{timeout} s (its run is {state or "unknown"}); see logs/codex-provider.jsonl')
        return evidence
    # Off for that chat from now on: the opt-out the built-in must keep.
    if spawn('permission-reviewer-session-off', ['permission-reviewer', 'session', session, 'off'])['exit']:
        errors.append('OLD refused to turn the Permission reviewer off for one session')
        return evidence
    _, status = rehearsal.cli('permission-reviewer', 'status', check=False)
    status = data(status) or {}
    evidence['status'] = status
    if (status.get('enabled') is not True or status.get('ttl_ms') != REUSE_MINUTES*60_000
            or session not in (status.get('disabled_sessions') or [])
            or decision['id'] not in {row.get('id') for row in status.get('recent') or []}):
        errors.append('OLD\'s `permission-reviewer status` does not show it on, with a reuse time of '
                      f'{REUSE_MINUTES} min, off for {AGENT} and with its decision')
    try:
        legacy = legacy_store(rehearsal.root)
    except (OSError, sqlite3.Error, ValueError) as error:
        errors.append(f'cannot read OLD\'s Permission reviewer store: {error}')
        return evidence
    evidence['opt_outs'] = legacy['opt_outs']
    if not legacy['opt_outs']:
        errors.append('OLD\'s Permission reviewer store keeps no per-session opt-out')
    live = reviewer_sessions(rehearsal) or {}
    reviewers = [{'agent': agent, 'open': agent in live, 'session': (live.get(agent) or {}).get('id'),
                  'channel': (live.get(agent) or {}).get('channel')} for agent in legacy['agents']]
    evidence['reviewers'] = reviewers
    # The update must meet a reviewer agent still open for it to close.
    if not any(reviewer['open'] for reviewer in reviewers):
        errors.append('the Permission reviewer keeps no open reviewer agent for the update to meet: '
                      + json.dumps(reviewers, sort_keys=True))
    return evidence


def verify(rehearsal, *, timeout=90):
    """NEW's built-in carries the reviewer over and closed its agents; returns
    (evidence, errors)."""
    saved = json.loads((rehearsal.root/EVIDENCE).read_text())
    errors = []
    reviewers = [row['agent'] for row in saved.get('reviewers') or []]
    automation, closed = None, {}
    deadline = time.monotonic()+timeout
    while True:
        _, shown = rehearsal.cli('--no-start', 'automation', 'show', AUTOMATION, check=False)
        automation = (data(shown) or {}).get('automation')
        live = reviewer_sessions(rehearsal, '--no-start')
        closed = {agent: None if live is None else agent not in live for agent in reviewers}
        if (automation and automation.get('enabled') and all(closed.values())) or time.monotonic() >= deadline:
            break
        time.sleep(1)
    definition = (automation or {}).get('definition') or {}
    builtin = definition.get('builtin') or {}
    if not automation or builtin.get('key') != BUILTIN:
        errors.append(f'NEW has no built-in Permission reviewer automation {AUTOMATION} after the update')
    else:
        if automation.get('enabled') is not True:
            errors.append('the built-in Permission reviewer is off on NEW, though the Permission reviewer '
                          'was on before the update')
        if definition.get('reuse_minutes') != REUSE_MINUTES:
            errors.append(f'the built-in Permission reviewer reuses a conversation for '
                          f'{definition.get("reuse_minutes")} min, not the {REUSE_MINUTES} min set before the update')
    still_open = sorted(agent for agent, value in closed.items() if value is False)
    if still_open:
        errors.append('the Permission reviewer agents from before the update are still open on NEW: '
                      + ', '.join(still_open))
    if None in closed.values():
        errors.append('NEW\'s `sessions --all` could not be read to check the Permission reviewer agents were closed')
    _, listed = rehearsal.cli('--no-start', 'automation', 'decisions', '--automation', AUTOMATION,
                              '--limit', '200', check=False)
    decisions = (data(listed) or {}).get('decisions') or []
    expected = (saved.get('decision') or {}).get('id')
    if expected not in {row.get('id') for row in decisions if isinstance(row, dict)}:
        errors.append(f'the Permission reviewer\'s decision {expected} is not among the built-in\'s decisions on NEW')
    try:
        opt_outs = carried_opt_outs(rehearsal.root)
    except (OSError, sqlite3.Error) as error:
        opt_outs = None
        errors.append(f'cannot read NEW\'s per-session opt-outs: {error}')
    missing = sorted(set(saved.get('opt_outs') or []) - set(opt_outs or []))
    if opt_outs is not None and missing:
        errors.append('the Permission reviewer\'s per-session opt-outs did not carry over to NEW: '
                      + ', '.join(missing))
    evidence = {'automation': automation, 'reviewers_closed': closed, 'decisions': decisions,
                'opt_outs': opt_outs}
    return evidence, errors
