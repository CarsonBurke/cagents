#!/usr/bin/python3
"""Work queued behind a running agent turn, and what an update does to it.

The seed queues numbered prompts, and one mailbox message after the first,
behind the named chat agent's running turn (`--queue-behind`). A rehearsal
can also send one prompt while a confirmed update drains
(`--send-while-draining`). Once the update has run, `verify` waits for those
runs and reads the Claude fake's own records: its turn log
(fixture-turns.jsonl) and its transcripts. Each item must start exactly
once, in the order it was sent, and none may start after the update was
confirmed until the old daemon is gone: the rehearsal records who holds the
daemon lock, because a Claude provider its retained actor carries across the
update keeps the old daemon's holder above it.
The provider transcripts saved before the update must be unchanged prefixes
of the ones after it.
"""
import hashlib
import json
from pathlib import Path
import re
import time
import uuid

AGENT = 'chat-alpha'
WORK = 'queued-work.json'
TURNS = 'home/.claude/fixture-turns.jsonl'
TURN_SECONDS = 'home/.claude/fixture-turn-seconds'
# The most prompts and messages the daemon holds behind one run.
MAX_QUEUED = 64
# The daemon's refusal once an update saves windows and installs: it then
# accepts no new work, and says to send again afterwards.
FENCED = 'An update is in progress'
# The update's own work between a drained turn's end and closing windows:
# checking the drain, saving the census and preparing the windows.
DRAIN_SLACK_SECONDS = 15
# Phrases a transcript of the update must not hold about this work. The
# update's own reassurance, such as "nothing was lost", is not a loss.
LOST = re.compile(r'\blost\b|\bNot sent\b|UNVERIFIED_BEHIND', re.IGNORECASE)
REASSURED = re.compile(r'\b(?:nothing|no work|none of it)\s+(?:is|was|were|has been)\s+lost\b', re.IGNORECASE)


def reports_loss(line):
    return bool(LOST.search(REASSURED.sub('', line)))
DAEMON = re.compile(r'/versions/([^/]+)/bin/cagentsd$')


def token(kind, index, nonce):
    return f'REHEARSAL-{kind.upper()}-{index}-{nonce}'


def queue_order(prompts):
    """The items queued behind the running turn, in the order they are sent:
    the first prompt, the message, then the remaining prompts."""
    order = [('prompt', 1)] if prompts else []
    order.append(('message', 1))
    order += [('prompt', index) for index in range(2, prompts+1)]
    return order


def run_id(response):
    """The run an `agent send` or a `send` to an agent was accepted as, if any."""
    data = response.get('data') if isinstance(response, dict) else None
    if not isinstance(data, dict):
        return None
    run = data.get('run')
    if isinstance(run, dict):
        return run.get('id')
    handoff = data.get('agent')
    if isinstance(handoff, dict) and len(handoff) == 1:
        body = next(iter(handoff.values()))
        if isinstance(body, dict) and isinstance(body.get('run'), str):
            return body['run']
    return None


def start_of(response):
    """How the daemon said it would start the item: Queued, Sent, Waiting or Held."""
    data = response.get('data') if isinstance(response, dict) else None
    if not isinstance(data, dict):
        return None
    if isinstance(data.get('start'), (dict, str)):
        return data['start']
    return data.get('agent')


def write_work(root, work):
    path = Path(root)/WORK
    temporary = path.with_suffix('.tmp')
    temporary.write_text(json.dumps(work, indent=2, sort_keys=True)+'\n')
    temporary.replace(path)


def read_work(root):
    return json.loads((Path(root)/WORK).read_text())


