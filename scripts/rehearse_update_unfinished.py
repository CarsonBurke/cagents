#!/usr/bin/python3
"""What a person has half done when an update starts, and going back afterwards.

- `--unsent-text` types a different sentence into the seeded Claude chat in the
  main window and into the seeded Codex chat in the second one, and sends
  neither. Both must still be in their composers after the update, after the
  restart `--restart-after-update` adds, and after going back.
- `--held-approval` opens a Claude and a Codex chat whose turn asks to run a
  command and waits for the person. After the update each must either still
  wait, and carry on when it is answered, or say that it stopped.
- `--go-back converted` then returns to OLD, which the update kept installed,
  as docs/daemon.md describes: it closes the windows, stops NEW's daemon,
  converts the shared store with NEW's `daemon downgrade-store` and selects OLD
  with the installer. `--go-back unconverted` leaves the conversion out, as a
  person who only selects OLD does. Either then selects NEW again, as the next
  update would. The seeded agents, chats, channels, automations and unsent text
  must be there on OLD, where it can read the store, and on NEW after it.
"""
from contextlib import closing
import json
import re
import sqlite3
import time

import rehearse_update_queued as queued

EVIDENCE = 'unfinished.json'
# Plain words, so that OCR reads them the same in every window.
UNSENT = {'main': ('named-chat', 'Harbour lanterns before midnight'),
          'second': ('codex-chat', 'Orchard ladders after breakfast')}
# What an empty composer says, idle and while a turn runs.
COMPOSER = re.compile(r'\b(?:message|steer this turn)\b', re.IGNORECASE)
SIDEBAR = 260
FRAMES = 'home/.claude/fixture-frames.jsonl'
CLAUDE_AGENT, CLAUDE_PROMPT = 'claude-approval', 'Wait for an approval'
# rehearsal-codex.py's PERMISSION_PROMPT asks to run the tests and waits.
CODEX_AGENT, CODEX_PROMPT = 'codex-approval', 'Permission rehearsal: run the test suite'
CLAUDE_ANSWERED = 'The answer arrived and the tests pass'
CLAUDE_FRAMES = (
    {'type': 'assistant', 'uuid': 'approval-call-@TURN@', 'message': {
        'id': 'approval-call-@TURN@', 'role': 'assistant', 'content': [
            {'type': 'tool_use', 'id': 'approval-tool-@TURN@', 'name': 'Bash',
             'input': {'command': 'cargo test --workspace', 'description': 'Run the test suite'}}]}},
    {'type': 'control_request', 'request_id': 'approval-@TURN@', 'request': {
        'subtype': 'can_use_tool', 'tool_name': 'Bash', 'tool_use_id': 'approval-tool-@TURN@',
        'input': {'command': 'cargo test --workspace', 'description': 'Run the test suite'}}},
    {'_answered': True},
    {'type': 'user', 'uuid': 'approval-result-@TURN@', 'message': {'role': 'user', 'content': [
        {'type': 'tool_result', 'tool_use_id': 'approval-tool-@TURN@', 'content': '214 passed'}]}},
    {'type': 'assistant', 'uuid': 'approval-reply-@TURN@', 'message': {
        'id': 'approval-reply-@TURN@', 'role': 'assistant',
        'content': [{'type': 'text', 'text': CLAUDE_ANSWERED+'.'}]}},
    {'type': 'result', 'uuid': 'approval-end-@TURN@', 'subtype': 'success', 'is_error': False},
    {'_end': True},
)
ALLOWS = ('allow', 'accept', 'approve')


def data(response):
    return (response.get('data') or {}) if isinstance(response, dict) else {}


def store_schema(root):
    """The schema OLD's daemon keeps the shared store at. `daemon store-schema`
    answers only while no daemon runs."""
    path = root/'home/.local/share/cagents/workspace-model.sqlite3'
    with closing(sqlite3.connect(path.as_uri()+'?mode=ro', uri=True, timeout=5)) as store:
        return store.execute('PRAGMA user_version').fetchone()[0]


def requests(rehearsal, agent):
    """The requests AGENT waits on, or None when they can't be read."""
    code, listed = rehearsal.cli('agent', 'requests', agent, check=False)
    rows = data(listed).get('requests')
    return rows if not code and isinstance(rows, list) else None


