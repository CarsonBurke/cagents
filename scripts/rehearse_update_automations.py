#!/usr/bin/python3
"""What the person's automations and steward queue must keep across an update.

`--automation-work` seeds, on OLD, an automation of the person's own: scheduled
once a day, turned on, running in the background, with a run that asks to run a
command and waits. After the update it must be the same automation, turned on
with the same prompt and schedule, and the same run must still take the
person's answer or have ended.

On NEW it then marks a branch for the steward queue, which no automation takes.
The mark must be there after the restart `--restart-after-update` adds, and once
NEW runs again after `--go-back`: with the store left as it was, that is; a
store converted for an older release has no place for it.
"""
import json
import time
import uuid

import rehearse_update_unfinished as unfinished

DEFINITION = 'automation.json'
NAME = 'Nightly review'
PROMPT = "Review the day's changes and run the tests."
MARKED = 'rehearsal/marked'
ENDED = ('succeeded', 'failed', 'cancelled', 'interrupted', 'skipped')


def definition(project):
    return {'name': NAME, 'prompt': PROMPT,
            'agent': {'provider': 'Claude', 'account': None,
                      'target': {'repository': project, 'directory': project, 'channel': None},
                      'surface': 'Chat', 'model': None, 'permission_mode': None, 'reasoning_effort': None},
            # A leap day: the schedule is on, and never falls due in a rehearsal.
            'schedule': {'pattern': {'cron': {'expression': '0 2 29 2 *'}}, 'timezone': 'UTC'},
            'session_mode': 'fresh', 'precheck': None, 'visibility': 'headless'}


def asked(rehearsal, *arguments):
    """The answer to an `automation` command, which must work."""
    return unfinished.data(rehearsal.cli('automation', *arguments)[1])


def run(rehearsal, firing):
    """The state of one run and the agent working on it."""
    _, response = rehearsal.cli('automation', 'run', firing, check=False)
    detail = unfinished.data(response).get('run') or {}
    state = (detail.get('run') or {}).get('state') or (detail.get('firing') or {}).get('state')
    return {'state': str(state or '').lower(), 'agent': (detail.get('agent') or {}).get('id')}


def listed(rehearsal):
    """The person's automation in full, if the serving version lists it."""
    _, response = rehearsal.cli('automation', 'list', check=False)
    row = next((row for row in unfinished.data(response).get('automations') or [] if row['name'] == NAME), None)
    if row is None:
        return None
    return unfinished.data(rehearsal.cli('automation', 'show', row['id'], check=False)[1]).get('automation')


def settings(automation):
    """What a person set."""
    return {'id': automation['id'], 'enabled': automation['enabled'], 'definition': automation['definition']}


def keeps(before, after):
    """Whether `after` holds all of `before`, whatever fields a version adds beside it."""
    if isinstance(before, dict):
        return isinstance(after, dict) and all(keeps(value, after.get(key)) for key, value in before.items())
    return before == after


def seed(rehearsal, project, *, timeout=60):
    """Create the automation and leave its run waiting; returns evidence and errors."""
    path = rehearsal.root/DEFINITION
    path.write_text(json.dumps(definition(project))+'\n')
    created = asked(rehearsal, 'create', '--definition', str(path))['automation']
    enabled = asked(rehearsal, 'enable', created['id'], '--revision', str(created['revision']), '--confirm')['automation']
    frames = rehearsal.root/unfinished.FRAMES
    frames.write_text(''.join(json.dumps(frame)+'\n' for frame in unfinished.CLAUDE_FRAMES))
    try:
        firing = asked(rehearsal, 'run-now', enabled['id'], '--execution-revision', str(enabled['execution_revision']),
                       '--request-id', str(uuid.uuid4()), '--confirm')['firing']['id']
        deadline = time.monotonic()+timeout
        while (now := run(rehearsal, firing))['state'] != 'waiting' and time.monotonic() < deadline:
            time.sleep(.5)
    finally:
        # Only this run asks: it took its frames as it began.
        frames.unlink(missing_ok=True)
    evidence = {'settings': settings(listed(rehearsal) or enabled), 'firing': firing, 'before': now}
    errors = [] if now['state'] == 'waiting' else [f'the automation\'s run is {now["state"] or "unknown"}, not waiting']
    return evidence, errors


def verify(rehearsal, seeded, *, timeout=90):
    """The automation as it was, and its run answered or over."""
    automation = listed(rehearsal)
    if automation is None:
        return {}, [f'the automation {NAME} is gone']
    evidence, errors = {'settings': settings(automation)}, []
    if not keeps(seeded['settings'], evidence['settings']):
        errors.append(f'the automation changed: {seeded["settings"]} became {evidence["settings"]}')
    # Its agent may still be reattaching.
    deadline = time.monotonic()+timeout
    while True:
        now = evidence['run'] = run(rehearsal, seeded['firing'])
        if now['state'] in ENDED:
            return evidence, errors
        waiting = unfinished.requests(rehearsal, now['agent']) if now['agent'] else None
        if waiting or time.monotonic() >= deadline:
            break
        time.sleep(1)
    if not waiting:
        return evidence, errors+[f'the automation\'s run is {now["state"] or "unknown"} but waits on nothing a person can answer']
    code, response = rehearsal.cli('agent', 'answer', now['agent'], waiting[0]['id'],
                                   unfinished.allowing(waiting[0]) or '', check=False)
    if code:
        return evidence, errors+[f'the automation\'s run took no answer: {json.dumps(response)[:300]}']
    deadline = time.monotonic()+timeout
    while (now := run(rehearsal, seeded['firing']))['state'] not in ENDED and time.monotonic() < deadline:
        time.sleep(1)
    evidence['answered'] = now
    if now['state'] != 'succeeded':
        errors.append(f'the automation\'s run took its answer but is {now["state"] or "unknown"}')
    return evidence, errors


def mark(rehearsal, project):
    """Mark a branch of PROJECT for the steward queue."""
    def git(*arguments):
        return rehearsal.call('env', 'git', '-C', project, '-c', 'user.name=Rehearsal',
                              '-c', 'user.email=rehearsal@example.invalid', *arguments)[1].strip()
    git('branch', MARKED, git('commit-tree', 'HEAD^{tree}', '-p', 'HEAD', '-m', 'Work to steward'))
    code, response = rehearsal.cli('work', 'steward', 'add', '--project', project, MARKED, check=False)
    if code or not marked(rehearsal):
        return [f'{MARKED} could not be marked for the steward queue: {json.dumps(response)[:300]}']
    return []


def marked(rehearsal):
    """What waits in the steward queue; nothing for a version without one."""
    _, response = rehearsal.cli('work', 'steward', check=False)
    return sorted(json.dumps({key: row.get(key) for key in ('id', 'item', 'mode', 'state')}, sort_keys=True)
                  for row in unfinished.data(response).get('items') or [])


def inventory(rehearsal):
    """What `--go-back` compares, by kind."""
    automation = listed(rehearsal)
    if automation is None:
        return {'automations': [], 'runs': [], 'steward queue': marked(rehearsal)}
    _, response = rehearsal.cli('automation', 'history', automation['id'], check=False)
    history = unfinished.data(response).get('history') or {}
    return {'automations': [automation['id']+(' on' if automation['enabled'] else ' off')],
            'runs': sorted(row['id'] for row in history.get('firings') or []),
            'steward queue': marked(rehearsal)}