def send_item(rehearsal, work, kind, index, *, held=False, timeout=90):
    text = token(kind if not held else 'held', index, work['nonce'])
    words = (f'Queued prompt {index}: {text}' if kind == 'prompt'
             else f'Queued message {index}: {text}')
    command = ('agent', 'send', work['agent'], words) if kind == 'prompt' else ('send', work['agent'], words)
    # During the handover no CLI may start a daemon of its own.
    prefix = ('--no-start',) if held else ()
    sent = time.time()
    code, response = rehearsal.cli(*prefix, *command, check=False, timeout=timeout)
    item = {'kind': 'held' if held else kind, 'index': index, 'token': text, 'sent_at': sent,
            'exit': code, 'response': response, 'run': run_id(response), 'start': start_of(response)}
    work['items'].append(item)
    write_work(rehearsal.root, work)
    if code and held and FENCED in json.dumps(response):
        # Not a loss: the sender is told to send it again. But the drain
        # this case measures was over before the prompt was sent.
        rehearsal.errors.append(f'queued work: case-invalid: {text} was sent after the update stopped accepting '
                                'work, so nothing held it; give the update a turn to wait for, such as '
                                '--codex-pause 60')
    elif code:
        rehearsal.errors.append(f'queued work: `{" ".join(command[:2])}` for {text} exited {code}')
    elif not item['run']:
        rehearsal.errors.append(f'queued work: {text} was accepted without a run to wait for, so its outcome '
                                f'is unchecked: {json.dumps(response)[:300]}')
    return item


def queue_behind(rehearsal, prompts, agent=AGENT, *, turn_seconds=None):
    """Queue PROMPTS prompts and one message behind AGENT's running turn,
    recording how long each of its turns lasts (`--turn-seconds`)."""
    record = None
    for _ in range(100):
        listed = [row for row in rehearsal.listed_agents(start=True) if row.get('name') == agent]
        if listed and listed[0]['state'] in ('running', 'accepted', 'waiting'):
            record = rehearsal.agent_record(listed[0]['id'], start=True, check=False)
            break
        time.sleep(.1)
    work = {'agent': agent, 'nonce': uuid.uuid4().hex[:12], 'items': [], 'turn_seconds': turn_seconds,
            'agent_id': record['agent']['id'] if record else None,
            'original_run': record['run'] if record else None,
            'original_state': record['state'] if record else None}
    write_work(rehearsal.root, work)
    if record is None:
        rehearsal.errors.append(f'queued work: {agent} had no running turn to queue behind')
        return work
    for kind, index in queue_order(prompts):
        send_item(rehearsal, work, kind, index)
    # Which of them the provider has taken so far; with turns that end by
    # themselves some may already have started.
    time.sleep(2)
    work['started_while_seeding'] = sorted(
        item['token'] for item in work['items'] if starts(turn_log(rehearsal.root), item['token']))
    write_work(rehearsal.root, work)
    return work


# How long the prompt sent during the drain may take; the rehearsal waits a
# little longer for it before it reads the record.
HELD_SEND_SECONDS = 45


def send_while_draining(rehearsal):
    """Send one prompt once the update holds new turns; it must wait for NEW."""
    try:
        work = read_work(rehearsal.root)
        if any(item['kind'] == 'held' for item in work['items']):
            return
        send_item(rehearsal, work, 'prompt', 1, held=True, timeout=HELD_SEND_SECONDS)
    except Exception as error:  # the thread's failure must reach the report
        rehearsal.errors.append(f'queued work: sending the prompt during the drain failed: {error!r}')


def read_jsonl(path):
    """The JSON lines of PATH, skipping a line still being written; [] if absent."""
    if not Path(path).exists():
        return []
    rows = []
    for line in Path(path).read_text().splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            continue
    return rows


def turn_log(root):
    return read_jsonl(Path(root)/TURNS)


def starts(turns, text):
    return [row for row in turns if row.get('event') == 'started'
            and any(text in prompt for prompt in row.get('prompts', []))]


def daemon_version(row):
    """The version of the cagentsd above the provider that logged ROW, if any.

    That is the daemon that started the provider. A Claude provider its
    retained actor carries across the update keeps the old daemon's holder
    above it while NEW serves it, so this alone cannot say which daemon sent
    a later turn: see `old_daemon_last_seen`.
    """
    for ancestor in row.get('ancestors', []):
        match = DAEMON.search(str(ancestor.get('executable', '')))
        if match:
            return match[1]
    return None