def state(rehearsal, agent):
    _, status = rehearsal.cli('agent', 'status', agent, check=False)
    run = data(status).get('run') or {}
    return {'state': str(run.get('state') or '').lower(), 'run': run.get('id'), 'result': run.get('result')}


def allowing(request):
    """The action that lets the request go ahead."""
    actions = [action.get('id') for action in request.get('actions') or []]
    return next((action for word in ALLOWS for action in actions if action and action.startswith(word)), None)


def seed_approvals(rehearsal, spawn, alpha, *, codex=True, timeout=60):
    """Open the chats that wait for an approval; returns the evidence and errors."""
    held, errors = [], []
    for name, provider, prompt in ((CLAUDE_AGENT, 'claude', CLAUDE_PROMPT), (CODEX_AGENT, 'codex', CODEX_PROMPT)):
        if provider == 'codex' and not codex:
            continue
        frames = rehearsal.root/FRAMES
        if provider == 'claude':
            frames.write_text(''.join(json.dumps(frame)+'\n' for frame in CLAUDE_FRAMES))
        try:
            channel = spawn(name+'-channel', ['channel', 'spawn', '--repository', alpha, '--title', f'{provider.title()} approval'])
            channel_id = (data(channel['response']).get('channel') or {}).get('id')
            chat = spawn(name, ['agent', 'spawn', '--provider', provider, '--surface', 'chat', '--name', name,
                                *(['--channel', channel_id] if channel_id else []), prompt], 'alpha')
            agent = (data(chat['response']).get('agent') or {}).get('id')
            waiting = None
            deadline = time.monotonic()+timeout
            while agent and not waiting and time.monotonic() < deadline:
                waiting = requests(rehearsal, agent)
                if not waiting:
                    time.sleep(.5)
        finally:
            # Only this chat's turn asks: it took its frames as it began.
            if provider == 'claude':
                frames.unlink(missing_ok=True)
        held.append({'name': name, 'agent': agent, 'requests': waiting, **(state(rehearsal, agent) if agent else {})})
        if not waiting:
            errors.append(f'{name} did not ask for an approval within {timeout} s')
    return held, errors


def read(root):
    try:
        return json.loads((root/EVIDENCE).read_text())
    except FileNotFoundError:
        return {}


def write(root, evidence):
    (root/EVIDENCE).write_text(json.dumps(evidence, indent=2, sort_keys=True)+'\n')


def verify_approvals(rehearsal, *, answer=True, timeout=90):
    """What became of each held approval, answering those still waiting.

    One that still waits must carry on when answered. One that no longer does
    must have ended its run, which its chat then says: a run that still reads
    as waiting for an answer nobody can give is a loss.
    """
    evidence, errors = [], []
    for before in read(rehearsal.root).get('held') or []:
        name, agent = before['name'], before['agent']
        deadline = time.monotonic()+timeout
        while True:
            waiting, now = requests(rehearsal, agent), state(rehearsal, agent)
            if waiting or now['state'] in ('succeeded', 'failed', 'cancelled', 'interrupted') or time.monotonic() >= deadline:
                break
            time.sleep(1)
        row = {'name': name, 'agent': agent, 'requests': waiting, 'after': now, 'answered': None}
        evidence.append(row)
        if not waiting:
            if now['state'] not in ('succeeded', 'failed', 'cancelled', 'interrupted'):
                errors.append(f'{name} reads as {now["state"] or "unknown"} but waits on nothing a person can answer')
            continue
        if not answer:
            continue
        action = allowing(waiting[0])
        code, response = rehearsal.cli('agent', 'answer', agent, waiting[0]['id'], action or '', check=False)
        row['answered'] = {'action': action, 'exit': code, 'response': response}
        if code:
            errors.append(f'{name} still waits, but its answer was refused: {json.dumps(response)[:300]}')
            continue
        deadline = time.monotonic()+timeout
        while True:
            row['after'] = state(rehearsal, agent)
            if row['after']['state'] == 'succeeded' or time.monotonic() >= deadline:
                break
            time.sleep(1)
        if row['after']['state'] != 'succeeded':
            errors.append(f'{name} took its answer but did not carry on: its run is {row["after"]["state"]}')
    return evidence, errors