def executable_version(executable):
    match = DAEMON.search(str(executable or ''))
    return match[1] if match else None


def handover(owners, new_version):
    """(OLD last seen, NEW first seen) holding the daemon lock.

    OWNERS is the rehearsal's record of the lock's holder: a list of
    {pid, executable, first_seen, last_seen}, with pid None while no daemon
    held it. Either time is None when that daemon was never seen; NEW's
    counts only after OLD's last sighting.
    """
    # A holder whose executable could not be read is neither: it must not
    # stretch OLD's tenure over NEW's.
    old = [row['last_seen'] for row in owners or ()
           if row.get('pid') is not None and executable_version(row.get('executable')) not in (None, new_version)]
    old_seen = max(old) if old else None
    new = [row['first_seen'] for row in owners or ()
           if row.get('pid') is not None and executable_version(row.get('executable')) == new_version
           and (old_seen is None or row['first_seen'] > old_seen)]
    return old_seen, (min(new) if new else None)


def prompt_text(record):
    content = (record.get('message') or {}).get('content')
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        return ''.join(block.get('text', '') for block in content if isinstance(block, dict))
    return ''


def transcript_counts(root, tokens):
    """How many prompts in every Claude transcript hold each token."""
    counts = dict.fromkeys(tokens, 0)
    for path in sorted((Path(root)/'home/.claude/projects').glob('*/*.jsonl')):
        for line in path.read_text(errors='replace').splitlines():
            try:
                record = json.loads(line)
            except ValueError:
                continue
            if not isinstance(record, dict) or record.get('type') != 'user':
                continue
            text = prompt_text(record)
            for value in tokens:
                if value in text:
                    counts[value] += 1
    return counts


def phase_times(phases):
    """When the update was confirmed and when it began closing windows.

    A job is past confirmation from WaitingForIdle on; one approved in
    advance (`--yes`) never shows AwaitingConfirmation at all. Confirmation
    counts only after the job was seen before it, so a status left by an
    earlier job does not stand for this one's.
    """
    confirmed = closing = None
    began = False
    for row in phases:
        began = began or row['phase'] in ('absent', 'Starting', 'Downloading', 'Verifying', 'AwaitingConfirmation')
        if began and confirmed is None and row['phase'] in ('WaitingForIdle', 'ClosingWindows', 'Installing', 'Complete'):
            confirmed = row['time']
        if confirmed is not None and closing is None and row['phase'] in ('ClosingWindows', 'Installing', 'Complete'):
            closing = row['time']
    return confirmed, closing


def codex_turns(events):
    """The parent Codex turns in the fixture's provider log: {turn: (started, completed)}."""
    found = {}
    for event in events or ():
        if event.get('event') != 'notification' or not event.get('parent') or not event.get('turn_id'):
            continue
        started, completed = found.get(event['turn_id'], (None, None))
        if event.get('method') == 'turn/started':
            started = event['time'] if started is None else started
        elif event.get('method') == 'turn/completed':
            completed = event['time'] if completed is None else completed
        found[event['turn_id']] = (started, completed)
    return found


def assess(work, turns, counts, phases, *, new_version, turn_seconds=None, wait_for_idle=False, outcomes=None,
           owners=None, codex_events=None, original_outcome=None):
    """Measure what became of the queued work. Returns (result, errors).

    An item started after confirmation must have started once NEW held the
    daemon lock that OLD released (OWNERS, see `handover`), or, with no
    record of the lock, under a provider NEW started. With
    --wait-for-idle the drain may last until the Codex turns running at
    confirmation (CODEX_EVENTS, the fixture's provider log) ended, plus the
    update's own work: it waits for the conversations it replaces, and
    carries the Claude chats with their turns running.
    """
    errors = []
    confirmed, closing = phase_times(phases)
    old_seen, new_seen = handover(owners, new_version)
    if owners and old_seen is None:
        errors.append('queued work: the old daemon was never seen holding the daemon lock')
    if owners and new_seen is None:
        errors.append(f'queued work: NEW {new_version} was never seen holding the daemon lock after OLD')
    result = {'confirmed_at': confirmed, 'closing_windows_at': closing, 'old_daemon_last_seen': old_seen,
              'new_daemon_first_seen': new_seen,
              'drain_seconds': None if confirmed is None or closing is None else round(closing-confirmed, 3),
              'items': []}
    if confirmed is None:
        errors.append('queued work: the update was never seen to be confirmed')
    order = []
    for item in work['items']:
        found = starts(turns, item['token'])
        row = {'kind': item['kind'], 'token': item['token'], 'run': item.get('run'),
               'starts': len(found), 'transcript_prompts': counts.get(item['token'], 0),
               'outcome': (outcomes or {}).get(item.get('run'))}
        if len(found) == 1:
            start = found[0]
            row.update(started_at=start['time'], provider_pid=start['pid'], daemon=daemon_version(start),
                       before_confirmation=confirmed is not None and start['time'] < confirmed)
            if owners:
                # Between the two sightings, at most one poll apart, nobody
                # is known to have served it.
                row['served_by'] = ('OLD' if old_seen is None or start['time'] <= old_seen
                                    else 'NEW' if new_seen is not None and start['time'] >= new_seen
                                    else 'handover')
            else:
                row['served_by'] = 'NEW' if row['daemon'] == new_version else row['daemon']
            # A provider NEW did not start, carried across the update.
            row['carried'] = row['daemon'] is not None and row['daemon'] != new_version
            # Prompts one turn took together keep the order the turn read them in.
            position = next((index, prompt.index(item['token'])) for index, prompt in enumerate(start['prompts'])
                            if item['token'] in prompt)
            order.append((start['time'], position, item['token']))
            if not row['before_confirmation'] and row['served_by'] != 'NEW':
                where = ({'OLD': 'while the old daemon still held the daemon lock',
                          'handover': 'while no daemon was seen holding the daemon lock'}.get(row['served_by'])
                         if owners else f'on {row["daemon"] or "an unidentified daemon"}')
                errors.append(f'queued work: {item["token"]} started after the update was confirmed {where}, '
                              f'not on NEW {new_version}')
        elif not found:
            errors.append(f'queued work: {item["token"]} ({item["kind"]}) never reached the provider')
        else:
            errors.append(f'queued work: {item["token"]} ({item["kind"]}) started {len(found)} times')
        if row['transcript_prompts'] != 1:
            errors.append(f'queued work: {item["token"]} appears in {row["transcript_prompts"]} transcript prompts, not 1')
        if item.get('run') and outcomes is not None and str(row['outcome']).lower() != 'succeeded':
            errors.append(f'queued work: run {item["run"]} for {item["token"]} ended {row["outcome"]}, not succeeded')
        result['items'].append(row)
    sent = [item['token'] for item in work['items'] if item['token'] in {token for *_, token in order}]
    started = [token for *_, token in sorted(order)]
    result['in_order'] = started == sent
    if not result['in_order']:
        errors.append(f'queued work: started out of order: {started}, sent as {sent}')
    held = [row for row in result['items'] if row['kind'] == 'held']
    result['on_new'] = sum(row.get('served_by') == 'NEW' and not row.get('before_confirmation') for row in result['items'])
    result['before_confirmation'] = sum(bool(row.get('before_confirmation')) for row in result['items'])
    # The turn that was running when the update was confirmed, and how much of
    # it was left: what a drain that holds new turns waits for.
    running = []
    if confirmed is not None:
        ends = {(row['pid'], row['turn']): row for row in turns if row.get('event') in ('succeeded', 'interrupted')}
        for row in turns:
            end = ends.get((row['pid'], row['turn']))
            if row.get('event') == 'started' and row['time'] < confirmed and (end is None or end['time'] >= confirmed):
                running.append({'session': row['session'], 'turn': row['turn'], 'pid': row['pid'],
                                'ended': None if end is None else end['event'],
                                'remaining_seconds': None if end is None else round(end['time']-confirmed, 3)})
    result['running_at_confirmation'] = running
    # The agent's own turns, which the update must not have interrupted.
    sessions = {start['session'] for item in work['items'] for start in starts(turns, item['token'])}
    interrupted = [row for row in turns if row.get('event') == 'interrupted' and row.get('session') in sessions]
    if interrupted:
        errors.append(f'queued work: {work["agent"]}\'s provider logged {len(interrupted)} interrupted turn(s); '
                      'the update must carry its running turn to its end')
    if work.get('original_run') and outcomes is not None and str(original_outcome).lower() != 'succeeded':
        errors.append(f'queued work: the run the work queued behind, {work["original_run"]}, ended '
                      f'{original_outcome}, not succeeded')
    if turn_seconds:
        result['turn_seconds'] = turn_seconds
    if wait_for_idle and turn_seconds:
        new_items = sum(row.get('served_by') == 'NEW' and not row.get('before_confirmation')
                        for row in result['items'] if row['kind'] != 'held')
        if not new_items:
            errors.append('queued work: case-invalid: no queued prompt was left for NEW when the update was '
                          'confirmed, so the turns did not keep restarting; queue more or lengthen the turns')
        waited = [{'turn': turn, 'remaining_seconds': None if completed is None else round(completed-confirmed, 3)}
                  for turn, (started, completed) in codex_turns(codex_events).items()
                  if confirmed is not None and started is not None and started < confirmed
                  and (completed is None or completed >= confirmed)]
        result['codex_running_at_confirmation'] = waited
        if any(row['remaining_seconds'] is None for row in waited):
            errors.append('queued work: the Codex turn the update waited for never completed')
        else:
            limit = max((row['remaining_seconds'] for row in waited), default=0)
            result['drain_limit_seconds'] = round(limit + DRAIN_SLACK_SECONDS, 3)
            if result['drain_seconds'] is not None and result['drain_seconds'] > result['drain_limit_seconds']:
                errors.append(f'queued work: the update drained for {result["drain_seconds"]}s, longer than the '
                              f'{limit}s left of the turns it waits for and {DRAIN_SLACK_SECONDS}s of its own work')
    for row in held:
        if row.get('before_confirmation'):
            errors.append(f'queued work: {row["token"]}, sent while the update drained, started before it was confirmed')
    return result, errors