def card(rehearsal, item_state):
    """The seeded chat's card, channel and the channel's title."""
    items = json.loads((rehearsal.root/'seeds.json').read_text())['items']
    agent = next(item for item in items if item['state'] == item_state)['response']['data']['agent']
    channel = agent['placement']['Channel']
    _, listed = rehearsal.cli('channel', 'list')
    title = next(row['title'] for row in listed['data']['channels'] if row['id'] == channel)
    return agent['id'], channel, title


def show_chat(rehearsal, slot, item_state):
    window = rehearsal.mapped()[slot]
    card_id, channel, title = card(rehearsal, item_state)
    if not rehearsal.focus_seeded_card(slot, window, title, card_id, channel):
        raise RuntimeError(f'{slot} did not focus the seeded {item_state} to look for its unsent text')
    return window


def words(observation):
    return ' '.join(run.get('text', '') for run in (observation or {}).get('runs', ()))


def painted(rehearsal, window, phrase, visible, timeout=20):
    deadline = time.monotonic()+timeout
    while True:
        # Away from the composer, whose tooltips cover its text.
        rehearsal.call('drive', 'hover', '620,450', '--settle', '0', timeout=30, check=False)
        # OCR misreads the letter beside the text cursor, which a reopened
        # window leaves at either end: put it before the first, so that the
        # last word, the likeliest one lost, always has to be there.
        rehearsal.call('drive', 'key', 'Home', timeout=30, check=False)
        observation = rehearsal.observe_window(window)
        found = observation is not None and visible(words(observation), phrase.split(' ', 1)[1])
        if found or time.monotonic() >= deadline:
            return found, observation


def type_unsent(rehearsal, visible, *, codex=True):
    """Type into each window's chat and send nothing."""
    typed = []
    for slot, (item_state, text) in UNSENT.items():
        if item_state == 'codex-chat' and not codex:
            continue
        window = show_chat(rehearsal, slot, item_state)
        deadline = time.monotonic()+20
        while True:
            observation = rehearsal.observe_window(window)
            composers = [run for run in (observation or {}).get('runs', ()) if run.get('x', 0) > SIDEBAR
                         and COMPOSER.search(run.get('text', ''))]
            if composers:
                break
            if time.monotonic() >= deadline:
                raise RuntimeError(f'the {slot} window shows no composer to leave text in')
            time.sleep(.2)
        # The composer is the lowest: a conversation above it can hold the same words.
        composer = max(composers, key=lambda run: run.get('y', 0))
        rehearsal.call('drive', 'click', '--stale-ok', composer['ref'], timeout=30)
        rehearsal.call('drive', 'type', text, timeout=30)
        found, observation = painted(rehearsal, window, text, visible)
        if observation is not None:
            rehearsal.save_observed_shot(f'unsent-{slot}-before', observation)
        if not found:
            raise RuntimeError(f'the text typed in the {slot} window was not painted')
        typed.append({'slot': slot, 'chat': item_state, 'text': text})
    return typed


def verify_unsent(rehearsal, visible, label):
    evidence, errors = [], []
    for row in read(rehearsal.root).get('unsent') or []:
        window = show_chat(rehearsal, row['slot'], row['chat'])
        found, observation = painted(rehearsal, window, row['text'], visible)
        if observation is not None:
            rehearsal.save_observed_shot(f'unsent-{row["slot"]}-{label}', observation)
        # Never sent on the person's behalf, either.
        sent = bool(queued.starts(queued.turn_log(rehearsal.root), row['text']))
        evidence.append({**row, 'kept': found, 'sent': sent})
        if sent:
            errors.append(f'the unsent text in the {row["slot"]} window was sent ({label})')
        elif not found:
            errors.append(f'the unsent text in the {row["slot"]} window is not in its composer ({label}); '
                          f'see shots/unsent-{row["slot"]}-{label}.webp')
    return evidence, errors