def wait_for_runs(rehearsal, work, deadline):
    """Each item's run's outcome once it settles, or its last state at DEADLINE."""
    outcomes = {}
    waits = {}
    for item in work['items']:
        run = item.get('run')
        if not run:
            continue
        remaining = max(1, int(deadline-time.monotonic()))
        code, response = rehearsal.cli('agent', 'wait', run, '--timeout', str(remaining), check=False,
                                       timeout=remaining+30)
        waits[run] = {'exit': code, 'response': response}
        results = (response.get('data') or {}).get('results') if isinstance(response, dict) else None
        state = None
        if isinstance(results, list) and results:
            state = (results[0].get('run') or {}).get('state') or results[0].get('outcome')
        outcomes[run] = state
    return outcomes, waits


def wait_for_starts(root, work, deadline):
    while time.monotonic() < deadline:
        turns = turn_log(root)
        if all(starts(turns, item['token']) for item in work['items']):
            return turns
        time.sleep(.5)
    return turn_log(root)


def verify(rehearsal, *, new_version, phases, owners=None, wait_for_idle=False, update_logs=(), held_expected=False):
    """Wait for the queued work on NEW, measure it and save the record."""
    root = rehearsal.root
    work = read_work(root)
    turn_seconds = work.get('turn_seconds')
    # Every item runs one turn on NEW at most; leave room for each.
    deadline = time.monotonic() + 90 + (turn_seconds or 2)*2*len(work['items'])
    wait_for_starts(root, work, deadline)
    outcomes, waits = wait_for_runs(rehearsal, work, deadline)
    original = None
    if work.get('original_run'):
        _, response = rehearsal.cli('agent', 'wait', work['original_run'], '--timeout', '5', check=False)
        results = (response.get('data') or {}).get('results') if isinstance(response, dict) else None
        if isinstance(results, list) and results:
            original = (results[0].get('run') or {}).get('state') or results[0].get('outcome')
    turns = turn_log(root)
    counts = transcript_counts(root, [item['token'] for item in work['items']])
    result, errors = assess(work, turns, counts, phases, new_version=new_version, turn_seconds=turn_seconds,
                            wait_for_idle=wait_for_idle, outcomes=outcomes, owners=owners,
                            codex_events=read_jsonl(root/'logs/codex-provider.jsonl'),
                            original_outcome=original)
    if held_expected and not any(item['kind'] == 'held' for item in work['items']):
        errors.append('queued work: case-invalid: no prompt was sent during the drain; the update was never '
                      'seen waiting for turns to finish')
    lost = []
    for path in update_logs:
        lost += [line.strip() for line in Path(path).read_text(errors='replace').splitlines() if reports_loss(line)]
    if lost:
        errors.append('queued work: the update reported work as lost or unsent: ' + ' | '.join(lost[:5]))
    result.update(agent=work['agent'], original_run=work.get('original_run'), original_outcome=original,
                  lost_lines=lost, waits=waits, turns=turns, phases=phases, daemon_owners=owners, errors=errors)
    out = root/'records/after'
    out.mkdir(parents=True, exist_ok=True)
    (out/'queued-work.json').write_text(json.dumps(result, indent=2, sort_keys=True)+'\n')
    rehearsal.errors.extend(errors)
    return result