def inventory(rehearsal):
    """The channels with a title and the open seeded agents, by name.

    A window makes an untitled channel for a terminal without one, and removes
    it again with the terminal."""
    code, channels = rehearsal.cli('channel', 'list', check=False)
    titles = sorted(row['title'] for row in data(channels).get('channels') or [] if row['title'])
    found = {'exit': code, 'channels': titles,
             'agents': sorted(agent.get('name') or agent['id'] for agent in rehearsal.listed_agents(start=True))}
    if seeded := read(rehearsal.root).get('automation'):
        import rehearse_update_automations as automations
        found.update(automations.inventory(rehearsal, seeded))
    return found


def missing(before, after, *, without=()):
    """What `after` lacks of `before`, in words, leaving out the kinds in WITHOUT."""
    lost = []
    for kind in before:
        if kind == 'exit' or kind in without:
            continue
        gone = [name for name in before[kind] if name not in after[kind]]
        if gone:
            lost.append(f'{kind} missing: '+', '.join(gone))
    return lost


def select(rehearsal, args, version):
    """Serve VERSION, installed already, once nothing runs."""
    code, output = rehearsal.call('install', args.new_dir, args.new_version, args.new_installer,
                                  '--select', version, '--stage-only', timeout=180, check=False)
    if code:
        rehearsal.errors.append(f'going back: the installer refused to select {version} (exit {code})')
    return {'exit': code, 'output': output[-3000:]}


def go_back(rehearsal, args, visible):
    """Run OLD again, and NEW after it."""
    saved = read(rehearsal.root)
    evidence = saved['go_back'] = {'how': args.go_back, 'schema': saved.get('old_schema')}
    before = evidence['before'] = inventory(rehearsal)
    if empty := [kind for kind, names in before.items() if kind != 'exit' and not names]:
        rehearsal.errors.append(f'going back: nothing to compare, NEW lists no {" or ".join(empty)}')
    slots = ['main', 'second']
    rehearsal.close_everything(slots)
    try:
        if args.go_back == 'converted':
            _, evidence['converted'] = rehearsal.cli('--no-start', 'daemon', 'downgrade-store', str(saved['old_schema']))
        evidence['select_old'] = select(rehearsal, args, args.old_version)
        if evidence['select_old']['exit']:
            return
        rehearsal.open_windows(slots)
        rehearsal.wait_windows(slots, version=args.old_version)
        time.sleep(5)
        _, evidence['serving'] = rehearsal.cli('--no-start', 'daemon', 'status', check=False)
        evidence['on_old'] = inventory(rehearsal)
        for slot, window in rehearsal.mapped().items():
            observation = rehearsal.observe_window(window)
            if observation is not None:
                evidence[f'shown_{slot}'] = words(observation)[:3000]
                rehearsal.save_observed_shot(f'went-back-{slot}', observation)
        # A store converted to a schema before 71 has no place for the queue.
        dropped = ('steward queue',) if args.go_back == 'converted' and saved['old_schema'] < 71 else ()
        if args.go_back == 'converted':
            if data(evidence['serving']).get('daemon_version') != args.old_version:
                rehearsal.errors.append(f'going back: OLD {args.old_version} is not serving')
            rehearsal.errors += [f'after going back (converted), {lost}'
                                 for lost in missing(before, evidence['on_old'], without=dropped)]
            if saved.get('unsent'):
                evidence['unsent'], errors = verify_unsent(rehearsal, visible, 'went-back')
                rehearsal.errors += errors
        rehearsal.close_everything(slots)
        evidence['select_new'] = select(rehearsal, args, args.new_version)
        if evidence['select_new']['exit']:
            return
        rehearsal.open_windows(slots)
        rehearsal.wait_windows(slots, version=args.new_version)
        time.sleep(5)
        evidence['forward_again'] = inventory(rehearsal)
        rehearsal.errors += [f'after going back ({args.go_back}) and updating again, {lost}'
                             for lost in missing(before, evidence['forward_again'], without=dropped)]
        if saved.get('unsent'):
            evidence['unsent_forward_again'], errors = verify_unsent(rehearsal, visible, 'forward-again')
            rehearsal.errors += errors
    finally:
        write(rehearsal.root, saved)