def summary(result):
    """Report lines for a verified result."""
    lines = [f'Agent {result["agent"]}: original run {result["original_run"]} ended {result["original_outcome"]}',
             f'Confirmed at {result["confirmed_at"]}, closing windows at {result["closing_windows_at"]}, '
             f'drain {result["drain_seconds"]}s'
             + (f' (turn length {result["turn_seconds"]}s)' if result.get('turn_seconds') else ''),
             f'Turns running at confirmation: {json.dumps(result["running_at_confirmation"])}',
             f'Items: {len(result["items"])}; started before confirmation: {result["before_confirmation"]}; '
             f'started on NEW: {result["on_new"]}; in order: {result["in_order"]}; '
             f'old daemon last seen at {result.get("old_daemon_last_seen")}']
    for row in result['items']:
        lines.append(f'  {row["kind"]} {row["token"]}: starts={row["starts"]} transcript={row["transcript_prompts"]} '
                     f'served_by={row.get("served_by")} provider_daemon={row.get("daemon")} before_confirmation={row.get("before_confirmation")} '
                     f'run={row.get("run")} outcome={row.get("outcome")}')
    return lines


def snapshot_transcripts(root, output):
    """Size and digest of every Claude transcript, to compare with later ones."""
    rows = {}
    base = Path(root)/'home/.claude/projects'
    for path in sorted(base.glob('*/*.jsonl')):
        data = path.read_bytes()
        rows[str(path.relative_to(base))] = {'size': len(data), 'sha256': hashlib.sha256(data).hexdigest()}
    Path(output).parent.mkdir(parents=True, exist_ok=True)
    Path(output).write_text(json.dumps(rows, indent=2, sort_keys=True)+'\n')
    return rows


def verify_transcripts(root, before, output):
    """Every transcript saved before must be an unchanged prefix of itself after."""
    base = Path(root)/'home/.claude/projects'
    rows, errors = {}, []
    for name, saved in sorted(before.items()):
        path = base/name
        if not path.exists():
            rows[name] = {**saved, 'after_size': None, 'prefix_intact': False}
            errors.append(f'transcript {name} disappeared after the update')
            continue
        data = path.read_bytes()
        intact = (len(data) >= saved['size']
                  and hashlib.sha256(data[:saved['size']]).hexdigest() == saved['sha256'])
        rows[name] = {**saved, 'after_size': len(data), 'prefix_intact': intact}
        if not intact:
            errors.append(f'transcript {name} changed what it held before the update')
    Path(output).parent.mkdir(parents=True, exist_ok=True)
    Path(output).write_text(json.dumps(rows, indent=2, sort_keys=True)+'\n')
    return rows, errors
