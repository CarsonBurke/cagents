#!/usr/bin/python3
"""Scenario orchestration for rehearse-update; all application commands use its private env."""
import argparse
import copy

from collections import Counter
from contextlib import closing
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import select
import shlex
import shutil
import signal
import stat
import sqlite3
import subprocess
import sys
import tarfile
import time
import tomllib
import uuid

sys.dont_write_bytecode = True
from fixture_home import atomic_fixture_write, require_fixture_home
import rehearse_update_automations as automations
import rehearse_update_carried as carried
import rehearse_update_during as during
import rehearse_update_queued as queued
import rehearse_update_reviewer as reviewer
import rehearse_update_unfinished as unfinished


def wait_native_lock(root, descriptors, parent_pid, queue=None):
    """Take one native slot on the caller's descriptors; see native_slots.py.

    Prints the slot taken when there is a queue. Stopping or losing the
    caller cancels it, and its waiters are joined before it returns.
    """
    root=Path(root).resolve()
    if os.getppid()!=parent_pid:
        return 75
    marker=root/'.rehearse-update'
    if marker.is_symlink() or marker.read_text().strip()!=str(root) or min(descriptors)<3 or (queue is not None and queue<3):
        raise RuntimeError('native lock waiting requires an owned private root and inherited descriptor')
    stop=root/'desktop/stop'
    previous={}
    def interrupted(signum, frame):
        raise SystemExit(128+signum)
    def cancelled():
        if stop.exists() or os.getppid()!=parent_pid:
            raise native_slots.Cancelled
    try:
        for signum in (signal.SIGTERM,signal.SIGINT,signal.SIGHUP):
            previous[signum]=signal.signal(signum,interrupted)
        started = time.monotonic()
        try:
            index=native_slots.acquire(queue,descriptors,None,cancelled)
        except native_slots.Cancelled:
            return 75
        if stop.exists():
            return 75
        if queue is not None:
            (root/'desktop/slot-wait-seconds').write_text(f'{time.monotonic()-started:.3f}\n')
            print(index)
        return 0
    finally:
        for signum,handler in previous.items():
            signal.signal(signum,handler)

import native_slots
from rehearse_update_driver import UNSUPPORTED, frame_key
import rehearse_update_records as records


def private_candidate_root(root, version):
    root=Path(root).resolve()
    if (root/'.rehearse-update').is_symlink() or (root/'.rehearse-update').read_text().strip()!=str(root):
        raise RuntimeError('candidate probe requires a matching rehearsal root')
    if not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._+-]*',version):
        raise RuntimeError('candidate probe requires a single version name')
    return root


def private_candidate(root, version):
    root=private_candidate_root(root,version)
    prefix=root/'home/.local/share/cagents-install'
    marker=prefix/'.cagents-install-root'
    if marker.is_symlink() or marker.read_text()!='cagents install root\n':
        raise RuntimeError('candidate requires a marked private installation')
    candidate=prefix/'versions'/version
    if candidate.resolve()!=candidate:
        raise RuntimeError('candidate path must not contain symlinks')
    return root,prefix,candidate


def verified_candidate_archive(archive_dir, version):
    archive_dir=Path(archive_dir)
    name=f'cagents-{version}-x86_64-unknown-linux-gnu.tar.gz'
    source=archive_dir/name
    with source.open('rb') as stream:
        digest=hashlib.file_digest(stream,'sha256').hexdigest()
    expected=[line.split()[0] for line in (archive_dir/'SHA256SUMS').read_text().splitlines()
              if len(line.split())==2 and line.split()[1].lstrip('*')==name]
    if expected!=[digest]:
        raise RuntimeError('candidate probe requires the checksum-verified archive')
    return source,digest


def file_digest(path):
    with Path(path).open('rb') as stream:
        return hashlib.file_digest(stream,'sha256').hexdigest()


def candidate_tree(candidate):
    """Bind the installer's normalized tree, including desktop integration files."""
    result={}
    for path in [candidate,*sorted(candidate.rglob('*'))]:
        info=path.lstat()
        mode=stat.S_IMODE(info.st_mode)
        if info.st_uid!=os.getuid() or mode&0o022:
            raise RuntimeError('candidate tree is not privately owned and immutable to other users')
        if stat.S_ISDIR(info.st_mode):
            entry={'kind':'directory','mode':mode}
        elif stat.S_ISREG(info.st_mode) and info.st_nlink==1:
            entry={'kind':'file','mode':mode,'sha256':file_digest(path)}
        else:
            raise RuntimeError('candidate tree contains a link or special file')
        result[str(path.relative_to(candidate))]=entry
    return result


MATCHED=('cagents','cagents-ui','cagentsd')
# Releases from before dictation ship no helper; later ones stage it with the rest.
HELPER='cagents-dictate'


def staged_executables(candidate):
    helper=candidate/'bin'/HELPER
    return MATCHED+((HELPER,) if helper.exists() or helper.is_symlink() else ())


def candidate_versions(candidate, version):
    for name in staged_executables(candidate):
        result=subprocess.run([str(candidate/'bin'/name),'--version'],capture_output=True,text=True,timeout=10)
        if result.returncode or result.stdout.strip()!=f'{name} {version}' or result.stderr.strip():
            raise RuntimeError(f'staged {name} does not report the exact matched version')


def staged_candidate(root, archive_dir, version, installer, *, record=False, transcript=None):
    """A receipt authorizes reuse only of the exact checksum-bound fresh stage."""
    root,prefix,candidate=private_candidate(root,version)
    source,digest=verified_candidate_archive(archive_dir,version)
    receipt=root/'staged-candidate.json'
    cli=candidate/'bin/cagents'
    command=[str(cli),'daemon','upgrade']
    binding={'version':version,'archive':str(source.resolve()),'archive_sha256':digest,
             'installer':str(Path(installer).resolve()),'installer_sha256':file_digest(installer),
             'current':str((prefix/'current').resolve(strict=True)),
             'command':command,'tree':candidate_tree(candidate)}
    if record:
        # The product installer prints this exact executable and invocation.
        expected=f'Staged cagents {version}; existing windows and the previous service state were preserved. Run cagents daemon upgrade to apply it when ready.'
        if Path(transcript).read_text().splitlines().count(expected)!=1:
            raise RuntimeError('stage did not print the exact installed upgrade command')
        with tarfile.open(source,'r:gz') as archive:
            names=staged_executables(candidate)
            if HELPER not in names and any(m.name==f'cagents-{version}/bin/{HELPER}' for m in archive.getmembers()):
                raise RuntimeError(f'staged candidate lacks the archive\'s {HELPER}')
            for name in names:
                members=[m for m in archive.getmembers() if m.name==f'cagents-{version}/bin/{name}']
                if len(members)!=1 or not members[0].isreg() or not 0<members[0].size<=2*1024**3:
                    raise RuntimeError(f'archive requires one bounded regular {name}')
                with archive.extractfile(members[0]) as stream:
                    if hashlib.file_digest(stream,'sha256').hexdigest()!=binding['tree'][f'bin/{name}']['sha256']:
                        raise RuntimeError(f'staged {name} differs from the checksum-verified archive')
    else:
        info=receipt.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid() or stat.S_IMODE(info.st_mode)!=0o600:
            raise RuntimeError('unsafe staged candidate receipt')
        if json.loads(receipt.read_text())!=binding:
            raise RuntimeError('staged candidate or its archive, installer or current changed')
    candidate_versions(candidate,version)
    if record:
        with open(receipt,'x',opener=lambda path,flags:os.open(path,flags,0o600)) as output:
            output.write(json.dumps(binding,indent=2,sort_keys=True)+'\n')
    return cli


def candidate_namespace_cli(root, archive_dir, version):
    """Extract only the verified candidate CLI into the marked private root."""
    root=private_candidate_root(root,version)
    source,digest=verified_candidate_archive(archive_dir,version)
    with tarfile.open(source,'r:gz') as archive:
        members=[member for member in archive.getmembers() if member.name==f'cagents-{version}/bin/cagents']
        if len(members)!=1 or not members[0].isreg() or not 0<members[0].size<=128*1024**2:
            raise RuntimeError('candidate probe requires one bounded regular CLI')
        destination=root/'candidate-namespace'
        destination.mkdir(mode=0o700)
        cli=destination/'cagents'
        with archive.extractfile(members[0]) as stream, cli.open('xb') as output:
            shutil.copyfileobj(stream,output)
        cli.chmod(0o700)
        with cli.open('rb') as stream:
            cli_digest=hashlib.file_digest(stream,'sha256').hexdigest()
        manifest=destination/'archive.json'
        manifest.write_text(json.dumps({'archive':str(source.resolve()),'archive_sha256':digest,
                                       'member':members[0].name,'cli_sha256':cli_digest},indent=2,sort_keys=True)+'\n')
        manifest.chmod(0o600)
    return cli


def seeded_codex(root):
    items=json.loads((Path(root)/'seeds.json').read_text())['items']
    targets=[row for row in items if row['state']=='codex-chat']
    if len(targets)!=1:
        raise RuntimeError('case-invalid: requires exactly one seeded Codex chat')
    accepted=targets[0]['response']['data']
    agent_id=accepted['agent']['id']
    run=accepted['run']
    verified=[row for row in targets[0]['verified_agents'] if row['agent']['id']==agent_id]
    if (not run.get('id') or run.get('agent')!=agent_id or len(verified)!=1
            or verified[0].get('run')!=run['id']):
        raise RuntimeError('case-invalid: seed acceptance and verified Codex run differ')
    return {'agent_id':agent_id,'run':run['id'],'chat':verified[0]['agent']['session']['Chat']}


def require_seeded_codex(expected, row):
    source=copy.deepcopy(row.get('agent',{}).get('session',{}).get('Chat',{}))
    # The daemon may fill the provider-confirmed thread after seed verification.
    if expected['chat'].get('launch',{}).get('session_id') is None and isinstance(source.get('launch'),dict):
        source['launch']['session_id']=None
    if (row.get('agent',{}).get('id')!=expected['agent_id'] or row.get('run')!=expected['run']
            or source!=expected['chat']):
        raise RuntimeError('case-invalid: original accepted Codex agent/run or source changed')


def active_working_contract(before, agents, serving, events, agent_id):
    """Require the same still-running seeded parent, rather than an idle review."""
    old=before['agents'].get(agent_id,{})
    matches=[row for row in agents if row.get('agent',{}).get('id')==agent_id]
    source=old.get('agent',{}).get('session',{}).get('Chat',{})
    if (len(matches)!=1 or old.get('state')!='Running' or not old.get('run')
            or matches[0].get('state')!='Running' or matches[0].get('run')!=old['run']
            or matches[0].get('agent',{}).get('session')!=old['agent'].get('session')
            or source.get('launch',{}).get('provider')!='Codex'
            or not serving or serving!=before.get('serving')):
        raise RuntimeError('case-invalid: original Codex agent/run is not actively Running on the source daemon')
    threads={pane.get('content',{}).get('launch',{}).get('session_id')
             for pane in records.panes(before).values()
             if pane.get('session_id')==source.get('id') and pane.get('content',{}).get('proof')==serving}
    threads.discard(None)
    if len(threads)!=1:
        raise RuntimeError('case-invalid: active Codex parent has no exact source-bound pane')
    thread=next(iter(threads))
    starts=[row for row in events if row.get('event')=='notification' and row.get('method')=='turn/started'
            and row.get('thread_id')==thread and row.get('parent') is True]
    if not starts or not starts[-1].get('turn_id') or not starts[-1].get('socket'):
        raise RuntimeError('case-invalid: no exact started Codex parent receipt')
    started=starts[-1]
    original=[row for row in before.get('fixture_events',[]) if row.get('event')=='notification'
              and row.get('method')=='turn/started' and row.get('thread_id')==thread and row.get('parent') is True]
    if not original or original[-1]!=started:
        raise RuntimeError('case-invalid: original seeded Codex parent turn was replaced')
    matching=[row for row in events if row.get('parent') is True
              and all(row.get(field)==started[field] for field in ('thread_id','turn_id','socket'))]
    if any(row.get('method') in ('turn/completed','turn/interrupt') for row in matching):
        raise RuntimeError('case-invalid: seeded Codex parent already completed or received an interrupt')
    return {'agent_id':agent_id,'run':old['run'],'serving':serving,'parent':started,'observed_at':time.time()}


def process_identity(pid):
    """(pid, start ticks) of a live process, or None: a pid alone may be reused."""
    try:
        fields = Path(f'/proc/{pid}/stat').read_text().rsplit(')',1)[1].split()
    except (OSError, IndexError):
        return None
    return None if fields[0] in ('Z','X') else (int(pid), int(fields[19]))


REVIEW_START = re.compile(r'^Update cagents \S+ -> \S+$')
REVIEW_INTERRUPTS = re.compile(r'^  Interrupted and resumed \(\d+\)')
REVIEW_CHANGED = 'Update review changed:'
# What a changed review says of an agent it will interrupt (src/update/review.rs).
INTERRUPT_DETAIL = re.compile(r'^its current turn (?:will be interrupted|is interrupted|stops'
                              r'|and (?:its )?(?:\d+ )?background tasks?\b.*\bstop)')
# The ordinary review's question. Enter confirms it, as y and yes do
# (review_answer in src/update.rs); the stop list's [y/N] is another question.
REVIEW_YES = re.compile(r"^\[rehearsal prompt='[^']*\[Y/n\]' answer='(?:|[yY]|[yY][eE][sS])'\]$")


def approved_in_advance(args):
    return args.yes or any(flag == '--yes' or flag.startswith('--yes=') for flag in args.upgrade_arg)


def interruptions_consented(transcript, *, approved=False):
    """The agents an update's review said it would interrupt, when the review
    was then confirmed (or approved in advance with APPROVED).

    A review that changes while it is open is shown again as only its
    changes, which revise what the next answer confirms. An agent is named by
    the first part of its review label: for the seeded chats, its name.
    """
    # A yes the daemon refuses, because the review changed meanwhile, is
    # followed by the changes and asked again: only the last yes to a review
    # stands.
    pending, listing, changes, confirmed = set(), False, False, None
    for line in transcript.replace('\r', '').splitlines():
        if REVIEW_START.match(line):
            yield from confirmed or ()
            pending, listing, changes, confirmed = set(), False, False, None
        elif line == REVIEW_CHANGED:
            listing, changes = False, True
        elif REVIEW_INTERRUPTS.match(line):
            listing = True
        elif listing and line.startswith('    '):
            pending.add(line.strip().split(' · ', 1)[0])
        elif changes and line.startswith('  ') and not line.startswith('   ') and ': ' in line:
            label, detail = line[2:].split(': ', 1)
            name = label.split(' · ', 1)[0]
            (pending.add if INTERRUPT_DETAIL.match(detail) else pending.discard)(name)
        else:
            listing = False
            if REVIEW_YES.match(line.strip()):
                confirmed, changes = sorted(pending), False
    yield from confirmed if confirmed is not None else sorted(pending) if approved else ()


def daemon_owner(root):
    """The private daemon's identity from its lock, or None."""
    try:
        return process_identity(json.loads((root/'rt/cagents/cagentsd.lock').read_text())['pid'])
    except (OSError, ValueError, KeyError, TypeError):
        return None


def update_status(root):
    """The update job's status.json, or the reason it cannot be read."""
    path = Path(root)/'home/.local/share/cagents-install/.update/status.json'
    try:
        return json.loads(path.read_text()), None
    except (OSError, ValueError) as error:
        return None, f'the update left no readable status: {error}'


def update_completed(root, version):
    """Why status.json does not record a Complete update to VERSION.

    A failed or refused job reads "Update failed" or "Update not installed"
    in the windows even when NEW is serving (#3877), so a clean exit alone is
    no pass. Only the worker's own record is read here; what the reopened
    windows show is `shown_update_outcome`'s concern.
    """
    status, error = update_status(root)
    if error:
        return [error]
    errors = []
    if status.get('phase') != 'Complete' or status.get('version') != version:
        errors.append(f'the update status is {status.get("phase")} for {status.get("version")}, not Complete for {version}: {status.get("message")}')
    if status.get('refusal'):
        errors.append(f'the update status carries a refusal: {status["refusal"]}')
    return errors


# What a reopened window says, in its error notice or update header, when it
# takes the last update for a failure; and its confirmation of a success.
SHOWN_UPDATE_FAILURES = ('Update failed', 'Update not installed')


OLD_PROTOCOL_VERDICT = records.OLD_PROTOCOL_VERDICT

# What hovering a header control can say that the person would read as the
# update going wrong: the update control's failure or retry labels, and the
# notices control of a window holding an error or warning.
# The notices control's names, by what it holds, each with its name in builds
# from before it was called Notices.
NOTICES_FAILED = ('Notices: something failed', 'Application errors')
NOTICES_DONE = ('Notices: done', 'Application notices: success')
NOTICES_OPEN = ('Notices: needs attention', 'Notices: in progress', 'Application notices')
NOTICES_CONTROL = (*NOTICES_FAILED, *NOTICES_DONE, *NOTICES_OPEN)
HEADER_PROBLEMS = (*SHOWN_UPDATE_FAILURES, 'reopen windows to use it', *NOTICES_CONTROL)


# What a warning in the notices popover says when the update went wrong:
# the retained-sessions hold, or a failure or refusal.
UPDATE_WARNINGS = re.compile(r"Update (failed|not installed)|Update to \S+ (needs|couldn.?t) |"
                             r"couldn.?t reopen (every saved session|some chats)|"
                             r"has not been verified|reopen windows to use it", re.I)


def notices_problem(tooltip, popover, version, *, any_error=True):
    """Whether an opened notices control shows the update going wrong.

    Right after an update any error is one. A success control is not; a
    warning is only when it speaks of the update (UPDATE_WARNINGS), and so
    is an error without ANY_ERROR: after a deliberate restart, terminals
    whose daemon stopped rightly say so.
    """
    warned = UPDATE_WARNINGS.search(popover)
    failed = first_visible(tooltip, NOTICES_FAILED)
    if failed and (any_error or warned):
        return failed
    if first_visible(tooltip, NOTICES_DONE) or not warned:
        return None
    return first_visible(tooltip, NOTICES_OPEN) or NOTICES_OPEN[0]


def header_problem(words):
    """The first HEADER_PROBLEMS phrase WORDS show, or None."""
    return first_visible(words, HEADER_PROBLEMS)


def first_visible(words, phrases):
    """The first of PHRASES that WORDS show, or None."""
    return next((phrase for phrase in phrases if visible_phrase(words, phrase)), None)


def shown_update_outcome(observations, version):
    """Reads one round of window observations as the person would.

    Returns ({slot: failure phrase} for every window showing a failure,
    the slots showing "Updated to cagents VERSION").
    """
    failed, updated = {}, []
    for slot, observation in observations.items():
        words = ' '.join(row.get('text','') for row in observation.get('runs',[]))
        shown = [phrase for phrase in SHOWN_UPDATE_FAILURES if visible_phrase(words, phrase)]
        if shown:
            failed[slot] = shown[0]
        # visible_phrase reads letters only, so the version is matched apart.
        if (visible_phrase(words, 'Updated to cagents')
                and re.search(rf'(?<![\w.]){re.escape(version)}(?![\w]|\.\d)', words)):
            updated.append(slot)
    return failed, updated


def candidate_namespace_contract(evidence, old_version, new_version):
    source=evidence['source']
    expected=source.get('data',{})
    snapshot=evidence['source_snapshot']
    root=Path(snapshot['root'])
    version_root=root/'home/.local/share/cagents-install/versions'/old_version
    owner=[row for row in snapshot['processes'] if row.get('executable')==str(version_root/'bin/cagentsd')
           and row.get('argv')==[str(version_root/'bin/cagentsd')] and row.get('pid',0)>1
           and row.get('start_ticks',0)>0]
    daemons=[row for row in snapshot['processes'] if Path(row.get('executable','')).name=='cagentsd'
             and row.get('argv',[])[:1]==[row['executable']]]
    census=evidence['census']
    receipt=evidence['receipt']
    proof=snapshot.get('serving')
    outcome=receipt.get('outcome',{})
    serving_proof = isinstance(proof,dict) and all(isinstance(proof.get(field),str) and proof[field]
                                                   for field in ('host_session_id','boot_id','host_incarnation'))
    checks = {
        'the installed CLI does not report OLD serving the production socket':
            source.get('ok') is not True or expected.get('running') is not True
            or expected.get('instance')!='production' or expected.get('daemon_version')!=old_version
            or expected.get('socket')!=str(root/'rt/cagents/cagentsd.sock'),
        f'the candidate CLI reports {evidence["candidate_version"].strip()!r}, not {"cagents "+new_version!r}'
        ' (a bare release version needs a build from its tag or a source export)':
            evidence['candidate_version'].strip()!=f'cagents {new_version}',
        f'the process snapshot has errors: {snapshot["errors"]}': bool(snapshot['errors']),
        'exactly one daemon, OLD\'s, is not running': len(owner)!=1 or daemons!=owner,
        'the snapshot has no serving proof': not serving_proof,
        'the candidate census or its usable receipt does not bind that serving proof':
            census.get('source')!=proof or outcome.get('state')!='usable' or outcome.get('serving')!=proof
            or census.get('transaction')!=receipt.get('transaction')
            or evidence['census_digest']!=receipt.get('census_digest'),
    }
    failed = [reason for reason, wrong in checks.items() if wrong]
    if failed:
        raise RuntimeError('candidate does not observe the serving production baseline in the same namespace: '
                           + '; '.join(failed))
    # A strict current-protocol status may reject a qualified frozen source.
    # It proves neither absence nor presence; the successful read-only census
    # and require-original verification above bind the actual Ready socket.
    status=evidence['candidate_status']
    if status['exit']==0:
        actual=status['payload'].get('data',{})
        if (status['payload'].get('ok') is not True or actual.get('running') is not True
                or actual.get('instance')!='production' or actual.get('daemon_version')!=old_version
                or actual.get('socket')!=expected['socket'] or actual.get('cli_version')!=new_version):
            raise RuntimeError('candidate status disagrees with the serving production baseline')


def in_app_serving_error(root, serving_code, serving, old_version, new_version, *, same_protocol):
    """Return why the daemon/CLI state after an in-app update is unacceptable, or None.

    An incompatible-protocol update replaces the daemon immediately, so NEW must
    be serving. When the pre-update candidate handshake proved protocol
    compatibility, the updater intentionally keeps the compatible OLD daemon
    running so live terminals are not interrupted, while switching `current` and
    the CLI to NEW (and `--restart-after-update` then verifies a fresh NEW
    daemon starts).
    """
    raw_data = serving.get('data') if isinstance(serving, dict) else None
    data = raw_data if isinstance(raw_data, dict) else {}
    if serving_code or data.get('running') is not True:
        return f'NEW {new_version} is not serving after the in-app update'
    daemon_version = data.get('daemon_version')
    if not same_protocol:
        if daemon_version != new_version:
            return f'NEW {new_version} is not serving after the in-app update'
        return None
    current = Path(root) / 'home/.local/share/cagents-install/current'
    try:
        selected = current.resolve(strict=True).name
    except OSError:
        selected = None
    if selected != new_version:
        return f'current points to {selected or "missing"}, not {new_version}, after the same-protocol in-app update'
    if data.get('cli_version') != new_version:
        return (f'NEW CLI {new_version} is not active after the same-protocol in-app update '
                f'(got {data.get("cli_version")})')
    if daemon_version not in (old_version, new_version):
        return f'unexpected daemon {daemon_version} serving after the same-protocol in-app update'
    return None


def provider_activity(root):
    root=Path(root)
    claude=(root/'home/.claude/fixture-launches').read_text().splitlines()
    claude_prompts=0
    for path in (root/'home/.claude/projects').glob('*/*.jsonl'):
        if path.is_symlink() or not path.is_file() or path.stat().st_size>16*1024**2:
            raise RuntimeError('unsafe or oversized private Claude fixture transcript')
        for line in path.read_text().splitlines():
            try:
                record=json.loads(line)
            except ValueError:
                continue
            if not isinstance(record,dict):
                continue
            origin=record.get('origin')
            if (record.get('type')!='user'
                    or (isinstance(origin,dict) and origin.get('kind')=='task-notification')
                    or any(record.get(flag) is True for flag in ('isMeta','isCompactSummary','repeatsCompactSummary'))):
                continue
            message=record.get('message')
            content=message.get('content') if isinstance(message,dict) else None
            if isinstance(content,str) or (isinstance(content,list) and any(
                    isinstance(part,dict) and part.get('type')!='tool_result' for part in content)):
                claude_prompts+=1
    events=[json.loads(line) for line in (root/'logs/codex-provider.jsonl').read_text().splitlines()]
    methods=Counter(event.get('method') for event in events)
    listeners=[event for event in events if event.get('event')=='launch'
               and any(arg=='--listen' or arg.startswith('--listen=') for arg in event.get('argv',[]))]
    conversations={event['pid'] for event in listeners}
    conversations.update(event['pid'] for event in events if event.get('method') in
        ('thread/start','thread/resume','turn/start','turn/interrupt'))
    launches=sum(event.get('event')=='launch' and event['pid'] in conversations for event in events)
    return {'claude_chat_launches':len(claude),'claude_user_prompts':claude_prompts,'codex_chat_launches':launches,
            'codex_thread_starts':methods['thread/start'],'codex_turn_starts':methods['turn/start']}


def terminal_shortcut(root):
    path=Path(root)/'home/.config/cagents/settings.toml'
    raw=path.read_bytes()
    configured=tomllib.loads(raw.decode()).get('keyboard_shortcuts',{}).get('new_terminal')
    if not isinstance(configured,list) or not configured or not isinstance(configured[0],str):
        raise RuntimeError('the actual private New terminal key binding is unavailable')
    chord=configured[0].lower()
    if not re.fullmatch(r'(?:(?:ctrl|shift|alt|super)\+)+(?:[a-z0-9]|f(?:[1-9]|1[0-9]|2[0-4]))',chord):
        raise RuntimeError('the actual private New terminal key binding is unsupported by this rehearsal')
    return {'path':str(path),'sha256':hashlib.sha256(raw).hexdigest(),'configured':configured,'chord':chord}


def terminal_cards(root, slot='main'):
    data=Path(root)/'home/.local/share/cagents'
    database=data/'sessions.sqlite3' if slot=='main' else data/'windows'/slot/'sessions.sqlite3'
    with closing(sqlite3.connect(database.as_uri()+'?mode=ro',uri=True,timeout=1)) as connection:
        connection.execute('PRAGMA query_only=ON')
        connection.execute('BEGIN')
        return [{'database':str(database),'card':row[0],'workspace':row[1],'focused':row[2]==row[0],
                 'terminal_id':row[3],'recipe':json.loads(row[4]),'continuity':json.loads(row[5])}
                for row in connection.execute(
                    "SELECT c.card_id,c.workspace_id,w.focused_card_id,r.terminal_id,r.recipe_json,r.continuity_json "
                    "FROM cards c JOIN workspaces w ON w.workspace_id=c.workspace_id "
                    "JOIN terminal_recipes r ON r.card_id=c.card_id "
                    "WHERE c.kind_tag='terminal' AND c.existence_json=?",[json.dumps('open')])]


def terminal_probe_command(session, token, receipt):
    shell=Path(session['launch']['program']).name
    if shell=='fish':
        variable='$fish_pid'
    elif shell in ('sh','bash','dash','zsh','ksh'):
        variable='$$'
    else:
        raise RuntimeError(f'the issued terminal shell is unsupported by the output probe: {shell}')
    return {'program':session['launch']['program'],'pid_variable':variable,
            'command':f"umask 077; printf '{token} pid=%s\\n' \"{variable}\" | tee {shlex.quote(str(receipt))}"}


def terminal_process_input_state(process, proc=Path('/proc')):
    path=proc/str(process['pid'])
    def start_ticks():
        return int((path/'stat').read_text().rsplit(')',1)[1].split()[19])
    try:
        if start_ticks()!=process['start_ticks']:
            return {'state':'ended_or_reused'}
        captured={}
        for field in ('wchan','syscall'):
            try:
                captured[field]=(path/field).read_text().strip()
            except OSError as error:
                captured[field]=str(error)
        if start_ticks()!=process['start_ticks']:
            return {'state':'ended_or_reused'}
        return {'state':'same_process',**captured}
    except (OSError,ValueError,IndexError) as error:
        return {'state':'unavailable','error':str(error)}


def terminal_live_proof(continuity):
    if not isinstance(continuity,dict) or len(continuity)!=1:
        return None
    proof=continuity.get('live',continuity.get('detached_same_boot'))
    if not isinstance(proof,dict) or any(not isinstance(proof.get(field),str) or not proof[field]
            for field in ('host_session_id','boot_id','host_incarnation')):
        return None
    return proof


def same_serving_terminal(left, right, proof):
    right=records.as_printed(right,left)
    return (terminal_live_proof(left.get('continuity'))==proof
            and terminal_live_proof(right.get('continuity'))==proof
            and {**left,'continuity':{'live':proof}}=={**right,'continuity':{'live':proof}})


def new_terminal_action_contract(evidence, version_root):
    version_root=Path(version_root)
    def ui(snapshot):
        return {(row['pid'],row['start_ticks']) for row in snapshot['processes']
                if row.get('executable')==str(version_root/'bin/cagents-ui')}
    original=ui(evidence['before_processes'])
    if (evidence['before_processes']['errors'] or evidence['after_processes']['errors']
            or len(original)!=2 or original!=ui(evidence['after_processes'])
            or evidence['before_windows']!=evidence['after_windows']):
        raise RuntimeError('the normal user action did not remain in the two relaunched UI processes')
    status=evidence['after_status'].get('data',{})
    show=evidence['terminal'].get('data',{})
    terminal=show.get('terminal',{}).get('session',{})
    proof=show.get('proof')
    receipt=evidence['receipt']
    outcome=receipt.get('outcome',{})
    census=evidence['census']
    if (not isinstance(proof,dict) or proof==evidence['before_serving']
            or any(not proof.get(field) for field in ('host_session_id','boot_id','host_incarnation'))
            or evidence['after_status'].get('ok') is not True or status.get('running') is not True
            or status.get('daemon_version')!=version_root.name or status.get('instance')!='production'
            or status.get('socket')!=str(Path(evidence['after_processes']['root'])/'rt/cagents/cagentsd.sock')
            or census.get('source')!=proof or outcome.get('state')!='usable' or outcome.get('serving')!=proof
            or receipt.get('transaction')!=census.get('transaction')
            or receipt.get('census_digest')!=evidence['census_digest']
            or not any(same_serving_terminal(terminal,row,proof) for row in census.get('terminals',[]))):
        raise RuntimeError('the new terminal has no verified Ready daemon and exact live descriptor')
    card=evidence['selected_card']
    if (not card['focused'] or card['card'] in evidence['cards_before_input']
            or card['terminal_id']!=terminal.get('id') or records.as_printed(card['recipe'],terminal.get('launch'))!=terminal.get('launch')
            or terminal_live_proof(card['continuity'])!=proof or terminal_live_proof(terminal.get('continuity'))!=proof):
        raise RuntimeError('the native user action did not focus a newly issued terminal card')
    line=evidence['output_line']
    snapshot=evidence['terminal_snapshot'].get('data',{}).get('snapshot',{})
    if (snapshot.get('terminal_id')!=terminal.get('id') or line not in snapshot.get('lines',[])
            or line!=f"{evidence['token']} pid={evidence['shell_pid']}"):
        raise RuntimeError('the typed shell command did not produce the exact terminal output')
    shells=[row for row in evidence['after_processes']['processes']
            if row['pid']==evidence['shell_pid'] and row.get('start_ticks',0)>0
            and row.get('terminal_id')==terminal['id']
            and row.get('executable')==str(Path(terminal['launch']['program']).resolve())]
    daemons=[row for row in evidence['after_processes']['processes']
             if row.get('executable')==str(version_root/'bin/cagentsd') and row.get('argv')==[row['executable']]]
    if len(shells)!=1 or len(daemons)!=1:
        raise RuntimeError('the user terminal shell or its matched daemon lacks kernel identity evidence')
    for field in ('claude_user_prompts','codex_thread_starts','codex_turn_starts'):
        if evidence['activity_before'][field]!=evidence['activity_after'][field]:
            raise RuntimeError('a provider conversation or prompt was replayed during the normal terminal action')
    return {'shell':shells[0],'daemon':daemons[0],'serving':proof,'terminal_id':terminal['id']}


def terminal_restart_failure_contract(evidence, version_root):
    """Only the observed old-policy failure qualifies as a before example."""
    version_root=Path(version_root)
    def ui(snapshot):
        return {(row['pid'],row['start_ticks']) for row in snapshot['processes']
                if row.get('executable')==str(version_root/'bin/cagents-ui')}
    original=ui(evidence['before_processes'])
    status=evidence['after_status'].get('data',{})
    card=evidence['selected_card']
    daemons=[row for row in evidence['after_processes']['processes']
             if Path(row.get('executable','')).name=='cagentsd' and row.get('argv')==[row['executable']]]
    if (evidence['before_processes']['errors'] or evidence['after_processes']['errors']
            or len(original)!=2 or original!=ui(evidence['after_processes'])
            or evidence['before_windows']!=evidence['after_windows']
            or evidence['after_status'].get('ok') is not True or status.get('running') is not False
            or status.get('daemon_present') is not False or status.get('instance')!='production'
            or status.get('socket')!=str(Path(evidence['after_processes']['root'])/'rt/cagents/cagentsd.sock')
            or daemons or any(row.get('terminal_id')==card['terminal_id'] for row in evidence['after_processes']['processes'])
            or not card['focused'] or card['card'] in evidence['cards_before_input']
            or evidence['failure_observation'].get('window',{}).get('id')!=evidence['before_windows']['main']):
        raise RuntimeError('the before example did not prove a failed new terminal in the same native window')
    if evidence.get('failure_kind')=='pending_without_daemon':
        samples=evidence.get('pending_observations',[])
        if (len(samples)<2 or samples[-1]['monotonic']-samples[0]['monotonic']<3
                or not all(pending_terminal_failure(sample,card,evidence['before_windows'],original,version_root) for sample in samples)):
            raise RuntimeError('the pending terminal example lacks bounded native and typed absence observations')
    else:
        diagnostic=evidence.get('failure_diagnostic','')
        fields=dict(line.split(': ',1) for line in diagnostic.splitlines() if ': ' in line)
        if (len(diagnostic)>16384 or not fields.get('Code') or not fields.get('Message')
                or fields.get('Terminal')!=card['terminal_id']):
            raise RuntimeError('the before example has no exact terminal error diagnostic')
    for field in ('claude_user_prompts','codex_thread_starts','codex_turn_starts'):
        if evidence['activity_before'][field]!=evidence['activity_after'][field]:
            raise RuntimeError('the before example replayed a provider conversation or prompt')
    return {'outcome':'expected_terminal_restart_failure','observed_state':evidence.get('failure_kind','runtime_error'),
            'observed_card':card,'status':evidence['after_status']}


def pending_terminal_failure(sample, card, windows, ui_identities, version_root):
    """Recognize the observed old-policy spinner, never an arbitrary timeout."""
    observed=sample['observation']
    text=[' '.join(run.get('text','').casefold().split()) for run in observed.get('runs',[])]
    status=sample['status'].get('data',{})
    snapshot=sample['snapshot_refusal']
    processes=sample['processes']
    uis={(row['pid'],row['start_ticks']) for row in processes['processes']
         if row.get('executable')==str(Path(version_root)/'bin/cagents-ui')}
    daemons=[row for row in processes['processes'] if Path(row.get('executable','')).name=='cagentsd'
             and row.get('argv')==[row['executable']]]
    return (sample['card']==card and sample['windows']==windows and uis==ui_identities and not processes['errors']
            and observed.get('window',{}).get('id')==windows['main']
            and any('starting terminal' in line for line in text)
            and any('unreachable' in line for line in text) and any('daemon' in line for line in text)
            and sample['snapshot_terminal_id']==card['terminal_id'] and sample['snapshot_exit']!=0
            and snapshot.get('ok') is False and snapshot.get('error',{}).get('kind')=='daemon_not_running'
            and sample['status'].get('ok') is True and status.get('running') is False
            and status.get('daemon_present') is False and status.get('instance')=='production'
            and status.get('socket')==str(Path(processes['root'])/'rt/cagents/cagentsd.sock')
            and not daemons and not any(row.get('terminal_id')==card['terminal_id'] for row in processes['processes']))


def existing_only_contract(before, after, activity_before, activity_after, version_root):
    """A UI process replacement must leave serving owners and work untouched."""
    version_root=Path(version_root)
    if before['errors'] or after['errors'] or before.get('serving') != after.get('serving'):
        raise RuntimeError('existing-only reopen changed daemon ownership or has incomplete evidence')
    if activity_before != activity_after:
        raise RuntimeError('existing-only reopen started a provider, conversation or turn')
    def identities(snapshot, predicate):
        return {(row['pid'],row['start_ticks']) for row in snapshot['processes'] if predicate(row)}
    def image(product):
        return lambda row: row.get('executable')==str(version_root/'bin'/product)
    daemon=identities(before,image('cagentsd'))
    if not daemon or daemon != identities(after,image('cagentsd')):
        raise RuntimeError('existing-only reopen replaced a matched daemon process')
    root=Path(before['root'])
    providers={
        'claude':lambda row: str(root/'bin/claude') in row.get('argv',[]),
        'codex':lambda row: str(root/'libexec/codex/rehearsal-codex.py') in row.get('argv',[])
            and any(arg=='--listen' or arg.startswith('--listen=') for arg in row['argv']),
    }
    stable={}
    for provider,predicate in providers.items():
        original=identities(before,predicate)
        if not original or original != identities(after,predicate):
            raise RuntimeError(f'existing-only reopen replaced the {provider} provider process')
        stable[provider]=sorted(original)
    child=identities(before,lambda row: row.get('role')=='long-lived-child')
    if child != identities(after,lambda row: row.get('role')=='long-lived-child'):
        raise RuntimeError('existing-only reopen lost the original terminal child')
    is_ui=image('cagents-ui')
    old_ui=identities(before,is_ui); new_ui=identities(after,is_ui)
    ui_rows=[row for row in after['processes'] if is_ui(row)]
    if (len(old_ui)!=2 or len(new_ui)!=2 or not old_ui.isdisjoint(new_ui)
            or any('--restore-existing-only' not in row['argv'] for row in ui_rows)):
        raise RuntimeError('the two replacement UI processes did not run with --restore-existing-only')
    return {'serving':after['serving'],'daemon_processes':sorted(daemon),'provider_processes':stable,
            'terminal_children':sorted(child),'ui_before':sorted(old_ui),'ui_after':sorted(new_ui),
            'ui_processes':[{key:row[key] for key in ('pid','start_ticks','executable','argv')} for row in ui_rows],
            'activity_before':activity_before,'activity_after':activity_after}


def sidebar_labels(text):
    """What a sidebar row's text may name, with or without its leading icon.

    OCR reads a row's provider icon as punctuation, such as `@` or `©`, or
    as a letter or two, such as `S` for Codex's knot or `é` for Claude's
    star, or as both (`ES)`), depending on how it rasterizes. The row is
    named by the rest. So a title that is another one plus a word of one or
    two characters reads as that title; callers confirm the selected card by
    identity.
    """
    text = re.sub(r'^\W+','',text).strip().casefold()
    return {text, re.sub(r'^(?:\S{1,2}|\w{1,2}\W)\s+','',text)}


def sidebar_channel_ref(observation, title):
    """Resolve the visible sidebar row, excluding headers and hover tooltips."""
    rows = [run for run in observation.get('runs',[]) if run.get('x',260)<260 and run.get('y',0)>80]
    candidates = [run['ref'] for run in rows if title.casefold() in sidebar_labels(run.get('text',''))]
    if not candidates:
        # OCR can read a neighbor's letter twice ("Seeded d console").
        wanted = title.casefold().split()
        candidates = [run['ref'] for run in rows if any(
            words[:1]==wanted[:1] and words[-1:]==wanted[-1:] and visible_phrase(' '.join(words),title)
            and re.findall(r'\d+',' '.join(words))==re.findall(r'\d+',title)
            for words in map(str.split,sidebar_labels(run.get('text',''))))]
    if len(candidates) != 1:
        # Say what the sidebar read, so a misread label can be told from a missing one.
        sidebar = [run.get('text','') for run in rows]
        raise RuntimeError(f'canonical channel label has no unique sidebar reference: {title}; '
                           f'sidebar read {json.dumps(sidebar, ensure_ascii=False)}')
    return candidates[0]


def repeated_fragment(fragment, previous, wanted):
    """Whether OCR's second reading of a neighbor's letters explains FRAGMENT.

    The second reading may misread its first letter ("Update jpdate to").
    """
    readings = (fragment, fragment[1:]) if len(fragment) >= 4 else (fragment,)
    return any(reading in previous or reading in wanted for reading in readings)


def visible_phrase(text, phrase):
    """Match OCR words in order, allowing repeated fragments between neighbors."""
    words = re.findall(r'[a-z]+',text.lower())
    expected = re.findall(r'[a-z]+',phrase.lower())
    for start, word in enumerate(words):
        if word != expected[0]:
            continue
        position = start
        for wanted in expected[1:]:
            following = next((index for index in range(position+1,min(position+4,len(words)))
                              if words[index]==wanted and all(repeated_fragment(fragment, words[position], wanted)
                                  for fragment in words[position+1:index])),None)
            if following is None:
                break
            position = following
        else:
            return True
    return False


def window_store(root, slot):
    data = Path(root)/'home/.local/share/cagents'
    return data/'sessions.sqlite3' if slot == 'main' else data/'windows'/slot/'sessions.sqlite3'


def focused_card_in_channel(root, slot, card_id, channel_id):
    with closing(sqlite3.connect(window_store(root, slot).as_uri()+'?mode=ro', uri=True, timeout=1)) as db:
        active = db.execute(
            'SELECT m.value FROM cards c JOIN workspaces w ON c.workspace_id=w.workspace_id '
            "JOIN metadata m ON m.key='workspace:'||w.workspace_id||':navigation:active_thread' "
            'WHERE c.card_id=? AND c.card_id=w.focused_card_id AND c.existence_json=?',
            (card_id, '"open"')).fetchone()
    return active is not None and json.loads(active[0])==channel_id


def pane_number_in_channel(root, slot, card_id, channel_id):
    with closing(sqlite3.connect(window_store(root, slot).as_uri()+'?mode=ro', uri=True, timeout=1)) as db:
        selection = db.execute(
            'SELECT active.value, threads.value FROM cards c '
            "JOIN metadata active ON active.key='workspace:'||c.workspace_id||':navigation:active_thread' "
            "JOIN metadata threads ON threads.key='workspace:'||c.workspace_id||':navigation:threads' "
            'WHERE c.card_id=? AND c.existence_json=?', (card_id, '"open"')).fetchone()
    if selection is None or json.loads(selection[0])!=channel_id:
        return None
    for thread in json.loads(selection[1]):
        if thread['id']==channel_id and thread['cards'].count(card_id)==1:
            number = thread['cards'].index(card_id)+1
            return number if number<=9 else None
    return None


def shared_chat_descriptor(root, card_id, channel_id):
    database = Path(root)/'home/.local/share/cagents/workspace-model.sqlite3'
    try:
        with closing(sqlite3.connect(database.as_uri()+'?mode=ro', uri=True, timeout=1)) as db:
            row = db.execute(
                'SELECT p.descriptor FROM panes p JOIN view_scopes s ON s.id=p.scope '
                "WHERE p.id=? AND s.channel=? AND p.kind='chat' AND p.descriptor_format=1",
                (card_id,channel_id)).fetchone()
    except sqlite3.Error:
        return None
    if row:
        descriptor = json.loads(row[0])
        if isinstance(descriptor,dict) and descriptor.pop('kind',None)=='chat':
            return descriptor
    return None


def selected_chat(root, slot, card_id, channel_id, expected, required_thread=None, *, source_version=None):
    """Read the exact saved selection; visible labels grant no identity."""
    database = window_store(root, slot)
    with closing(sqlite3.connect(database.as_uri()+'?mode=ro', uri=True, timeout=1)) as connection:
        connection.execute('PRAGMA query_only=ON')
        connection.execute('BEGIN')
        row = connection.execute(
            'SELECT c.workspace_id,c.kind_tag,c.content_json,w.focused_card_id,c.existence_json '
            'FROM cards c JOIN workspaces w ON w.workspace_id=c.workspace_id WHERE c.card_id=?',
            [card_id]).fetchone()
        if not row or row[1] != 'chat' or row[3] != card_id or json.loads(row[4]) != 'open':
            return None
        descriptor = json.loads(row[2])
        active = connection.execute('SELECT value FROM metadata WHERE key=?',
            [f'workspace:{row[0]}:navigation:active_thread']).fetchone()
        if not active or json.loads(active[0]) != channel_id:
            return None
        launch = descriptor.get('launch', {})
        proof = expected.get('proof')
        thread = launch.get('session_id')
        thread_source = database.name
        # A source build can save a window's Codex card before Codex names
        # the thread and keep that copy: seen on 0.2.4, 0.2.6 and 0.2.7, and
        # the code doing it predates v0.2.8 (#5607). The rehearsal does not
        # test a shipped source's window cache, so for any source build the
        # shared pane must independently match daemon status for that exact
        # card and channel before we fill the missing ID. The build under
        # test (no source_version) must save the thread in its own window.
        expected_thread = expected['launch'].get('session_id')
        codex = expected['launch'].get('provider') == 'Codex'
        if required_thread is not None and codex and expected_thread != required_thread:
            return None
        if source_version and thread is None and codex and expected_thread:
            shared = shared_chat_descriptor(root,card_id,channel_id)
            if shared and records.as_printed(shared,expected)==expected:
                thread = launch['session_id'] = expected_thread
                thread_source = 'workspace-model.sqlite3'
        # The store keeps the launch environment a newer CLI leaves out.
        bound = copy.deepcopy(records.as_printed(descriptor, expected))
        if expected.get('launch',{}).get('session_id') is None:
            bound.get('launch',{}).update(session_id=None)
        if (descriptor.get('id') != expected['id']
                or launch.get('provider') != expected['launch']['provider']
                or bound.get('launch',{}).get('recipe') != expected['launch'].get('recipe')
                or not isinstance(proof,dict) or descriptor.get('proof') != proof
                or any(not isinstance(proof.get(field),str) or not proof[field]
                       for field in ('host_session_id','boot_id','host_incarnation'))
                or not isinstance(thread,str) or not thread
                or (expected['launch'].get('session_id') is not None
                    and thread != expected['launch']['session_id'])
                or (required_thread is not None and thread != required_thread)
                or bound != expected):
            return None
        return {'database':str(database), 'workspace':row[0], 'card':card_id,
                'channel':channel_id, 'session':descriptor, 'thread_source':thread_source}


def verify_codex_resume(before, after, source, restored):
    """Require provider acknowledgement of the exact thread after the update starts."""
    thread = source['launch']['session_id']
    socket = restored['owned_codex_listener']['socket']
    fixture = str(Path(after['root'])/'libexec/codex/rehearsal-codex.py')
    listeners = [row['pid'] for row in after['processes'] if fixture in row['argv']
                 and f'unix://{socket}' in row['argv'] and row['state'] not in ('Z','X')]
    if len(listeners) != 1:
        raise RuntimeError('the restored Codex chat has no uniquely identified provider listener')
    previous = before['fixture_events']
    observed = after['fixture_events']
    if observed[:len(previous)] != previous:
        raise RuntimeError('Codex provider evidence was replaced or truncated')
    started = after['target']['started']
    requests = [row for row in observed[len(previous):] if row.get('event') == 'request'
                and row.get('pid') == listeners[0] and row.get('socket') == socket and row['time'] >= started]
    if any(row['method'] == 'thread/start' for row in requests):
        raise RuntimeError('the update started a new Codex thread for the seeded chat')
    if not any(row['method'] == 'thread/resume' and row.get('thread_id') == thread
               and row.get('parent') is True and row.get('errors') == [] for row in requests):
        raise RuntimeError(f'the provider did not confirm resuming the original Codex thread {thread}')


def refusal_preserved_processes(records):
    """A refusal keeps the original daemon and UI processes, not just their version."""
    try:
        proofs = [json.loads((records/name/'terminals.json').read_text())['data']['proof']
                  for name in ('before','after')]
        snapshots = [json.loads((records/name/'snapshot.json').read_text())
                     for name in ('before','after')]
        windows = [{(row['pid'], row['start_ticks']) for row in snapshot['processes']
                    if row.get('argv') and Path(row['argv'][0]).name == 'cagents-ui'}
                   for snapshot in snapshots]
        errors = []
        if not proofs[0] or proofs[0] != proofs[1]:
            errors.append('console refusal replaced the original daemon')
        if len(windows[0]) != 2 or windows[0] != windows[1]:
            errors.append('console refusal closed or replaced the original windows')
        return errors
    except (OSError, ValueError, KeyError, TypeError) as exc:
        return [f'console refusal identity evidence missing: {exc}']


def kept_current(root, old_version):
    """What an update that installed nothing changed about the selected version."""
    current = (root/'home/.local/share/cagents-install/current').resolve()
    staged = root/'staged-candidate.json'
    if staged.exists() and str(current) != json.loads(staged.read_text())['current']:
        return ['refusal changed the installed current version']
    if current.name == old_version:
        return []
    if not staged.exists():
        return ['refusal changed the installed current version']
    # Some installers record a deferred owner on the selected stage.
    # Others leave the previous build selected until the worker commits.
    try:
        owner = json.loads((current/'.deferred-owner.json').read_text())
    except (OSError, ValueError):
        owner = {}
    if owner.get('owner_version') != old_version:
        return ['refusal lost the deferred owner of the running service']
    return []


def expected_refusal(root, kind, old_version):
    before, after = [json.loads((root/'records'/side/'snapshot.json').read_text())
                     for side in ('before','after')]
    errors = refusal_preserved_processes(root/'records')
    status = json.loads((root/'home/.local/share/cagents-install/.update/status.json').read_text())
    phase = 'Cancelled' if kind=='cancel' else 'Failed'
    if status.get('phase') != phase:
        errors.append(f'expected {phase}, saw {status.get("phase")}')
    target = after.get('target',{})
    if status.get('version') != target.get('version'):
        errors.append('refusal did not belong to the requested target')
    message = status.get('message','')
    if kind=='interrupt' and 'did not stop in time; nothing was changed' not in message:
        errors.append('update did not report the interruption settlement bound')
    if kind=='window-startup' and 'could not present its first window frame' not in message:
        errors.append('update did not report the candidate first-frame failure')
    errors.extend(kept_current(root, old_version))
    executable = str(root/'home/.local/share/cagents-install/versions'/old_version/'bin/cagentsd')
    def daemons(snapshot):
        return {(row['pid'],row['start_ticks'],row.get('executable')) for row in snapshot['processes']
                if row.get('executable')==executable and row.get('argv')==[executable]
                and row.get('state') not in ('Z','X')}
    if len(daemons(before))!=1 or daemons(before)!=daemons(after):
        errors.append('refusal replaced the original daemon process')
    for name in (*records.COLLECTIONS,'panes'):
        left, right = ((records.panes(before),records.panes(after)) if name=='panes' else (before[name],after[name]))
        if left.keys()!=right.keys() or any(records.project(row,name)!=records.project(right[key],name)
                                         for key,row in left.items() if key in right):
            errors.append(f'refusal changed the original {name}')
    if (root/'home/.local/share/cagents/daemon-upgrade/daemon-upgrade.json').exists():
        errors.append('refusal left a preparation checkpoint')
    started, finished = target.get('started',0), target.get('finished',0)
    events = [row for row in after.get('fixture_events',[]) if row.get('time',0)>=started]
    interrupts = [row for row in events if row.get('event')=='request' and row.get('method')=='turn/interrupt']
    if kind in ('cancel','window-startup'):
        if interrupts:
            errors.append(f'{kind} refusal sent an interrupt request')
    else:
        parents = [row for row in interrupts if row.get('parent') is True and row.get('errors')==[]]
        if not parents or not 25 <= finished-min(row['time'] for row in parents) <= 40:
            errors.append('interruption refusal did not return at its expected 30-second bound')
        if any(row.get('event')=='notification' and row.get('method')=='turn/completed'
               and row.get('status')=='interrupted' for row in events):
            errors.append('unconfirmed interruption emitted an interrupted receipt')
    return errors


class Rehearsal:
    def __init__(self, root, shell):
        self.root = Path(root)
        self.shell = shell
        self.steps = []
        self.errors = []
        self.notes = []
        self.shown_updated = []
        self.fast_native = True

    def require_fixture_state(self):
        require_fixture_home('HOME', self.root/'home')
        require_fixture_home('CLAUDE_CONFIG_DIR', self.root/'home/.claude')
        require_fixture_home('CODEX_HOME', self.root/'home/.codex')

    def call(self, *args, timeout=90, check=True):
        if self.fast_native and args == ('drive', '--json', 'observe'):
            result = self.try_native_observation('observe', timeout=timeout)
            if result is not None:
                return 0, result[0]
        if self.fast_native and args[:2] == ('drive', 'hover') and args[3:] == ('--settle', '0'):
            result = self.try_native_observation('move', args[2], timeout=timeout)
            if result is not None:
                return 0, result[0]
        return self.run_step(*args, timeout=timeout, check=check)

    def try_native_observation(self, command, *arguments, timeout=30):
        code, output = self.run_step('__native-observe', command, *arguments,
                                     timeout=timeout, check=False)
        if code == 0:
            try:
                payload = json.loads(output)
                if command == 'observe':
                    window = payload['window']
                    if (isinstance(window, dict) and isinstance(window['id'], int)
                            and isinstance(window['focused'], bool) and isinstance(payload['runs'], list)):
                        return output, payload
                elif command == 'move' and payload is True:
                    return output, payload
                elif command == 'header-hover':
                    if payload is None:
                        return output, payload
                    key = payload['frame_key']
                    if isinstance(key, str) and (isinstance(payload.get('runs'), list)
                            or ('runs' not in payload and key in arguments[3:])):
                        return output, payload
            except (KeyError, TypeError, ValueError):
                pass
        self.fast_native = False
        if code != UNSUPPORTED:
            self.notes.append('the native observation helper failed; resumed command-line observations')
        return None

    def run_step(self, *args, timeout, check):
        start = time.monotonic()
        try:
            result = subprocess.run([self.shell, '--root', str(self.root), *map(str, args)],
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                    text=True, timeout=timeout)
            code, output = result.returncode, result.stdout
        except subprocess.TimeoutExpired as exc:
            code, output = 124, (exc.stdout or b'').decode(errors='replace') if isinstance(exc.stdout, bytes) else exc.stdout or ''
            output += '\nCommand timed out\n'
        self.steps.append({'command': list(map(str, args)), 'seconds': round(time.monotonic()-start, 3),
                           'exit': code, 'output': output})
        if check and code:
            raise RuntimeError(f'{args}: exit {code}: {output[-1500:]}')
        return code, output

    def cli(self, *args, project=None, check=True, timeout=90):
        command = ['env', 'cagents', '--json', *args]
        if project:
            command = ['env', 'sh', '-c', 'cd "$1"; shift; exec cagents --json "$@"', 'sh',
                       str(self.root/'home/src'/project), *args]
        code, output = self.call(*command, check=check, timeout=timeout)
        try:
            data = json.loads(output)
        except ValueError:
            data = {'raw': output}
        return code, data

    def agent_record(self, agent_id, *, start=False, check=True):
        """`agent_id`'s whole record beside its latest `run` and `state`.

        `agent status` prints it on every CLI a rehearsal installs; `agent
        list` stopped printing records when its rows became compact (#2941).
        """
        _, status = self.cli(*(() if start else ('--no-start',)),'agent','status',agent_id,check=check)
        record = records.agent_record(status)
        # `agent status` reads a closed agent too, which `agent list` left out.
        if record['agent'].get('closed'):
            raise ValueError(f'agent {agent_id} is closed')
        return record

    def session_rows(self):
        """Return valid inventory, keeping a failed lookup distinct from an empty list."""
        code, listing = self.cli('--no-start','sessions','--all',check=False)
        data = listing.get('data') if isinstance(listing,dict) and listing.get('ok') is not False else None
        rows = data.get('sessions') if isinstance(data,dict) else None
        if code or not isinstance(rows,list) or not all(
                isinstance(row,dict) and isinstance(row.get('id'),str) and row['id'] for row in rows):
            return None
        if len({row['id'] for row in rows})!=len(rows):
            return None
        return rows

    def verify_seeded_chat(self, entry, channel_id):
        # The first prompt can already supply the channel's displayed title.
        # Seed evidence binds the agent, session and channel independently.
        agent_id = entry['response'].get('data',{}).get('agent',{}).get('id')
        deadline = time.monotonic()+30
        while agent_id and channel_id and time.monotonic()<deadline:
            matches = [row for row in self.session_rows() or [] if row.get('agent')==agent_id]
            if matches:
                if len(matches)==1 and matches[0].get('channel')==channel_id:
                    entry['seeded_chat'] = matches[0]
                    return
                entry['seed_observed'] = matches
                break
            time.sleep(.1)
        self.errors.append(f'{entry["state"]}: did not verify the seeded conversation in its channel')

    def end_provider(self, name, agent_id):
        """Kill the named Codex chat's provider after its first turn, as a crash would.

        The daemon then holds a conversation whose provider already stopped with
        nothing left to carry: its update review says it already stopped, and
        the source leaves it out of its checkpoint (#3844).
        """
        import signal
        entry = {'state':'ended-provider','name':name,'exit':1}
        if not agent_id:
            self.errors.append(f'{name}: the seeded agent was not identified')
            return entry
        fixture = self.root/'codex-fixture.json'
        pause = json.loads(fixture.read_text()).get('pause',0) if fixture.exists() else 0
        deadline = time.monotonic()+pause+60
        while True:
            rows = [row for row in self.session_rows() or [] if row.get('agent')==agent_id]
            chat = rows[0] if len(rows)==1 else None
            # Its first turn is done and its provider sits idle on a recorded thread.
            if (chat and chat.get('id') and chat.get('run')
                    and str(chat.get('state')).lower()=='idle' and str(chat.get('run_state')).lower()=='succeeded'):
                break
            if time.monotonic() >= deadline:
                self.errors.append(f'{name}: its first turn never finished, so its provider was not ended')
                entry['chat'] = chat
                return entry
            time.sleep(.5)
        entry['agent_id'], entry['chat_id'], entry['before'] = agent_id, chat['id'], chat
        try:
            record = json.loads((self.root/'rt/cagents/native-holders'/f'{chat["id"]}.json').read_text())
            if record['terminal']!=chat['id']:
                raise ValueError('native holder belongs to a different chat')
            identities = [(record[role]['pid'],record[role]['start']) for role in ('holder','root')]
            for role in ('holder','root'):
                process = record[role]
                proc = Path(f'/proc/{process["pid"]}')
                env = proc.joinpath('environ').read_bytes().split(b'\0')
                if f'HOME={self.root}/home'.encode() not in env or process_identity(process['pid'])!=(process['pid'],process['start']):
                    raise ValueError(f'{role} {process["pid"]} is not this chat\'s provider process')
            if os.getpgid(record['root']['pid'])!=record['root']['pid']:
                raise ValueError('provider does not lead its own process group')
            # The provider's whole process group, then its holder, as a crash leaves them.
            os.killpg(record['root']['pid'], signal.SIGKILL)
            os.kill(record['holder']['pid'], signal.SIGKILL)
            entry['killed_pids'] = [record['root']['pid'], record['holder']['pid']]
            entry['killed_identities'] = identities
        except (OSError,ValueError,KeyError,TypeError) as error:
            self.errors.append(f'{name}: could not end its provider: {error}')
            return entry
        deadline = time.monotonic()+30
        while time.monotonic() < deadline:
            rows = self.session_rows()
            if rows is not None:
                matched = [row for row in rows if row.get('id')==chat['id'] or row.get('agent')==agent_id]
                entry['after'] = matched[0] if len(matched)==1 else None
                exited = (len(matched)==1 and matched[0].get('id')==chat['id']
                          and matched[0].get('agent')==agent_id and str(matched[0].get('state')).lower()=='exited')
                if (not matched or exited) and all(process_identity(pid)!=(pid,start) for pid,start in identities):
                    code, status = self.cli('--no-start','agent','status',agent_id,check=False)
                    entry['verified_status'] = status
                    try:
                        agent = records.agent_record(status)
                    except ValueError:
                        agent = {}
                    owner = agent.get('agent',{})
                    session = owner.get('session')
                    bound = session.get('Chat') if isinstance(session,dict) else None
                    if (code==0 and owner.get('id')==agent_id and owner.get('name')==name and not owner.get('closed')
                            and isinstance(bound,dict) and bound.get('id')==chat['id'] and agent.get('run')==chat['run']
                            and str(agent.get('state')).lower()=='succeeded'):
                        entry['exit'] = 0
                        return entry
            time.sleep(.5)
        self.errors.append(f'{name}: could not verify the original provider stopped and its agent was preserved')
        return entry

    def listed_agents(self, *, start=False):
        """Each open agent's `id`, `name` and lowercase `state`, as either CLI lists them."""
        _, listing = self.cli(*(() if start else ('--no-start',)),'agent','list',check=False)
        rows = listing.get('data',{}).get('agents',[]) if isinstance(listing,dict) else []
        return [records.listed_agent(row) for row in rows if isinstance(row,dict)]

    def observed_update(self, *args):
        spec=importlib.util.spec_from_file_location('rehearsal_window_monitor',
            Path(__file__).with_name('rehearse_update_records.py'))
        records=importlib.util.module_from_spec(spec)
        spec.loader.exec_module(records)
        with records.WindowCloseMonitor(self.root, getattr(self, 'stall_window_after_flush', None),
                getattr(self, 'stall_suppress_flush', False), getattr(self, 'stall_resume_after', None),
                getattr(self, 'stall_under_lock', False)) as monitor:
            result=self.call('update',*args,timeout=300,check=False)
            monitor.command_exit=result[0]
            if any(flag in args for flag in ('--require-working','--require-idle')) and (
                    result[0]==2 or 'rehearse-update: case-invalid:' in result[1]):
                raise RuntimeError('case-invalid: required review failed; this is not an expected refusal')
            return result

    def open_handoff_terminal(self):
        window = self.mapped()['main']
        self.call('wm', 'action', 'focus-window', '--id', window['id'])
        known = {entry['card'] for entry in terminal_cards(self.root)}
        self.call('drive', 'key', terminal_shortcut(self.root)['chord'], timeout=30)
        deadline = time.monotonic()+30
        while time.monotonic()<deadline:
            try:
                selected = [row for row in terminal_cards(self.root)
                            if row['focused'] and row['card'] not in known]
            except sqlite3.Error:
                selected = []
            if len(selected)==1:
                return selected[0]
            time.sleep(.2)
        raise RuntimeError('handoff fixture did not open a focused native terminal')

    def probe_handoff_terminal(self, window, original, label):
        deadline = time.monotonic()+20
        while True:
            try:
                current = next((row for row in terminal_cards(self.root)
                                if row['focused'] and row['card']==original['card']
                                and row['terminal_id']==original['terminal_id']),None)
            except sqlite3.Error:
                current = None
            if current is not None:
                code, status = self.cli('--no-start','terminal','show',original['terminal_id'],
                                        check=False,timeout=10)
                data = status.get('data',{})
                session = data.get('terminal',{}).get('session',{})
                proof = data.get('proof')
                if (not code and isinstance(proof,dict)
                        and terminal_live_proof(session.get('continuity'))==proof):
                    break
            if time.monotonic()>=deadline:
                raise RuntimeError(f'the {label} terminal pane did not attach to the original live terminal')
            time.sleep(.2)
        self.call('wm','action','focus-window','--id',window['id'])
        if label!='before':
            # The daemon can answer terminal show while the window is still
            # attaching. Wait for the window to render the original shell.
            deadline = time.monotonic()+25
            while True:
                observation = self.observe_focused_window(window)
                words = ' '.join(run.get('text','') for run in observation['runs']) if observation else ''
                if visible_phrase(words,'Workspace before terminal response'):
                    break
                if time.monotonic()>=deadline:
                    self.call('shot',f'{label}-terminal-input-unavailable',timeout=30,check=False)
                    raise RuntimeError(f'the {label} native terminal did not render its original output')
                time.sleep(.2)
        token = f'Workspace {label} terminal response'
        receipt = self.root/'logs'/f'{label}-terminal.txt'
        probe = terminal_probe_command(session, token, receipt)
        self.call('drive','type',probe['command'],timeout=30)
        self.call('drive','key','Return',timeout=30)
        deadline = time.monotonic()+20
        while time.monotonic()<deadline:
            if receipt.exists():
                line = receipt.read_text().strip()
                result = re.fullmatch(re.escape(token)+r' pid=([1-9][0-9]*)',line)
                if result:
                    self.cli('--no-start','terminal','wait',original['terminal_id'],
                             '--text',line,'--timeout','10')
                    self.call('shot',f'{label}-terminal',timeout=30)
                    return int(result[1])
            time.sleep(.2)
        self.call('shot',f'{label}-terminal-input-unavailable',timeout=30,check=False)
        raise RuntimeError(f'the {label} native terminal did not execute its input')

    def probe_handoff_chat(self, window, original, label):
        if not focused_card_in_channel(self.root,'second',original['card'],original['channel']):
            raise RuntimeError('native Claude pane selection changed during handoff')
        prompt = f'Workspace {label} prompt {uuid.uuid4().hex}'
        # A single short word fits within a tile in the split pane. Longer
        # replies can leave interleaved fragments in the merged OCR runs.
        reply = {'locked':'Juniper','unlocked':'Magnolia'}[label]
        with atomic_fixture_write('CLAUDE_CONFIG_DIR',self.root/'home/.claude/fixture-reply.md') as stream:
            stream.write(reply+'\n')
        deadline = time.monotonic()+12
        while True:
            observation = self.observe_window(window)
            runs = observation['runs'] if observation else ()
            candidates = [run['ref'] for run in runs if run.get('enabled',True)
                          and re.match(r'^(?:message|send a message)\b',run.get('text','').casefold())]
            if len(candidates)==1:
                break
            if time.monotonic()>=deadline:
                if observation:
                    self.save_observed_shot(f'{label}-chat-input-unavailable',observation)
                raise RuntimeError(f'expected one visible Claude composer {label}, found {len(candidates)}')
            time.sleep(.2)
        if label=='locked':
            self.save_observed_shot('locked-chat-composer',observation)
        self.call('drive','click','--stale-ok',candidates[0],timeout=30)
        self.call('drive','type',prompt,timeout=30)
        self.call('drive','key','ctrl+Return',timeout=30)
        deadline = time.monotonic()+25
        while time.monotonic()<deadline:
            starts = queued.starts(queued.turn_log(self.root),prompt)
            observation = self.observe_focused_window(window)
            if observation is None:
                continue
            text = ' '.join(run.get('text','') for run in observation['runs'])
            if len(starts)==1 and visible_phrase(text,reply):
                self.save_observed_shot(f'{label}-chat',observation)
                return starts[0]
        observation = self.observe_window(window)
        if observation is not None:
            self.save_observed_shot(f'{label}-chat-reply-unavailable',observation)
        raise RuntimeError(f'no matching native Claude reply appeared {label}')

    def verify_locked_handoff(self, fault, version, code, census, chat, terminal, shell_pid, holder):
        fault.wait_for_sqlite_lock(10)
        status, _ = update_status(self.root)
        if not code or code==124 or (status or {}).get('phase')!='Failed':
            raise RuntimeError('locked update did not leave its readiness unresolved')
        bin_dir = self.root/'home/.local/share/cagents-install/versions'/version/'bin'
        outcome = self.root/'logs/workspace-recovery.json'
        def verify():
            exit_code,_ = self.call('env',bin_dir/'cagents','--no-start','daemon',
                                    'verify-update-census','--census',census,'--outcome',outcome,
                                    timeout=30,check=False)
            return exit_code,json.loads(outcome.read_text())
        locked_code, locked = verify()
        detail = locked['outcome'].get('detail','')
        if not locked_code or 'reopening the shared workspace' not in detail:
            raise RuntimeError(f'the locked candidate did not report its unavailable workspace: {detail}')
        owner = daemon_owner(self.root)
        if owner != (fault.evidence['successor_pid'],fault.evidence['successor_start_ticks']):
            raise RuntimeError('the locked workspace is not serving on the activated standby')
        windows = self.wait_windows(['main','second'],version=version)
        errors = []
        def probe_windows(label):
            try:
                if self.probe_handoff_terminal(windows['main'],terminal,label)!=shell_pid:
                    raise RuntimeError(f'{label} workspace input ran in a different shell')
            except Exception as error:
                errors.append(str(error))
            try:
                return self.probe_handoff_chat(windows['second'],chat,label)
            except Exception as error:
                errors.append(str(error))
                return None
        locked_turn = probe_windows('locked')
        still_locked_code, _ = verify()
        if not still_locked_code:
            raise RuntimeError('workspace unexpectedly reopened before its lock was released')
        fault.release_sqlite_lock()
        deadline = time.monotonic()+30
        while True:
            resumed_code, resumed = verify()
            if not resumed_code and resumed['outcome']['state']=='usable':
                break
            if time.monotonic()>=deadline:
                raise RuntimeError('the selected daemon did not reopen the workspace after unlock')
            time.sleep(.25)
        if owner!=daemon_owner(self.root):
            raise RuntimeError('the daemon changed while reopening the workspace')
        unlocked_turn = probe_windows('unlocked')
        holder_path = self.root/'rt/cagents/native-holders'/f'{chat["session"]["id"]}.json'
        if json.loads(holder_path.read_text())!=holder:
            raise RuntimeError('workspace reopen changed the retained Claude holder')
        (self.root/'logs/workspace-handoff.json').write_text(json.dumps({
            'locked':locked,'unlocked':resumed,'shell_pid':shell_pid,'chat_holder':holder,
            'locked_turn':locked_turn,'unlocked_turn':unlocked_turn,'daemon':owner,'errors':errors,
        },indent=2)+'\n')
        if errors:
            raise RuntimeError('\n'.join(errors))
        self.notes.append('The original terminal and retained Claude returned native input and output during and after the workspace lock.')

    def wait_natural_idle(self, pause):
        """Observe normal completion of the original private parent without interrupting it."""
        evidence={'valid':False,'started_at':time.time()}
        destination=self.root/'natural-idle.json'
        try:
            seed=seeded_codex(self.root)
            agent_id=seed['agent_id']
            original=self.agent_record(agent_id)
            require_seeded_codex(seed,original)
            source=original['agent']['session']['Chat']
            socket=source['owned_codex_listener']['socket']
            _,terminals=self.cli('--no-start','terminal','list','--all')
            proof=terminals['data']['proof']
            if (source['launch']['provider']!='Codex' or not proof or source['proof']!=proof
                    or not original.get('run') or original.get('state') not in ('Running','Succeeded')):
                raise RuntimeError('case-invalid: natural idle source is not the original owned Codex run')
            evidence.update(agent_id=agent_id,chat_id=source['id'],run=original['run'],serving=proof,socket=socket)
            deadline=time.monotonic()+pause+45
            parent=None
            while True:
                events=[json.loads(line) for line in (self.root/'logs/codex-provider.jsonl').read_text().splitlines() if line]
                starts=[row for row in events if row.get('event')=='notification' and row.get('method')=='turn/started'
                        and row.get('socket')==socket and row.get('parent') is True]
                if len(starts)!=1 or not starts[0].get('thread_id') or not starts[0].get('turn_id'):
                    raise RuntimeError('case-invalid: natural idle requires exactly one original parent start')
                if parent is None:
                    parent=starts[0]
                if starts[0]!=parent:
                    raise RuntimeError('case-invalid: natural idle parent changed')
                if source['launch'].get('session_id') not in (None,parent['thread_id']):
                    raise RuntimeError('case-invalid: natural idle parent belongs to another confirmed thread')
                matching=[row for row in events if row.get('socket')==socket and row.get('parent') is True
                          and row.get('thread_id')==parent['thread_id'] and row.get('turn_id')==parent['turn_id']]
                if any(row.get('method')=='turn/interrupt' for row in events if row.get('socket')==socket):
                    raise RuntimeError('case-invalid: natural idle received an interrupt request')
                completed=[row for row in matching if row.get('event')=='notification' and row.get('method')=='turn/completed']
                if completed and (len(completed)!=1 or completed[0].get('status')!='completed'
                                  or not isinstance(parent.get('time'),(int,float))
                                  or not isinstance(completed[0].get('time'),(int,float))
                                  or completed[0]['time']<parent['time']):
                    raise RuntimeError('case-invalid: original parent did not complete normally')
                current=self.agent_record(agent_id)
                if current['agent']['session']!=original['agent']['session'] or current.get('run')!=original['run']:
                    raise RuntimeError('case-invalid: natural idle changed the original agent/run')
                evidence.update(parent=parent,fixture_events=events,agent=current)
                if completed and current.get('state')=='Succeeded':
                    evidence.update(valid=True,completed=completed[0],finished_at=time.time())
                    return
                if current.get('state') not in ('Running','Succeeded') or time.monotonic()>=deadline:
                    raise RuntimeError('case-invalid: original Codex run did not settle normally before review')
                time.sleep(.25)
        except (RuntimeError,OSError,ValueError,KeyError,StopIteration) as exc:
            evidence['error']=str(exc)
            raise RuntimeError(f'natural-idle preflight failed: {exc}') from exc
        finally:
            with open(destination,'w',opener=lambda path,flags:os.open(path,flags,0o600)) as output:
                output.write(json.dumps(evidence,indent=2,sort_keys=True)+'\n')

    def failure_console_snapshot(self):
        """Retain the original console's public output even if full after-recording failed."""
        evidence={}
        try:
            path=self.root/'ui-console-before.json'
            if path.exists():
                terminal=json.loads(path.read_text())['terminal']
            else:
                seeds=json.loads((self.root/'seeds.json').read_text())['items']
                seed=next(row for row in seeds if row['state']=='console')
                consoles=[row['agent']['console']['id'] for row in seed['verified_agents']
                          if row['agent']['id']==seed['response']['data']['agent']['id'] and row['agent'].get('console')]
                if len(consoles)!=1:
                    raise RuntimeError('original console identity is unavailable')
                terminal=consoles[0]
            evidence['terminal']=terminal
            code,output=self.call('env','cagents','--no-start','--json','terminal','snapshot',terminal,
                                  timeout=20,check=False)
            evidence.update(exit=code,output=output)
        except (OSError,RuntimeError,ValueError,KeyError,StopIteration) as exc:
            evidence['error']=str(exc)
        (self.root/'logs/failure-console-snapshot.json').write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')

    def require_active_working(self):
        output=self.root/'logs/pre-update-working.json'
        evidence={}
        try:
            before=json.loads((self.root/'records/before/snapshot.json').read_text())
            seed=seeded_codex(self.root)
            require_seeded_codex(seed,before['agents'][seed['agent_id']])
            agent=self.agent_record(seed['agent_id'])
            _,terminals=self.cli('--no-start','terminal','list','--all')
            events=[json.loads(line) for line in (self.root/'logs/codex-provider.jsonl').read_text().splitlines() if line]
            evidence.update(agent=agent,terminals=terminals,fixture_events=events)
            evidence['active']=active_working_contract(before,[agent],
                terminals['data'].get('proof'),events,seed['agent_id'])
            evidence['valid']=True
        except (RuntimeError,OSError,ValueError,KeyError,TypeError) as exc:
            evidence.update(valid=False,error=str(exc))
            raise RuntimeError(f'working-case preflight failed: {exc}') from exc
        finally:
            output.write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')

    def mapped(self):
        _, output = self.call('wm', '-j', 'windows', timeout=20)
        windows = json.loads(output)
        slots = {}
        for window in windows:
            if 'cagents' not in (window.get('app_id') or '').lower() and 'ceditor' not in (window.get('app_id') or '').lower():
                continue
            try:
                argv = Path(f'/proc/{window["pid"]}/cmdline').read_bytes().decode().split('\0')
            except OSError:
                continue
            slot = 'ceditor' if 'ceditor' in (window.get('app_id') or '').lower() else 'main'
            if '--window' in argv:
                slot = argv[argv.index('--window')+1]
            # Relaunched windows name the main window explicitly
            # (instance::PRIMARY_WINDOW); it is the same window and store.
            if slot == 'primary':
                slot = 'main'
            if slot in slots:
                raise RuntimeError(f'more than one mapped window for {slot}')
            slots[slot] = window
        return slots

    def open_windows(self, slots):
        # Open each window once the previous one has mapped. With an
        # incompatible update staged, `cagents ui` launches milliseconds apart
        # race each other's startup, and the later one refuses to start.
        for index, slot in enumerate(slots):
            self.call('launch', slot)
            self.wait_windows(slots[:index+1])

    def wait_windows(self, required, timeout=60, version=None):
        deadline = time.monotonic()+timeout
        while time.monotonic() < deadline:
            slots = self.mapped()
            if all(name in slots for name in required):
                if version is None:
                    return slots
                try:
                    expected = self.root/'home/.local/share/cagents-install/versions'/version/'bin/cagents-ui'
                    if all(Path(os.readlink(f'/proc/{slots[name]["pid"]}/exe')) == expected for name in required):
                        return slots
                except OSError:
                    pass
            time.sleep(1)
        raise RuntimeError(f'windows did not map on {version or "the desktop"}: wanted {required}, saw {list(slots)}')

    def observe(self, output, shots=None):
        observed = {}
        for slot, window in sorted(self.mapped().items()):
            self.call('wm', 'action', 'focus-window', '--id', window['id'])
            _, text = self.call('drive', '--json', 'observe', '--no-text', timeout=30)
            evidence = json.loads(text)
            if evidence['window']['id'] != window['id']:
                raise RuntimeError(f'observe selected the wrong window for {slot}')
            observed[slot] = evidence
            if shots:
                self.save_observed_shot(f'{shots}-{slot}', evidence)
        Path(output).write_text(json.dumps(observed, indent=2, sort_keys=True)+'\n')
        return observed

    def save_observed_shot(self, name, observation):
        self.call('shot', name, '--frame', observation['frame'], timeout=45)

    def park_pointer(self, *, check=True):
        # The following observation has its own settle check. There is no
        # tooltip to read at this position.
        self.call('drive', 'hover', '850,750', '--settle', '0', timeout=30, check=check)

    def observe_window(self, window):
        """Focuses WINDOW and observes its text, or None if another was observed."""
        self.call('wm', 'action', 'focus-window', '--id', window['id'])
        return self.observe_focused_window(window)

    def observe_focused_window(self, window, *, with_text=True):
        args = () if with_text else ('--no-text',)
        _, text = self.call('drive', '--json', 'observe', *args, timeout=30)
        observation = json.loads(text)
        observed = observation['window']
        return observation if observed['id'] == window['id'] and observed.get('focused') else None

    def verify_bundled_ceditor(self, version):
        """Launch through the installed command and check the window and matched service."""
        root, prefix, selected = private_candidate(self.root, version)
        if (prefix/'current').resolve(strict=True) != selected:
            raise RuntimeError(f'Ceditor rehearsal requires {version} to be the selected installation')
        bin_dir = selected/'bin'
        public = root/'home/.local/bin'
        cli = (public/'cagents').resolve(strict=True)
        if cli != bin_dir/'cagents':
            raise RuntimeError('the public Cagents command does not select the matched CLI')
        for name in ('cagents', 'ceditor'):
            _, reported = self.call('env', public/name, '--version', timeout=20)
            if reported.splitlines() != [f'{name} {version}']:
                raise RuntimeError(f'the public {name} command does not report {version}')
        owner = daemon_owner(root)
        if owner is None:
            raise RuntimeError('no serving daemon before launching bundled Ceditor')

        self.call('ceditor', 'start-installed', timeout=90)
        window = self.mapped().get('ceditor')
        observation = self.observe_window(window) if window else None
        if not observation or observation.get('painted') is not True:
            raise RuntimeError('the bundled Ceditor window was not observed on the desktop')
        editor = Path(f'/proc/{window["pid"]}/exe').readlink()
        if editor != bin_dir/'ceditor':
            raise RuntimeError(f'the public Ceditor launcher opened {editor}, outside the selected build')
        _, serving = self.cli('--no-start', 'daemon', 'status')
        data = serving.get('data', {})
        daemon = Path(f'/proc/{owner[0]}/exe').readlink()
        if (daemon_owner(root) != owner or daemon != bin_dir/'cagentsd'
                or data.get('running') is not True or data.get('daemon_version') != version):
            raise RuntimeError(f'bundled Ceditor did not leave the matched {version} daemon serving')

        self.save_observed_shot('after-ceditor', observation)
        evidence = {'version': version, 'cli_executable': str(cli), 'ceditor_executable': str(editor),
                    'daemon_executable': str(daemon), 'daemon_identity': owner, 'window': observation}
        output = root/'records/after/bundled-ceditor.json'
        output.write_text(json.dumps(evidence, indent=2, sort_keys=True)+'\n')
        self.notes.append(f'bundled Ceditor {version} opened with its matched CLI and serving daemon: {output}')

    HEADER = {'row': 21, 'step': 24, 'span': 420, 'right': 120}

    @staticmethod
    def image_key(path):
        if not isinstance(path, str) or not path:
            return None
        try:
            from PIL import Image
            with Image.open(path) as image:
                return frame_key(image)
        except (ImportError, OSError, TypeError):
            return None

    def ocr_frame_key(self, observation):
        # An accessibility observation can change even when pixels don't.
        if observation.get('source') == 'ocr':
            return observation.get('frame_key') or self.image_key(observation.get('frame'))
        return None

    def header_positions(self, observation, step, span, right):
        width = observation['window']['size'][0]
        return range(width-right, max(width-right-span, 0), -step)

    @staticmethod
    def blank_header_positions(observation, row, positions):
        """Find positions with no painted control in a full-size Cagents header."""
        window, output = observation['window'], observation.get('output', {})
        if (window.get('app_id') != 'dev.cagents.Cagents' or observation.get('painted') is not True
                or output.get('scale') != 1 or window.get('size') != [output.get('width'), output.get('height')]):
            return set()
        try:
            from PIL import Image
            with Image.open(observation['frame']) as image:
                if image.mode != 'RGB' or image.size != tuple(window['size']):
                    return set()
                # The settled update and notices controls always paint a
                # centered icon in a 30 px target (ui_controls::IconButton).
                # A uniform rectangle covering that target and its neighbors
                # cannot contain either control. Other layouts use the scan.
                return {x for x in positions if 32 <= x < image.width-32
                        and 15 <= row < image.height-15
                        and all(low == high for low, high in
                                image.crop((x-32, row-15, x+33, row+16)).getextrema())}
        except (ImportError, KeyError, OSError, TypeError):
            return set()

    def header_observations(self, window, observation, row, positions):
        """Move over every header position, reusing OCR for identical frames."""
        key = self.ocr_frame_key(observation) if self.fast_native else None
        known = {key: observation} if key is not None else {}
        for x in positions:
            result = (self.try_native_observation('header-hover', window['id'], x, row, *known)
                      if known and self.fast_native else None)
            if result is None:
                self.call('drive', 'hover', f'{x},{row}', timeout=30)
                observation = self.observe_focused_window(window)
            else:
                _, observation = result
                if observation is not None and 'runs' not in observation:
                    yield x, known[observation['frame_key']]
                    continue
            if observation is None:
                yield x, None
                return
            # Opening a notices popover can overwrite the driver's frame
            # before the caller requests the next header position.
            if self.fast_native and (key := self.ocr_frame_key(observation)) is not None:
                known[key] = observation
            else:
                known.clear()
            yield x, observation

    def settled_header_observations(self, window, observation, row, positions):
        # A missing accessibility tree is normal for older installed builds.
        # Where one answers, keep observing it at every position.
        deferred = (self.blank_header_positions(observation, row, positions)
                    if observation.get('source') == 'ocr' else set())
        if len(deferred) == len(positions):
            # A real header also paints its other toolbar controls.
            deferred.clear()
        yield from self.header_observations(window, observation, row, (x for x in positions if x not in deferred))
        if not deferred:
            return
        self.park_pointer()
        final = self.observe_focused_window(window)
        if final is None:
            yield None, None
        elif final.get('source') != 'ocr' or self.blank_header_positions(final, row, deferred) != deferred:
            # Revisit the skipped positions when controls change or the
            # accessibility tree supplies current labels.
            yield from self.header_observations(window, final, row, (x for x in positions if x in deferred))

    def header_offers_update(self, version):
        """Before an in-app update, finds the main window's update control by
        the same hover scan inspect_header uses afterwards, so that finding
        no failure there means something. Returns the tooltip it read."""
        window = self.mapped()['main']
        observation = self.observe_window(window)
        if observation is not None:
            row = self.HEADER['row']
            positions = self.header_positions(observation, self.HEADER['step'], self.HEADER['span'], self.HEADER['right'])
            for _, observation in self.header_observations(window, observation, row, positions):
                if observation is None:
                    break
                words = ' '.join(run.get('text','') for run in observation.get('runs',[]))
                if visible_phrase(words, 'Update to') and version in words:
                    self.park_pointer(check=False)
                    return words
        self.park_pointer(check=False)
        self.errors.append(f'the header scan found no control offering {version} before the update, '
                           'so finding no failure there afterwards would prove nothing')
        return None

    def inspect_header(self, slot, window, *, row=HEADER['row'], step=HEADER['step'], span=HEADER['span'],
                       right=HEADER['right'], shot='after-update-header', any_error=True, painted_icons=False):
        """Hovers each place a control can sit in WINDOW's header, right to
        left from just before the window controls, and reads what it says.

        The update control's label ("Update failed: …") and the notices
        control's ("Notices: something failed") are tooltips only; a notices
        control is also opened, and its popover read, then closed.
        """
        evidence = {'observed': False, 'controls': [], 'updated': False}
        observation = self.observe_window(window)
        if observation is None:
            return evidence
        evidence['observed'] = True
        seen = set()
        positions = self.header_positions(observation, step, span, right)
        scan = self.settled_header_observations if painted_icons else self.header_observations
        for x, observation in scan(window, observation, row, positions):
            if observation is None:
                evidence['observed'] = False
                break
            words = ' '.join(run.get('text','') for run in observation.get('runs',[]))
            problem = header_problem(words)
            if problem is None or problem in seen:
                continue
            seen.add(problem)
            control = {'x': x, 'problem': problem, 'words': words}
            if problem in NOTICES_CONTROL:
                self.call('drive', 'click', f'{x},{row}', '--settle', '0', timeout=30)
                # Away from the control, its tooltip goes and only an open
                # popover still shows the heading; it must open and then close.
                self.park_pointer()
                opened = self.observe_window(window)
                popover = ' '.join(run.get('text','') for run in (opened or {}).get('runs',[]))
                control['popover'] = popover
                self.call('drive', 'key', 'Escape', '--settle', '0', timeout=30)
                closed = self.observe_window(window)
                after = ' '.join(run.get('text','') for run in (closed or {}).get('runs',[]))
                if (opened is None or closed is None or not visible_phrase(popover, 'Notices')
                        or visible_phrase(after, 'Notices')):
                    control['unread'] = True
                    evidence['observed'] = False
                control['problem'] = notices_problem(words, popover, self.update_version, any_error=any_error)
                evidence['updated'] = evidence['updated'] or bool(shown_update_outcome(
                    {slot: {'runs': [{'text': popover}]}}, self.update_version)[1])
            evidence['controls'].append(control)
        self.park_pointer(check=False)
        self.call('shot', f'{shot}-{slot}', timeout=45, check=False)
        return evidence

    def update_worker_running(self):
        """Whether this private user's `cagents update-worker` still runs."""
        for entry in Path('/proc').iterdir():
            if not entry.name.isdigit():
                continue
            try:
                argv = (entry/'cmdline').read_bytes().split(b'\0')
                executable = os.readlink(entry/'exe')
            except OSError:
                continue
            if b'update-worker' in argv[1:2] and executable.startswith(str(self.root)+'/'):
                return True
        return False

    def watch_shown_update(self, version, *, settle=12, limit=180, name='update-shown', any_error=True):
        """Watches every reopened window until the update has settled, and
        fails the rehearsal if any of them shows the update as failed.

        A window reads the update's status once as it starts and again only
        while the job is still running, so a status it misread while OLD's
        worker was still verifying stays on screen (#3877). An error notice
        stays until dismissed; the success confirmation lasts six seconds,
        so it is recorded when seen but not required. Watching goes on until
        the worker's job is terminal and SETTLE seconds have passed.

        This watch cannot be expected to see that confirmation, so its absence
        is no evidence. A reopened window records it as the job turns
        Complete, as a notice whose text is painted only in the notices
        popover or tooltip. Its six seconds count down while the window is
        focused, and every round here focuses each window in turn to read it.
        The popovers are opened only once the job has settled, by which time
        the rounds have spent each window's six seconds.
        """
        self.update_version = version
        output = self.root/f'records/after/{name}.json'
        output.parent.mkdir(parents=True, exist_ok=True)
        rounds, failed, updated, unobserved, headers = [], {}, set(), set(), {}
        deadline = time.monotonic()+limit
        settled_at = None
        while time.monotonic() < deadline:
            status, _ = update_status(self.root)
            phase = (status or {}).get('phase')
            working = self.update_worker_running()
            observations = {}
            mapped = {slot: window for slot, window in self.mapped().items() if slot != 'ceditor'}
            for slot, window in sorted(mapped.items()):
                observation = self.observe_window(window)
                if observation is None:
                    unobserved.add(slot)
                else:
                    observations[slot] = observation
            shown_failed, shown_updated = shown_update_outcome(observations, version)
            rounds.append({'at': time.time(), 'phase': phase, 'worker': working, 'failed': shown_failed, 'updated': shown_updated,
                           'words': {slot: ' '.join(row.get('text','') for row in observation.get('runs',[]))
                                     for slot, observation in observations.items()}})
            for slot, phrase in shown_failed.items():
                failed.setdefault(slot, phrase)
            updated.update(shown_updated)
            if failed:
                for slot in failed:
                    self.call('shot', f'after-{name}-failed-{slot}', timeout=45, check=False)
                break
            # OLD's worker may record Failed before it verifies the reopened
            # windows' service, so a terminal phase alone is not settled.
            terminal = phase in ('Complete', 'Failed', 'Cancelled') and not working
            if terminal and settled_at is None:
                settled_at = time.monotonic()
            if settled_at is not None and time.monotonic()-settled_at >= settle:
                break
            time.sleep(.5)
        else:
            self.errors.append(f'the update job never settled within {limit:.0f} s of the windows reopening')
        if not failed:
            # Neither the update control's label nor the notices are on the
            # screen until hovered or opened, so read each header control.
            # These released builds bundle both centered glyphs. Leave older
            # theme-dependent icons and incomplete updates to the full scan.
            version_match = re.fullmatch(r'0\.2\.(\d+)(?:[+-][\w.+-]+)?', version)
            painted_icons = (version_match is not None and int(version_match[1]) >= 3
                             and not update_completed(self.root, version))
            for slot, window in sorted(self.mapped().items()):
                if slot == 'ceditor':
                    continue
                headers[slot] = self.inspect_header(slot, window, shot=f'after-{name}-header', any_error=any_error,
                                                    painted_icons=painted_icons)
                problem = next((row for row in headers[slot]['controls'] if row['problem']), None)
                if problem:
                    failed[slot] = problem['problem']
                    self.call('shot', f'after-{name}-failed-{slot}', timeout=45, check=False)
                updated.update([slot] if headers[slot]['updated'] else [])
                if not headers[slot]['observed']:
                    unobserved.add(slot)
        for slot in sorted(unobserved):
            self.errors.append(f'the reopened {slot} window could not be observed; its update outcome is unknown')
        output.write_text(json.dumps({'version': version, 'failed': failed, 'updated': sorted(updated),
                                      'unobserved': sorted(unobserved), 'headers': headers,
                                      'rounds': rounds}, indent=2, sort_keys=True)+'\n')
        for slot, phrase in sorted(failed.items()):
            self.errors.append(f'the reopened {slot} window shows "{phrase}"; see {output}')
        return failed, sorted(updated)

    def close_everything(self, slots):
        """Closes the windows and stops the daemon; returns which processes ended."""
        windows = self.mapped()
        closed = {slot: process_identity(windows[slot]['pid']) for slot in slots if slot in windows}
        owner = daemon_owner(self.root)
        for slot in slots:
            if slot in windows:
                self.call('wm','action','close-window','--id',windows[slot]['id'])
        # An unmapped window's process may still run and take the relaunch
        # over its activation socket, so wait for the processes themselves.
        deadline = time.monotonic()+30
        while set(slots) & self.mapped().keys() or any(
                identity and process_identity(identity[0]) == identity for identity in closed.values()):
            if time.monotonic() >= deadline:
                raise RuntimeError('the windows did not close')
            time.sleep(.2)
        self.call('stop-daemon',timeout=45)
        deadline = time.monotonic()+20
        while owner and process_identity(owner[0]) == owner:
            if time.monotonic() >= deadline:
                raise RuntimeError("the daemon did not exit after it was stopped")
            time.sleep(.2)
        return closed, owner

    def restart_after_update(self, version, slots, *, settle=12):
        """Closes every window, stops NEW's daemon and reopens the windows,
        as after a reboot, and requires the update to read Complete.

        A window that hid OLD's Failed record only while the daemon it saw
        finish the update was serving shows the failure again here (#3877).
        After a restart nothing excuses that record: NEW has had its chance
        to settle it, so the status must be Complete with no refusal, even
        when no window's words are matched as a failure.
        """
        started = time.monotonic()
        errors = len(self.errors)
        before, _ = update_status(self.root)
        closed, owner = self.close_everything(slots)
        self.open_windows(slots)
        reopened = self.wait_windows(slots,timeout=60,version=version)
        if any(process_identity(reopened[slot]['pid']) == identity for slot, identity in closed.items()):
            self.errors.append('a window reopened in the process that saw the update finish, not after a restart')
        _, serving = self.cli('--no-start','daemon','status',check=False)
        successor = daemon_owner(self.root)
        if (serving.get('data',{}).get('running') is not True or serving.get('data',{}).get('daemon_version') != version
                or not successor or successor == owner):
            self.errors.append(f'a fresh NEW {version} daemon is not serving after the restart following the update')
        # Stopping the daemon ends its terminals, as a reboot does, and the
        # windows rightly say so; only what they say of the update counts.
        failed, updated = self.watch_shown_update(version,settle=settle,name='update-shown-after-restart',
                                                  any_error=False)
        shown = json.loads((self.root/'records/after/update-shown-after-restart.json').read_text())
        for slot, header in sorted(shown['headers'].items()):
            for control in header['controls']:
                if control.get('popover') and not control['problem'] and first_visible(control['words'], NOTICES_FAILED):
                    self.notes.append(f'after the restart the {slot} window holds errors not about the update: '
                                      +control['popover'][:400])
        after, _ = update_status(self.root)
        phases = [(row or {}).get('phase') for row in (before, after)]
        self.errors += [f'after the restart following the update, {reason}'
                        for reason in update_completed(self.root, version)]
        self.notes.append(f'update status across the restart after the update: {phases[0]} -> {phases[1]}')
        self.steps.append({'command':['restart-after-update'],'seconds':round(time.monotonic()-started,3),
                           'exit':int(len(self.errors) > errors),
                           'output':json.dumps({'phases':phases,'failed':failed,'updated':updated,
                                                'daemon':[owner,successor],'windows':closed})})

    def focus_seeded_card(self, slot, window, title, card_id, channel_id):
        self.call('wm','action','focus-window','--id',window['id'])
        # The published app debounces navigation saves for one second.
        for attempt,persistence_wait in enumerate((3,3,15)):
            observation = self.observe_focused_window(window)
            if observation is None:
                raise RuntimeError(f'channel navigation selected the wrong window for {slot}')
            # A channel click can retain the terminal this test focused.
            # Once the correct channel is showing, use its exact pane order.
            try:
                pane = pane_number_in_channel(self.root,slot,card_id,channel_id) if attempt else None
            except (sqlite3.Error, OSError):
                pane = None
            if pane is not None:
                self.call('drive','key',f'alt+{pane}')
            else:
                reference = sidebar_channel_ref(observation,title)
                code, output = self.call('drive','click','--stale-ok',reference,'--settle','0',timeout=30,check=False)
                if code:
                    if 'no such reference' in output:
                        continue
                    raise RuntimeError(f'channel click for {slot} failed: {output[-1500:]}')
            self.park_pointer()
            # A row can move between OCR and the click. Give persistence time
            # to record the selected card before locating the row again.
            settle = time.monotonic()+persistence_wait
            while True:
                try:
                    if focused_card_in_channel(self.root,slot,card_id,channel_id):
                        return True
                except (sqlite3.Error, OSError):
                    pass
                if time.monotonic()>=settle:
                    break
                if self.observe_focused_window(window,with_text=False) is None:
                    raise RuntimeError(f'channel navigation lost focus for {slot}')
        return False

    def capture_chats(self, side, *, baseline='before', source_version=None):
        """Exercise the seeded chats themselves, preserving UUID-bound evidence."""
        seeds = json.loads((self.root/'seeds.json').read_text())['items']
        targets = [item for item in seeds if item['state'] in ('named-chat','codex-chat')]
        if not targets or not any(item['state']=='named-chat' for item in targets):
            raise RuntimeError('the seeded Claude chat identity is unavailable for native evidence')
        _, response = self.cli('--no-start','channel','list')
        channels = response['data']['channels']
        originals = (json.loads((self.root/f'ui-chats-{baseline}.json').read_text())
                     if side != 'before' else [])
        snapshots = ([json.loads((self.root/'records'/name/'snapshot.json').read_text())
                      for name in (baseline,'after')] if side != 'before' else None)
        evidence = []
        for item in targets:
            original = item['response']['data']['agent']
            current = self.agent_record(original['id'])['agent']
            channel_id = original['placement']['Channel']
            if (current['placement'] != original['placement']
                    or current['spec']['target']['repository'] != original['spec']['target']['repository']):
                raise RuntimeError(f'seeded chat {original["id"]} changed its canonical placement')
            chat = current['session']['Chat']
            provider = original['spec']['provider'].lower()
            if chat['launch']['provider'] != original['spec']['provider']:
                raise RuntimeError('seeded chat changed provider')
            channel = next(row for row in channels if row['id']==channel_id)
            title = channel['title']
            if not title or sum(row['title']==title for row in channels) != 1:
                raise RuntimeError(f'canonical chat channel {channel_id} has no unique visible label')
            windows = self.mapped()
            if not {'main','second'} <= windows.keys():
                raise RuntimeError('both native windows are required for chat evidence')
            for slot, window in sorted(windows.items()):
                if slot not in ('main','second'):
                    continue
                if not self.focus_seeded_card(slot,window,title,original['id'],channel_id):
                    self.call('shot',f'{side}-{provider}-{slot}-selection-failed',timeout=45,check=False)
                    raise RuntimeError(f'{slot} did not focus exact seeded {provider} card {original["id"]}')
                previous = None
                if side != 'before':
                    previous = next(view for view in originals
                                    if view['agent']==original['id'] and view['slot']==slot)
                original_session = previous['selection']['session'] if previous else None
                required_thread = original_session['launch']['session_id'] if original_session else None
                _, status = self.cli('--no-start','agent','status',original['id'])
                actual_agent = status['data']['agent']
                actual = status['data']['agent']['session']['Chat']
                if actual['id'] != chat['id'] or actual['launch']['provider'] != chat['launch']['provider']:
                    raise RuntimeError('opening a seeded chat allocated a different session')
                if original_session and actual['id'] != original_session['id']:
                    raise RuntimeError('the restored card changed its original chat session')
                expected = actual
                projection = None
                if snapshots:
                    projection = records.paused_history_projection(*snapshots,previous['selection']['session'])
                    if projection is not None:
                        expected = projection
                        self.observe_paused(window,f'{side}-{provider}-{slot}')
                deadline = time.monotonic()+15
                selected = None
                while time.monotonic()<deadline:
                    try:
                        selected = selected_chat(self.root,slot,original['id'],channel_id,expected,required_thread,
                                                 source_version=source_version)
                    except (sqlite3.Error, OSError):
                        selected = None
                    if selected:
                        break
                    time.sleep(.1)
                if not selected:
                    self.call('shot',f'{side}-{provider}-{slot}-selection-failed',timeout=45,check=False)
                    raise RuntimeError(f'{slot} did not focus exact seeded {provider} card {original["id"]}')
                if any(view['agent']==original['id']
                       and view['selection']['session']['launch']['session_id'] != selected['session']['launch']['session_id']
                       for view in evidence):
                    raise RuntimeError('two windows disagree on the exact seeded provider thread')
                _, status = self.cli('--no-start','agent','status',original['id'])
                settled = status['data']['agent']['session']['Chat']
                if (settled['id'] != actual['id'] or settled.get('proof') != actual.get('proof')
                        or (provider == 'codex' and required_thread is not None and projection is None
                            and settled['launch'].get('session_id') != required_thread)
                        or (projection is not None and status['data']['agent'] != actual_agent)
                        or selected_chat(self.root,slot,original['id'],channel_id,expected,required_thread,
                                         source_version=source_version) is None):
                    raise RuntimeError('seeded chat ownership or thread changed during native capture')
                # The store proves the exact selection. Retain the painted
                # window itself as evidence without recognizing its text again.
                _, observed = self.call('drive','--json','observe','--no-text',timeout=30)
                observation = json.loads(observed)
                if (observation['window']['id'] != window['id'] or not observation.get('painted')
                        or observation['window'].get('focused') is False):
                    raise RuntimeError(f'chat observation selected the wrong window for {slot}')
                shot = f'{side}-{provider}-{slot}'
                self.save_observed_shot(shot, observation)
                evidence.append({'provider':provider,'slot':slot,'agent':original['id'],
                                 'selection':selected,'navigation_label':title,
                                 'observation':observation,'shot':f'shots/{shot}.webp'})
        (self.root/f'ui-chats-{side}.json').write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')
        return evidence

    def observe_paused(self, window, label):
        deadline = time.monotonic()+30
        reconnected = False
        observations = []
        while time.monotonic()<deadline:
            _, text = self.call('drive','--json','observe',timeout=30)
            observed = json.loads(text)
            observations.append(observed)
            if observed['window']['id'] != window['id']:
                raise RuntimeError('paused history observation selected another window')
            words = ' '.join(row.get('text','') for row in observed.get('runs',[]))
            if (observed.get('painted') and visible_phrase(words,'Resume conversation')
                    and visible_phrase(words,'Paused after an incomplete update')):
                (self.root/'logs'/f'{label}-history.json').write_text(json.dumps({
                    'reconnected':reconnected,'observations':observations},indent=2)+'\n')
                return
            buttons = [row for row in observed.get('runs',[]) if row.get('text','').strip().lower()=='reconnect'
                       and row.get('x',0)>260]
            if len(buttons)==1 and not reconnected:
                self.call('drive','click','--stale-ok',buttons[0]['ref'],timeout=30)
                reconnected = True
            time.sleep(.2)
        (self.root/'logs'/f'{label}-history-failed.json').write_text(json.dumps(observations,indent=2)+'\n')
        self.call('shot',f'{label}-history-failed',timeout=45,check=False)
        raise RuntimeError('paused history did not show its recovery explanation and Resume control')

    def capture_console(self, side):
        """Select the seeded console by canonical identity in both windows."""
        seed = next((item for item in json.loads((self.root/'seeds.json').read_text())['items']
                     if item['state']=='console'),None)
        if seed is None:
            return
        agent = seed['response']['data']['agent']
        status = self.agent_record(agent['id'])
        console = status['agent'].get('console')
        if not console or status['state'] != 'Running' or not status.get('run'):
            raise RuntimeError('the seeded console is not Running with a live run')
        original = (json.loads((self.root/'ui-console-before.json').read_text()) if side=='after' else None)
        if original and (status['run'] != original['run'] or console['id'] != original['terminal']):
            raise RuntimeError('the update replaced the console run or terminal identity')
        _, response = self.cli('--no-start','channel','list')
        channel_id = status['agent']['placement']['Channel']
        title = next(row['title'] for row in response['data']['channels'] if row['id']==channel_id)
        views = []
        for slot, window in sorted(self.mapped().items()):
            if slot not in ('main','second'):
                continue
            if not self.focus_seeded_card(slot,window,title,agent['id'],channel_id):
                raise RuntimeError(f'{slot} did not select the original console pane')
            database = window_store(self.root, slot)
            deadline = time.monotonic()+15
            selected = None
            while time.monotonic()<deadline:
                with closing(sqlite3.connect(database.as_uri()+'?mode=ro',uri=True,timeout=1)) as db:
                    db.execute('PRAGMA query_only=ON')
                    selected = db.execute(
                        'SELECT c.workspace_id,c.card_id,t.terminal_id FROM cards c '
                        'JOIN workspaces w ON w.workspace_id=c.workspace_id '
                        'JOIN terminal_recipes t ON t.card_id=c.card_id '
                        'WHERE c.card_id=? AND w.focused_card_id=c.card_id AND c.kind_tag=? '
                        'AND c.existence_json=? AND t.terminal_id=?',
                        [agent['id'],'terminal','"open"',console['id']]).fetchone()
                    if selected:
                        active = db.execute('SELECT value FROM metadata WHERE key=?',
                                            [f'workspace:{selected[0]}:navigation:active_thread']).fetchone()
                        if not active or json.loads(active[0]) != channel_id:
                            selected = None
                if selected:
                    break
                time.sleep(.1)
            if not selected:
                raise RuntimeError(f'{slot} did not select the original console pane')
            _, text = self.call('drive','--json','observe','--no-text',timeout=30)
            observed = json.loads(text)
            if (observed['window']['id'] != window['id'] or not observed.get('painted')
                    or observed['window'].get('focused') is False):
                raise RuntimeError('console capture did not show the focused native window')
            shot = f'{side}-console-{slot}'
            self.save_observed_shot(shot, observed)
            views.append({'slot':slot,'selection':selected,'observation':observed,
                          'shot':f'shots/{shot}.webp'})
        if len(views)!=2:
            raise RuntimeError('both windows are required for console evidence')
        result = {'agent':agent['id'],'terminal':console['id'],'run':status['run'],'state':status['state'],'views':views}
        (self.root/f'ui-console-{side}.json').write_text(json.dumps(result,indent=2,sort_keys=True)+'\n')

    def watch_checkpoint(self, on_drain=None):
        """Record the checkpoint's and the update's phases as they change.

        ON_DRAIN runs, in its own thread, the first time the update is seen
        waiting for turns to finish. Who holds the daemon lock is recorded
        too, so queued work can be placed before or after the handover.
        """
        import hashlib
        import threading
        self.checkpoint_stop = threading.Event()
        self.checkpoint_observations = []
        self.update_phases = []
        self.daemon_owners = []
        self.drain_threads = []
        def watch_owner():
            now = time.time()
            identity = daemon_owner(self.root)
            pid = identity[0] if identity else None
            current = self.daemon_owners[-1] if self.daemon_owners else None
            if current and (current['pid'],current['start_ticks']) == (pid,identity[1] if identity else None):
                current['last_seen'] = now
                return
            try:
                executable = os.readlink(f'/proc/{pid}/exe') if pid else None
            except OSError:
                executable = None
            self.daemon_owners.append({'pid':pid,'start_ticks':identity[1] if identity else None,
                                       'executable':executable,'first_seen':now,'last_seen':now})
        def watch_status():
            status = self.root/'home/.local/share/cagents-install/.update/status.json'
            try:
                phase = json.loads(status.read_bytes())['phase']
            except FileNotFoundError:
                phase = 'absent'
            except (OSError,ValueError,KeyError,TypeError):
                return
            if not self.update_phases or self.update_phases[-1]['phase']!=phase:
                self.update_phases.append({'time':time.time(),'phase':phase})
                if phase=='WaitingForIdle' and on_drain and not self.drain_threads:
                    thread = threading.Thread(target=on_drain,daemon=True)
                    self.drain_threads.append(thread)
                    thread.start()
        def watch():
            path = self.root/'home/.local/share/cagents/daemon-upgrade/daemon-upgrade.json'
            previous = None
            while not self.checkpoint_stop.is_set():
                watch_status()
                watch_owner()
                try:
                    raw = path.read_bytes()
                    phase = json.loads(raw)['phase']
                    digest = hashlib.sha256(raw).hexdigest()
                except FileNotFoundError:
                    raw, phase, digest = None,'absent',None
                except (OSError,ValueError,KeyError):
                    self.checkpoint_stop.wait(.02)
                    continue
                observed = phase,digest
                if observed!=previous:
                    self.checkpoint_observations.append({'time':time.time(),'phase':phase,'sha256':digest})
                    previous = observed
                copy = self.root/'logs/checkpoint-first-prepared.json'
                if phase=='Prepared' and not copy.exists():
                    copy.write_bytes(raw)
                self.checkpoint_stop.wait(.02)
        self.checkpoint_thread = threading.Thread(target=watch,daemon=True)
        self.checkpoint_thread.start()

    def finish_checkpoint_watch(self):
        if not hasattr(self,'checkpoint_stop'):
            return
        self.checkpoint_stop.set()
        self.checkpoint_thread.join(2)
        for thread in self.drain_threads:
            thread.join(queued.HELD_SEND_SECONDS+15)
            if thread.is_alive():
                self.errors.append('queued work: the prompt sent during the drain was still being sent when '
                                   'the update ended')
        (self.root/'logs/checkpoint-observations.json').write_text(json.dumps(self.checkpoint_observations,indent=2)+'\n')
        (self.root/'logs/update-phases.json').write_text(json.dumps(self.update_phases,indent=2)+'\n')
        (self.root/'logs/daemon-owners.json').write_text(json.dumps(self.daemon_owners,indent=2)+'\n')

    def reopen_existing_only(self, version):
        self.call('record','existing-only-before',timeout=150)
        before=json.loads((self.root/'records/existing-only-before/snapshot.json').read_text())
        activity_before=provider_activity(self.root)
        windows=self.mapped()
        for slot in ('main','second'):
            self.call('wm','action','close-window','--id',windows[slot]['id'])
        old={row['pid']:row['start_ticks'] for row in before['processes']
             if row.get('executable')==str(self.root/f'home/.local/share/cagents-install/versions/{version}/bin/cagents-ui')}
        deadline=time.monotonic()+30
        while time.monotonic()<deadline:
            alive=False
            for pid,start in old.items():
                try:
                    stat=Path(f'/proc/{pid}/stat').read_text().rsplit(')',1)[1].split()
                    alive |= int(stat[19])==start and stat[0] not in ('Z','X')
                except (OSError,ValueError,IndexError):
                    pass
            if not alive and not {'main','second'} & self.mapped().keys():
                break
            time.sleep(.1)
        else:
            raise RuntimeError('ordinary UI processes did not close before existing-only relaunch')
        for slot in ('main','second'):
            self.call('launch','--restore-existing-only',slot)
        self.wait_windows(['main','second'],version=version)
        self.capture_chats('existing-only')
        self.call('record','existing-only-after',timeout=150)
        after=json.loads((self.root/'records/existing-only-after/snapshot.json').read_text())
        activity_after=provider_activity(self.root)
        result=existing_only_contract(before,after,activity_before,activity_after,
            self.root/f'home/.local/share/cagents-install/versions/{version}')
        self.call('compare','existing-only-before','existing-only-after',timeout=30)
        result['records']={'before':'records/existing-only-before/snapshot.json',
                           'after':'records/existing-only-after/snapshot.json'}
        result['views']={'before':'ui-chats-after.json','after':'ui-chats-existing-only.json'}
        (self.root/'existing-only.json').write_text(json.dumps(result,indent=2,sort_keys=True)+'\n')

    def private_processes(self, after_intentional_stop=False):
        flags=['--after-intentional-stop'] if after_intentional_stop else []
        _, output=self.call('env','/usr/bin/python3',Path(__file__).with_name('rehearse_update_records.py'),
                           'private-processes',self.root,*flags)
        return json.loads(output)

    def type_terminal_probe(self, selected, probe, token, receipt, evidence, save):
        """Submit native text and Return separately; retain evidence before cleanup."""
        evidence.update(token=token,shell_probe=probe,typed_command=probe['command'])
        save()
        def capture(name):
            captured={}
            for noun,args in [('snapshot',('terminal','snapshot',selected['terminal_id'])),
                              ('show',('terminal','show',selected['terminal_id'])),
                              ('status',('daemon','status'))]:
                try:
                    code,value=self.cli('--no-start',*args,check=False)
                    captured[noun]={'exit':code,'value':value}
                except Exception as error:
                    captured[noun]={'error':repr(error)}
            try:
                captured['processes']=self.private_processes(after_intentional_stop=True)
                for process in captured['processes']['processes']:
                    process['input_state']=terminal_process_input_state(process)
            except Exception as error:
                captured['processes']={'error':repr(error)}
            captured['receipt_path']=str(receipt)
            try:
                captured['receipt_exists']=receipt.exists()
                if captured['receipt_exists']:
                    captured['receipt']=receipt.read_text()
            except OSError as error:
                captured['receipt_error']=str(error)
            try:
                code,output=self.call('shot','new-terminal-'+name,timeout=45,check=False)
                captured['screenshot']={'exit':code,'output':output}
            except Exception as error:
                captured['screenshot']={'error':repr(error)}
            evidence[name]=captured
            save()
        capture('before-type')
        try:
            for action,value,event in [('type',probe['command'],'native_terminal_text'),
                                       ('key','Return','native_terminal_return')]:
                evidence['events'].append({'event':event+'_requested','monotonic':time.monotonic()})
                save()
                self.call('drive',action,value,timeout=30)
                evidence['events'].append({'event':event+'_completed','monotonic':time.monotonic()})
                save()
            deadline=time.monotonic()+15
            while time.monotonic()<deadline:
                line=receipt.read_text().strip() if receipt.exists() else ''
                match=re.fullmatch(re.escape(token)+r' pid=([1-9][0-9]*)',line)
                if match:
                    return line,int(match[1])
                time.sleep(.1)
            raise RuntimeError('typing into the new native terminal did not execute the shell command')
        except Exception as error:
            evidence['input_failure']=repr(error)
            capture('input-failed')
            raise

    def verify_carried(self, args):
        """What the update carried on from busy work (rehearse_update_carried)."""
        evidence = {}
        logs = sorted((self.root/'logs').glob('update-*.log'))
        if args.expect_continued_run:
            confirmed, _ = queued.phase_times(self.update_phases)
            evidence['continued_run'], errors = carried.verify_continued_run(self, confirmed)
            self.errors += errors
        if args.background_agents:
            evidence['background_agents'], errors = carried.verify_background_agents(self, logs)
            self.errors += errors
        if args.held_tui:
            # The screen shows vi's tilde lines only while vi runs: it clears
            # them when it exits. Reading it attaches briefly, which marks the
            # terminal viewed; the hold is in the window's view, not here.
            held = json.loads((self.root/'held-modifier.json').read_text())['opened'][0]['terminal_id']
            code, screen = self.cli('--no-start','terminal','snapshot',held,check=False)
            running = not code and carried.held_tui_running(carried.strings(screen))
            evidence['held_tui'] = {'terminal': held, 'exit': code, 'running': running}
            if not running:
                self.errors.append(f'the idle terminal {held} holding a modifier is not running vi after the update')
        if evidence:
            (self.root/'records/after/carried.json').write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')
            self.notes.append('carried work: '+json.dumps(evidence,sort_keys=True)[:1500])

    def verify_unfinished(self, label):
        """What the person had half done (rehearse_update_unfinished), after
        the update and again after a restart."""
        saved = unfinished.read(self.root)
        if saved.get('unsent'):
            saved[f'unsent_{label}'], errors = unfinished.verify_unsent(self, visible_phrase, label)
            self.errors += errors
        # A restart stops the agents, so only the update answers for them.
        if saved.get('held') and label == 'updated':
            saved['held_updated'], errors = unfinished.verify_approvals(self)
            self.errors += errors
            self.notes += [f'held approval of {row["name"]}: '
                           + (f'still waiting, answered, {row["after"]["state"]}' if row['requests'] else f'gone, {row["after"]["state"]}')
                           for row in saved['held_updated']]
        unfinished.write(self.root, saved)

    def verify_automation(self, label):
        """The automation, its waiting run and the marked work
        (rehearse_update_automations), after the update and after a restart."""
        saved = unfinished.read(self.root)
        if saved.get('automation'):
            alpha = str(self.root/'home/src/alpha')
            if label == 'updated':
                saved['automation_updated'], errors = automations.verify(self, saved['automation'])
                errors += automations.mark(self, alpha)
                saved['marked'] = automations.marked(self)
                self.notes.append(f'the automation\'s waiting run: {json.dumps(saved["automation_updated"].get("answered") or saved["automation_updated"].get("run"))}')
            else:
                errors = []
                kept = automations.listed(self)
                if kept is None or not automations.keeps(saved['automation']['settings'], automations.settings(kept)):
                    errors.append(f'the automation is not as it was ({label})')
                if (left := automations.marked(self)) != saved['marked']:
                    errors.append(f'the steward queue holds {left} instead of {saved["marked"]} ({label})')
            self.errors += errors
        unfinished.write(self.root, saved)

    def hold_modifier(self, *, tui=False):
        """Leave an idle terminal holding modifiers its view never released (#5564).

        The New terminal shortcut opens a terminal and focuses it. Pressed
        again there, the first terminal sees the shortcut's modifiers go down,
        then loses focus to the second before they come up, so its view never
        sends their release. Whether the hold took is not observable from
        the CLI; an OLD without the fix refuses the update for it.
        """
        windows = {slot:window['id'] for slot,window in self.mapped().items()}
        shortcut = terminal_shortcut(self.root)
        evidence = {'shortcut':shortcut,'opened':[]}
        self.call('wm','action','focus-window','--id',windows['main'])
        for _ in range(2):
            known = {card['card'] for card in terminal_cards(self.root)}
            self.call('drive','key',shortcut['chord'],timeout=30)
            deadline = time.monotonic()+45
            while True:
                try:
                    opened = [card for card in terminal_cards(self.root) if card['focused'] and card['card'] not in known]
                except (sqlite3.Error,OSError):
                    opened = []
                if len(opened)==1:
                    break
                if time.monotonic()>=deadline:
                    raise RuntimeError('the New terminal shortcut did not open a focused terminal')
                time.sleep(.2)
            evidence['opened'].append(opened[0])
        held = evidence['opened'][0]['terminal_id']
        if tui:
            # Written by the daemon, not typed in a view, so the hold stays.
            self.cli('--no-start','terminal','write',held,carried.HELD_TUI)
            deadline = time.monotonic()+30
            while True:
                _, screen = self.cli('--no-start','terminal','snapshot',held,check=False)
                if carried.held_tui_running(carried.strings(screen)):
                    break
                if time.monotonic()>=deadline:
                    raise RuntimeError('vi did not start in the terminal holding a modifier')
                time.sleep(.5)
            evidence['tui'] = carried.HELD_TUI.strip()
        _, evidence['held_terminal'] = self.cli('--no-start','terminal','show',held,check=False)
        self.call('shot','held-modifier',timeout=45,check=False)
        (self.root/'held-modifier.json').write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')
        self.notes.append(f'terminal {held} saw {shortcut["chord"]} pressed and lost focus before its release')

    def new_terminal_after_restore(self, version, expect_failure=False):
        """Exercise a normal native action after the completed restore boundary."""
        destination=self.root/'new-terminal-after-restore'
        destination.mkdir(mode=0o700)
        version_root=self.root/f'home/.local/share/cagents-install/versions/{version}'
        _, before_status=self.cli('--no-start','daemon','status')
        _, inventory=self.cli('--no-start','terminal','list','--all')
        before=self.private_processes()
        before_windows={slot:window['id'] for slot,window in self.mapped().items() if slot in ('main','second')}
        shortcut=terminal_shortcut(self.root)
        status=before_status.get('data',{})
        owners=[row for row in before['processes'] if row.get('executable')==str(version_root/'bin/cagentsd')
                and row.get('argv')==[row['executable']]]
        if (before['errors'] or len(owners)!=1 or before_windows.keys()!={'main','second'}
                or status.get('instance')!='production' or status.get('running') is not True
                or status.get('daemon_version')!=version
                or status.get('socket')!=str(self.root/'rt/cagents/cagentsd.sock')):
            raise RuntimeError('normal-action test requires the matched private serving daemon and both windows')
        self.call('wm','action','focus-window','--id',before_windows['main'])
        self.call('shot','new-terminal-before-stop',timeout=45)
        evidence={'before_processes':before,'before_windows':before_windows,'before_status':before_status,
                  'before_serving':inventory['data']['proof'],'original_terminals':inventory,
                  'initial_verified_record':'records/existing-only-after',
                  'activity_before':provider_activity(self.root),'shortcut':shortcut,'events':[]}
        artifact=self.root/'new-terminal-after-restore.json'
        def save():
            artifact.write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')
            artifact.chmod(0o600)
        save()
        self.call('stop-daemon',timeout=45)
        evidence['events'].append({'event':'counted_private_stop_completed','monotonic':time.monotonic()})
        deadline=time.monotonic()+20
        while time.monotonic()<deadline:
            observed=self.private_processes(after_intentional_stop=True)
            if not any((row['pid'],row['start_ticks'])==(owners[0]['pid'],owners[0]['start_ticks'])
                       for row in observed['processes']):
                break
            time.sleep(.1)
        else:
            raise RuntimeError('the deliberately stopped daemon process did not exit')
        evidence['after_stop_processes']=observed
        _, stopped_status=self.cli('--no-start','daemon','status',check=False)
        evidence['after_stop_status']=stopped_status
        evidence['events'].append({'event':'status_after_counted_stop','monotonic':time.monotonic(),
                                   'running':stopped_status.get('data',{}).get('running')})
        evidence['cards_before_input']=[card['card'] for card in terminal_cards(self.root)]
        self.call('wm','action','focus-window','--id',before_windows['main'])
        self.call('shot','new-terminal-before-action',timeout=45)
        _, input_status=self.cli('--no-start','daemon','status',check=False)
        evidence['before_input_status']=input_status
        evidence['events'].append({'event':'status_before_user_input','monotonic':time.monotonic(),
                                   'running':input_status.get('data',{}).get('running')})
        evidence['daemon_start_observation']=('serving_before_new_terminal_input'
            if input_status.get('data',{}).get('running') is True else
            'not_serving_before_input; later_start_may_be_action_or_background_reconnect')
        save()
        self.call('drive','key',shortcut['chord'],timeout=30)
        evidence['events'].append({'event':'native_new_terminal_shortcut_sent','monotonic':time.monotonic()})
        save()
        deadline=time.monotonic()+45
        selected=None
        original_uis={(row['pid'],row['start_ticks']) for row in before['processes']
                      if row.get('executable')==str(version_root/'bin/cagents-ui')}
        while time.monotonic()<deadline:
            try:
                candidates=[card for card in terminal_cards(self.root) if card['focused']
                            and card['card'] not in evidence['cards_before_input']]
                if len(candidates)==1:
                    selected=candidates[0]
                    evidence['selected_card']=selected
                    save()
                    if expect_failure:
                        snapshot_code,snapshot=self.cli('--no-start','terminal','snapshot',selected['terminal_id'],check=False)
                        if not snapshot_code:
                            raise RuntimeError('the expected before failure instead produced a terminal snapshot')
                        _, observation=self.call('drive','--json','observe',timeout=30)
                        _, current_status=self.cli('--no-start','daemon','status')
                        if current_status.get('data',{}).get('running') is True:
                            raise RuntimeError('the expected before failure instead has a serving daemon')
                        sample={'monotonic':time.monotonic(),'card':selected,'snapshot_terminal_id':selected['terminal_id'],
                                'snapshot_exit':snapshot_code,'snapshot_refusal':snapshot,'status':current_status,
                                'observation':json.loads(observation),'processes':self.private_processes(after_intentional_stop=True),
                                'windows':{slot:window['id'] for slot,window in self.mapped().items() if slot in ('main','second')}}
                        if pending_terminal_failure(sample,selected,before_windows,original_uis,version_root):
                            samples=evidence.setdefault('pending_observations',[])
                            samples.append(sample)
                            if sample['monotonic']-samples[0]['monotonic']>=3:
                                evidence['failure_kind']='pending_without_daemon'
                                save()
                                break
                            save()
                            time.sleep(.2)
                            continue
                        evidence['pending_observations']=[]
                        code, copied=self.call('drive','click','Copy details',timeout=30,check=False)
                        if not code:
                            code, diagnostic=self.call('app','wl-paste','--no-newline',timeout=10,check=False)
                            if not code:
                                fields=dict(line.split(': ',1) for line in diagnostic.splitlines() if ': ' in line)
                                if fields.get('Terminal')==selected['terminal_id'] and fields.get('Code'):
                                    evidence['failure_diagnostic']=diagnostic
                                    break
                        save()
                    code, shown=self.cli('--no-start','terminal','show',selected['terminal_id'],check=False)
                    actual=shown.get('data',{}).get('terminal',{}).get('session',{})
                    if (not code and isinstance(shown.get('data',{}).get('proof'),dict)
                            and terminal_live_proof(actual.get('continuity'))==shown.get('data',{}).get('proof')
                            and terminal_live_proof(selected['continuity'])==shown.get('data',{}).get('proof')
                            and records.as_printed(selected['recipe'],actual['launch'])==actual['launch']):
                        if expect_failure:
                            raise RuntimeError('the expected before failure instead opened a live terminal')
                        break
            except (sqlite3.Error,OSError):
                pass
            time.sleep(.2)
        else:
            self.call('shot','new-terminal-unverified',timeout=45,check=False)
            raise RuntimeError('the native New terminal action did not reach the required observed failure'
                               if expect_failure else 'the native New terminal action did not create a focused live terminal')
        evidence['selected_card']=selected
        if expect_failure:
            _, observed=self.call('drive','--json','observe',timeout=30)
            evidence['failure_observation']=json.loads(observed)
            _, evidence['after_status']=self.cli('--no-start','daemon','status')
            evidence['after_processes']=self.private_processes(after_intentional_stop=True)
            evidence['after_windows']={slot:window['id'] for slot,window in self.mapped().items() if slot in ('main','second')}
            evidence['activity_after']=provider_activity(self.root)
            save()
            evidence['verified']=terminal_restart_failure_contract(evidence,version_root)
            self.call('drive','hover','850,750',timeout=30)
            self.call('shot','new-terminal-failed',timeout=45)
            save()
            return
        evidence['terminal']=shown
        self.call('shot','new-terminal-opened',timeout=45)
        token='REHEARSAL_TERMINAL_'+uuid.uuid4().hex
        receipt=destination/'typed-output.txt'
        probe=terminal_probe_command(shown['data']['terminal']['session'],token,receipt)
        line,shell_pid=self.type_terminal_probe(selected,probe,token,receipt,evidence,save)
        evidence.update(output_line=line,shell_pid=shell_pid)
        _, evidence['terminal_snapshot']=self.cli('--no-start','terminal','snapshot',selected['terminal_id'])
        _, evidence['after_status']=self.cli('--no-start','daemon','status')
        evidence['after_processes']=self.private_processes(after_intentional_stop=True)
        evidence['after_windows']={slot:window['id'] for slot,window in self.mapped().items() if slot in ('main','second')}
        census,outcome=destination/'census.json',destination/'outcome.json'
        self.cli('--no-start','daemon','capture-update-census','--output',census)
        self.cli('--no-start','daemon','verify-update-census','--require-original','--census',census,'--outcome',outcome)
        evidence.update(census=json.loads(census.read_text()),receipt=json.loads(outcome.read_text()),
                        census_digest=hashlib.sha256(census.read_bytes()).hexdigest(),activity_after=provider_activity(self.root))
        evidence['events'].append({'event':'new_terminal_output_and_ready_owner_verified','monotonic':time.monotonic()})
        save()
        evidence['verified']=new_terminal_action_contract(evidence,version_root)
        self.call('drive','hover','850,750',timeout=30)
        self.call('shot','new-terminal-working',timeout=45)
        save()

    def seed(self, args):
        self.require_fixture_state()
        evidence = []
        turns = self.root/queued.TURNS
        turns.parent.mkdir(parents=True, exist_ok=True)
        if getattr(args,'turn_seconds',0):
            (self.root/queued.TURN_SECONDS).write_text(f'{args.turn_seconds}\n')
        # Providers look for the turn log when they start.
        turns.touch()
        def seed(name, argv, project=None, provider=None, *, wait=True):
            if provider:
                (self.root/'home/.claude'/(Path(provider).stem+'.started')).unlink(missing_ok=True)
                source = Path(__file__).resolve().parents[1]/'tests/fixtures'/provider
                target = self.root/'bin/claude'
                shutil.copyfile(source, target.with_suffix('.next'))
                target.with_suffix('.next').chmod(0o755)
                target.with_suffix('.next').replace(target)
            try:
                code, response = self.cli(*argv, project=project, check=False)
                entry = {'state': name, 'command': argv, 'exit': code, 'response': response}
                evidence.append(entry)
                if provider and code==0:
                    marker = self.root/'home/.claude'/(Path(provider).stem+'.started')
                    deadline = time.monotonic()+30
                    while not marker.exists() and time.monotonic()<deadline:
                        time.sleep(.1)
                    entry['fixture_started'] = marker.read_text() if marker.exists() else None
                    if not marker.exists():
                        self.errors.append(f'{name}: fixture launch was not observed')
                elif wait:
                    time.sleep(.2)
            finally:
                if provider:
                    source = Path(__file__).resolve().parents[1]/'tests/fixtures/chat-composer-claude.sh'
                    shutil.copyfile(source, self.root/'bin/claude.next')
                    (self.root/'bin/claude.next').chmod(0o755)
                    (self.root/'bin/claude.next').replace(self.root/'bin/claude')
            return entry
        alpha, beta = [str(self.root/'home/src'/name) for name in ('alpha','beta')]
        for path in (alpha,beta):
            seed('project', ['project','open',path])
        details = seed('details-title', ['channel','spawn','--repository',alpha,'--title','Release Details: rollout'])
        details_id = details['response'].get('data',{}).get('channel',{}).get('id')
        placement = ['--channel',details_id] if details_id else []
        seed('named-chat', ['agent','spawn','--provider','claude','--surface','chat','--name','chat-alpha',*placement,'Seeded alpha chat'], 'alpha')
        if getattr(args,'turn_seconds',0):
            # Only chat-alpha's turns last: its provider read the knob when it
            # started, and the other seeded chats and console keep their usual
            # turns, which the rest of the rehearsal expects.
            deadline = time.monotonic()+30
            while not queued.starts(queued.turn_log(self.root),'Seeded alpha chat') and time.monotonic()<deadline:
                time.sleep(.1)
            if not queued.starts(queued.turn_log(self.root),'Seeded alpha chat'):
                self.errors.append('chat-alpha never started its first turn, so its turn length is unconfirmed')
            (self.root/queued.TURN_SECONDS).unlink(missing_ok=True)
        if getattr(args,'background_agents',False):
            # Only chat-subagents starts background agents: its provider read
            # the switch when it started. Its first turn stays busy.
            (self.root/carried.SUBAGENTS).write_text('')
            seed('subagents-chat', ['agent','spawn','--provider','claude','--surface','chat','--name',carried.SUBAGENT_CHAT,
                                    carried.SUBAGENT_PROMPT], 'beta')
            deadline = time.monotonic()+30
            while not queued.starts(queued.turn_log(self.root),carried.SUBAGENT_PROMPT) and time.monotonic()<deadline:
                time.sleep(.1)
            if not queued.starts(queued.turn_log(self.root),carried.SUBAGENT_PROMPT):
                self.errors.append(f'{carried.SUBAGENT_CHAT} never started its first turn, so its background agents are unconfirmed')
            (self.root/carried.SUBAGENTS).unlink(missing_ok=True)
        if not args.no_console:
            seed('console', ['agent','spawn','--provider','claude','--surface','terminal','--name','console-alpha','Seeded console'], 'alpha')
        ended_chat = None
        if not args.no_codex:
            codex_channel = seed('codex-channel', ['channel','spawn','--repository',alpha,'--title','Codex rehearsal'])
            codex_channel_id = codex_channel['response']['data']['channel']['id']
            seed('codex-chat', ['agent','spawn','--provider','codex','--surface','chat','--name','codex-alpha',
                               '--channel',codex_channel_id,'Offline Codex rehearsal'], 'alpha')
            if args.ended_provider:
                ended_channel = seed('ended-provider-channel', ['channel','spawn','--repository',alpha,'--title','Ended provider'])
                ended_chat = seed('ended-provider-chat', ['agent','spawn','--provider','codex','--surface','chat','--name','codex-ended',
                                                         '--channel',ended_channel['response']['data']['channel']['id'],
                                                         'Provider ends after this turn'], 'alpha')
        for index in range(args.untitled):
            channel = seed(f'untitled-channel-{index+1}', ['channel','spawn','--repository',beta])
            channel_id = channel['response'].get('data',{}).get('channel',{}).get('id')
            placement = ['--channel',channel_id] if channel_id else []
            chat = seed(f'untitled-chat-{index+1}', ['agent','spawn','--provider','claude','--surface','chat',*placement,f'Untitled conversation {index+1}'], 'beta', wait=False)
            self.verify_seeded_chat(chat,channel_id)
        seed('shell', ['terminal','spawn','--cwd',alpha])
        if not args.no_child:
            seed('long-lived-child', ['terminal','spawn','--cwd',alpha,'--','bash','-c',
                                      f'sleep 86400 & echo $! > {self.root}/child.pid; wait'])
        if args.ignore_term:
            seed('ignores-sigterm', ['terminal','spawn','--cwd',beta,'--','bash','-c',
                                    'trap "" TERM; while :; do sleep 60; done'])
        if args.no_init:
            seed('no-provider-init', ['agent','spawn','--provider','claude','--surface','chat','--name','no-init','Never initialize'],
                 'beta', 'rehearsal-claude-no-init.py')
        if args.exit_mid_turn:
            seed('provider-exits-mid-turn', ['agent','spawn','--provider','claude','--surface','chat','--name','mid-turn','Exit before result'],
                 'beta', 'rehearsal-claude-exit-mid-turn.py')
        if args.uncarryable:
            seed('uncarryable-job', ['terminal','spawn','--cwd',beta,'--','sleep','86400'])
        if args.unreachable:
            entry = seed('unreachable-holder', ['terminal','spawn','--cwd',beta,'--','bash','-c','sleep 86400 & wait'])
            # A holder is the installed cagents __terminal-host process, scoped by private env.
            _, listing = self.cli('terminal','list', check=False)
            entry['before_stop'] = listing
            terminal_id = entry.get('response',{}).get('data',{}).get('terminal',{}).get('session',{}).get('id')
            holder = during.holder_pid(self.root,terminal_id)
            unreachable_entry = entry
            unreachable_matches = [holder] if holder else []
        # Verify actual old inventory rather than treating spawn's ACK as startup proof.
        time.sleep(2)
        for noun in ('agent','terminal','channel'):
            code, listing = self.cli(noun,'list',check=False)
            evidence.append({'state':f'verified-{noun}-list','exit':code,'response':listing})
        # Provider startup includes account probing and the owned listener handshake.
        if not args.no_codex:
            deadline = time.monotonic()+40
            while True:
                matching = [a for a in self.listed_agents(start=True) if a['name'] == 'codex-alpha']
                states = [a['state'] for a in matching]
                if states and all(state in ('running','idle','succeeded') for state in states):
                    break
                if time.monotonic() >= deadline or any(state in ('failed','interrupted') for state in states):
                    self.errors.append('Codex neither became ready nor finished its first turn; see verified agent status and logs/codex-provider.jsonl')
                    break
                time.sleep(.5)
            for entry in evidence:
                if entry['state'] == 'codex-chat' and matching:
                    _, status = self.cli('agent','status',matching[0]['id'],check=False)
                    entry['verified_status'] = status
        if args.permission_reviewer:
            legacy = reviewer.seed(self, seed, alpha)
            (self.root/reviewer.EVIDENCE).write_text(json.dumps(legacy,indent=2,sort_keys=True)+'\n')
            self.errors += legacy['errors']
            evidence.append({'state':'permission-reviewer','exit':int(bool(legacy['errors'])),'response':legacy})
        if args.held_approval:
            held, errors = unfinished.seed_approvals(self, seed, alpha, codex=not args.no_codex)
            unfinished.write(self.root, {**unfinished.read(self.root), 'held': held})
            self.errors += errors
        if args.automation_work:
            waiting, errors = automations.seed(self, alpha)
            unfinished.write(self.root, {**unfinished.read(self.root), 'automation': waiting})
            self.errors += errors
        # After the Codex startup check: seeding takes minutes, longer than its turn.
        if args.scale_chats:
            self.seed_scale(args, seed)
        # Verify each spawn against OLD's actual inventories, including chat titles.
        _, session_list = self.cli('sessions','--all',check=False)
        listed = {agent['id'] for agent in self.listed_agents(start=True)}
        _, terminal_list = self.cli('terminal','list',check=False)
        _, channel_list = self.cli('channel','list',check=False)
        sessions = session_list.get('data',{}).get('sessions',[])
        for entry in evidence:
            data = entry.get('response',{}).get('data',{})
            agent_id = data.get('agent',{}).get('id')
            terminal_id = data.get('terminal',{}).get('session',{}).get('id')
            channel_id = data.get('channel',{}).get('id')
            if agent_id:
                entry['verified_agents'] = []
                if agent_id in listed:
                    try:
                        entry['verified_agents'].append(self.agent_record(agent_id,start=True,check=False))
                    except ValueError as error:
                        self.errors.append(f'{entry["state"]}: {error}')
                chat_id = next(((a['agent'].get('session') or {}).get('Chat',{}).get('id') for a in entry['verified_agents']),None)
                entry['verified_chats'] = [row for row in sessions if row['id']==chat_id]
                if not entry['verified_agents']:
                    self.errors.append(f'{entry["state"]}: agent absent from OLD inventory')
                if (seeded := entry.get('seeded_chat')) and not any(
                        row['id']==seeded['id'] and row.get('agent')==agent_id
                        and row.get('channel')==seeded['channel'] and row.get('state')!='exited'
                        and row.get('run_state') in ('accepted','running','waiting','succeeded')
                        for row in entry['verified_chats']):
                    self.errors.append(f'{entry["state"]}: exact conversation was absent from the final live inventory')
                if entry['state'] in ('no-provider-init','provider-exits-mid-turn'):
                    _, entry['verified_status'] = self.cli('agent','status',agent_id,check=False)
            if terminal_id:
                entry['verified_terminals'] = [t for t in terminal_list.get('data',{}).get('terminals',[]) if t['id']==terminal_id]
                if not entry['verified_terminals']:
                    self.errors.append(f'{entry["state"]}: terminal absent from OLD inventory')
            if channel_id:
                entry['verified_channels'] = [c for c in channel_list.get('data',{}).get('channels',[]) if c['id']==channel_id]
        if ended_chat is not None:
            agent_id = ended_chat['response'].get('data',{}).get('agent',{}).get('id')
            evidence.append(self.end_provider('codex-ended',agent_id))
        if args.uncarryable:
            # Local jobs normally carry even through legacy preparation. Make
            # its preservation directory unavailable, reversibly, to exercise
            # OLD's actual active-job refusal rather than assuming sleep blocks.
            holders = self.root/'rt/cagents/holders'
            saved = holders.with_name('holders.rehearsal-saved')
            if saved.exists():
                raise RuntimeError('an uncarryable fault is already active')
            holders.rename(saved)
            holders.write_text('rehearse-update: preservation unavailable\n')
            evidence.append({'state':'preservation-directory-unavailable', 'path':str(holders), 'exit':0})
            code, result = self.cli('daemon','prepare-upgrade','--yes','--no-relaunch-agents',check=False)
            evidence.append({'state':'old-prepare-refusal','exit':code,'response':result})
            if code==0:
                self.errors.append('old prepare unexpectedly succeeded despite unavailable preservation')
        if args.unreachable:
            import signal
            for pid in unreachable_matches:
                os.kill(pid,signal.SIGSTOP)
            unreachable_entry['stopped_holder_pids'] = unreachable_matches
            if not unreachable_matches:
                self.errors.append('could not identify the unreachable terminal holder')
        evidence.append({'state':'verified-sessions-list','exit':0,'response':session_list})
        if getattr(args,'queue_behind',0):
            work = queued.queue_behind(self, args.queue_behind, turn_seconds=args.turn_seconds or None)
            evidence.append({'state':'queued-behind-running-turn','exit':int(any(item['exit'] for item in work['items'])),
                             'response':work})
        (self.root/'seeds.json').write_text(json.dumps({'items':evidence,'errors':self.errors},indent=2,sort_keys=True)+'\n')
        for entry in evidence:
            print(f'{entry["state"]}: exit={entry.get("exit")}')
        for error in self.errors:
            print('VERIFICATION FAILED: '+error)
        print(f'Seed evidence: {self.root}/seeds.json')
        return bool(self.errors or any(e.get('exit') for e in evidence if e['state'] != 'old-prepare-refusal'))

    def wait_agent_slot(self, deadline):
        """Wait until the daemon will accept another agent started by the person.

        It runs at most MAX_PARENT_RUNNING (8) such agents at once
        (src/agent_execution.rs); the seed's own chats hold some slots for good.
        """
        while True:
            # The person's own agents, as they list only open ones.
            active = sum(agent['state'] in ('accepted','running','waiting','interrupted')
                         for agent in self.listed_agents(start=True))
            if active < 8:
                return True
            if time.monotonic() >= deadline:
                return False
            time.sleep(.5)

    def seed_scale(self, args, seed):
        """Open many long, idle conversations, as a daemon left running for days holds.

        Every third is Codex. Each first turn replays the requested history,
        then settles, so the update sees idle chats with long pages rather
        than working agents. The fixture switches apply only to conversations
        started here: they are removed once every scale chat is idle.
        """
        self.require_fixture_state()
        claude = self.root/'home/.claude'
        switches = {claude/'fixture-long-history': f'{args.scale_entries} {args.scale_bytes}\n',
                    claude/'fixture-first-turn-seconds': '1\n'}
        codex = self.root/'codex-fixture.json'
        original = codex.read_text() if codex.exists() else None
        names = [f'scale-{index+1}' for index in range(args.scale_chats)]
        started = time.monotonic()
        try:
            for path, text in switches.items():
                path.write_text(text)
            settings = json.loads(original) if original else {}
            codex.write_text(json.dumps({**settings, 'history': [args.scale_entries, args.scale_bytes]},
                                        sort_keys=True)+'\n')
            # One channel per project keeps the seeded channels on screen,
            # where the native chat capture finds them by their labels.
            channels = []
            for project in ('alpha','beta'):
                entry = seed(f'scale-channel-{project}', ['channel','spawn','--repository',
                                                          str(self.root/'home/src'/project),
                                                          '--title',f'Scale {project}'])
                channels.append(entry['response']['data']['channel']['id'])
            for index, name in enumerate(names):
                provider = 'codex' if index % 3 == 0 else 'claude'
                if not self.wait_agent_slot(deadline=time.monotonic()+120):
                    self.errors.append(f'no agent slot freed within 120s; opened {index} of {len(names)} scale chats')
                    names = names[:index]
                    break
                seed(f'scale-chat-{index+1}', ['agent','spawn','--provider',provider,'--surface','chat',
                                               '--name',name,'--channel',channels[index % 2],
                                               f'Scale conversation {index+1}'],
                     ('alpha','beta')[index % 2])
            deadline = time.monotonic()+120+2*len(names)
            while True:
                states = {agent['name']: agent['state'] for agent in self.listed_agents(start=True)}
                # A chat's run is its first turn: Succeeded once that settles.
                pending = [name for name in names if states.get(name) != 'succeeded']
                if not pending:
                    break
                if time.monotonic() >= deadline or any(states.get(name) in ('failed','cancelled','interrupted')
                                                       for name in pending):
                    self.errors.append(f'{len(pending)} scale chats did not finish their first turn, such as '
                                       + ', '.join(f'{name} ({states.get(name)})' for name in pending[:5]))
                    break
                time.sleep(2)
        finally:
            for path in switches:
                path.unlink(missing_ok=True)
            if original is None:
                codex.unlink(missing_ok=True)
            else:
                codex.write_text(original)
        (self.root/'scale-seed.json').write_text(json.dumps({
            'chats': len(names), 'codex': len(names[::3]), 'entries': args.scale_entries,
            'entry_bytes': args.scale_bytes, 'seconds': round(time.monotonic()-started, 1)},
            indent=2, sort_keys=True)+'\n')

    def run(self, args):
        import signal
        def interrupted(signum, frame):
            raise RuntimeError(f'interrupted by signal {signum}')
        signal.signal(signal.SIGTERM,interrupted)
        signal.signal(signal.SIGINT,interrupted)
        start = time.monotonic()
        if self.root.exists():
            raise RuntimeError('run requires a fresh, absent root')
        failure = None
        try:
            self.call('init')
            self.require_fixture_state()
            if args.feed:
                self.call('feed', args.feed)
            settings = {'pause': args.codex_pause,
                        'never_confirm_interrupt': args.codex_never_confirm_interrupt,
                        'never_confirm_close': args.codex_never_confirm_close}
            (self.root/'codex-fixture.json').write_text(json.dumps(settings,sort_keys=True)+'\n')
            (self.root/'rehearsal-target.json').write_text(json.dumps({'version':args.new_version,'working':args.working})+'\n')
            self.call('install', args.old_dir, args.old_version, args.old_installer, timeout=180)
            candidate=candidate_namespace_cli(self.root,args.new_dir,args.new_version)
            current=self.root/'home/.local/share/cagents-install/current'
            original_current=current.resolve()
            _, source=self.cli('--no-start','daemon','status')
            code, output=self.call('env',candidate,'--no-start','--json','daemon','status',check=False)
            try:
                observed=json.loads(output)
            except ValueError:
                observed={'raw':output}
            _, version=self.call('env',candidate,'--version')
            probe=self.root/'candidate-namespace.json'
            evidence={'source':source,'candidate_status':{'exit':code,'payload':observed},
                      'candidate_version':version,'current':str(original_current),
                      'archive':json.loads((candidate.parent/'archive.json').read_text())}
            probe.write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')
            probe.chmod(0o600)
            _, terminals=self.cli('--no-start','terminal','list','--all')
            baseline=candidate.parent/'baseline-terminals.json'
            baseline.write_text(json.dumps(terminals,indent=2,sort_keys=True)+'\n')
            baseline.chmod(0o600)
            _, output=self.call('env','/usr/bin/python3',Path(__file__).with_name('rehearse_update_records.py'),
                               'namespace-source',self.root,baseline)
            evidence['source_snapshot']=json.loads(output)
            census=candidate.parent/'census.json'
            receipt=candidate.parent/'receipt.json'
            self.call('env',candidate,'--no-start','--json','daemon','capture-update-census','--output',census)
            self.call('env',candidate,'--no-start','--json','daemon','verify-update-census',
                      '--require-original','--census',census,'--outcome',receipt)
            evidence.update(census=json.loads(census.read_text()),receipt=json.loads(receipt.read_text()),
                            census_digest=hashlib.sha256(census.read_bytes()).hexdigest())
            probe.write_text(json.dumps(evidence,indent=2,sort_keys=True)+'\n')
            candidate_namespace_contract(evidence,args.old_version,args.new_version)
            same_protocol = evidence['candidate_status']['exit'] == 0
            if current.resolve()!=original_current:
                raise RuntimeError('read-only candidate namespace probe changed current')
            # The in-app update downloads and installs NEW itself.
            if not args.fail_new_daemon and not args.feed:
                self.call('stage',args.new_dir,args.new_version,args.new_installer,timeout=180)
            self.call('desktop','start','--limit',str(desktop_seconds(args)), timeout=None)
            self.open_windows(['main','second'])
            code, _ = self.call('seed', *seed_flags(args), timeout=180+6*args.scale_chats, check=False)
            if code:
                self.errors.append('seed verification failed; see seeds.json')
            if args.natural_idle:
                self.wait_natural_idle(args.codex_pause)
            if args.ceditor:
                self.call('ceditor','start',args.ceditor,timeout=60)
                self.wait_windows(['main','second','ceditor'])
            if args.empty_window:
                # Opened after seeding so it holds nothing to reconnect: when
                # the update reopens it, it reports ready at once and reads
                # the update's status while OLD's worker is still verifying.
                self.call('launch','empty')
                self.wait_windows(['main','second','empty'])
            if args.hold_modifier:
                self.hold_modifier(tui=args.held_tui)
            if args.go_back:
                unfinished.write(self.root, {**unfinished.read(self.root), 'old_schema': unfinished.store_schema(self.root)})
            baseline_chats = self.capture_chats('before',source_version=args.old_version)
            if args.successor_fault:
                chat = next(view['selection'] for view in baseline_chats
                            if view['slot']=='second' and view['provider']=='claude')
                chat_id = chat['session']['id']
                holder_path = self.root/'rt/cagents/native-holders'/f'{chat_id}.json'
                holder = json.loads(holder_path.read_text())
                if 'RetainedClaudeActor' not in chat['session']['native_continuity']:
                    raise RuntimeError('successor fault requires an original retained Claude actor')
            if args.successor_fault=='sqlite':
                terminal = self.open_handoff_terminal()
                shell_pid = self.probe_handoff_terminal(self.mapped()['main'],terminal,'before')
                census = self.root/'logs/workspace-before.json'
                self.cli('--no-start','daemon','capture-update-census','--output',census)
            self.capture_console('before')
            if args.unsent_text:
                typed = unfinished.type_unsent(self, visible_phrase, codex=not args.no_codex)
                unfinished.write(self.root, {**unfinished.read(self.root), 'unsent': typed})
            code, _ = self.call('record','before',timeout=150,check=False)
            if code:
                self.errors.append('before record has evidence gaps')
            self.observe(self.root/'records/before/windows.json',shots='before')
            changes = during.During(self,args)
            changes.open()
            update_args = ['--yes'] if args.yes else ['--answer',args.answer]
            update_args += ['--working',args.working,'--stop',args.stop]
            if args.fail_new_daemon:
                update_args.append('--fail-new-daemon')
            elif args.feed:
                update_args.append('--in-app')
            else:
                update_args.append('--use-staged')
            for flag in args.upgrade_arg:
                update_args.append(flag)
            if requires_working(args):
                self.require_active_working()
                update_args.append('--require-working')
            if args.natural_idle:
                update_args.append('--require-idle')
            if args.confirm_twice:
                update_args += ['--settle','3']
            (self.root/'rehearsal-target.json').write_text(json.dumps({
                'version':args.new_version,'working':args.working,'started':time.time()})+'\n')
            if args.feed:
                self.header_offers_update(args.new_version)
            transcripts = queued.snapshot_transcripts(self.root,self.root/'records/before/transcripts.json')
            self.watch_checkpoint(on_drain=(lambda: queued.send_while_draining(self)) if args.send_while_draining else None)
            changes.start()
            self.stall_window_after_flush = args.stall_window_after_flush
            self.stall_suppress_flush = args.stall_suppress_flush
            self.stall_resume_after = args.stall_resume_after
            self.stall_under_lock = args.stall_under_lock
            if args.successor_fault:
                from rehearse_update_standby_fault import StandbyFault
                fault = StandbyFault(self.root,args.old_version,args.new_version,args.successor_fault)
                fault.start()
                try:
                    code, _ = self.observed_update(args.new_dir,args.new_version,args.new_installer,*update_args)
                    fault.check()
                    if args.successor_fault=='sqlite':
                        self.verify_locked_handoff(fault,args.new_version,code,census,chat,terminal,shell_pid,holder)
                    else:
                        if not fault.evidence.get('fence_held_at_overdue'):
                            raise RuntimeError('no inherited launch fence was observed past the first startup wait')
                        self.wait_windows(['main','second'],version=args.new_version)
                        if daemon_owner(self.root) != (fault.evidence['successor_pid'],fault.evidence['successor_start_ticks']):
                            raise RuntimeError('the delayed standby is not the serving daemon')
                        if json.loads(holder_path.read_text())!=holder:
                            raise RuntimeError('overdue startup changed the original retained Claude holder')
                        self.notes.append('Both saved windows reopened from the target after it held the launch fence through the first startup wait.')
                finally:
                    fault.close()
                    (self.root/'logs/successor-fault.json').write_text(json.dumps(fault.evidence,indent=2)+'\n')
            else:
                code, _ = self.observed_update(args.new_dir,args.new_version,args.new_installer,*update_args)
            self.finish_checkpoint_watch()
            if changes.chosen:
                self.errors += changes.finish()
            if args.natural_idle:
                idle=json.loads((self.root/'natural-idle.json').read_text())
                events=[json.loads(line) for line in (self.root/'logs/codex-provider.jsonl').read_text().splitlines() if line]
                if any(row.get('method')=='turn/interrupt' and row.get('socket')==idle['socket'] for row in events):
                    self.errors.append('natural-idle case sent a provider interrupt request')
            if args.require_prepared:
                prepared = self.root/'logs/checkpoint-first-prepared.json'
                baseline = json.loads((self.root/'records/before/snapshot.json').read_text())
                if (not prepared.exists() or json.loads(prepared.read_text()).get('proof')!=baseline['serving']
                        or not self.checkpoint_observations or self.checkpoint_observations[0]['phase']!='absent'):
                    self.errors.append('this fresh job did not produce the required source-bound Prepared checkpoint')
            target = json.loads((self.root/'rehearsal-target.json').read_text())
            target['finished'] = time.time()
            target['interrupt_consented'] = sorted({name for path in sorted((self.root/'logs').glob('update-*.log'))
                                                    for name in interruptions_consented(path.read_text(errors='replace'),
                                                                                        approved=approved_in_advance(args))})
            (self.root/'rehearsal-target.json').write_text(json.dumps(target)+'\n')
            if args.fail_new_daemon:
                if not code:
                    self.errors.append('forced daemon startup failure unexpectedly succeeded')
                status_path = self.root/'home/.local/share/cagents-install/.update/status.json'
                try:
                    status = json.loads(status_path.read_text())
                    log = Path(status['log_path']).read_text()
                    receipt_path = self.root/'logs/daemon-start-failure.txt'
                    if status['phase'] != 'Failed':
                        self.errors.append('worker did not report a failed update')
                    if args.expect_console_refusal:
                        if 'cannot keep a running agent console connected' not in log or receipt_path.exists():
                            self.errors.append('unsafe console replacement was not refused before candidate startup')
                    else:
                        receipt = receipt_path.read_text().split()
                        if ('exit status: 1' not in log or len(receipt) != 2
                                or receipt[0] != args.new_version or int(receipt[1]) <= 1):
                            self.errors.append('worker did not report the executed daemon startup failure')
                except (OSError, KeyError, ValueError) as exc:
                    self.errors.append(f'forced failure evidence missing: {exc}')
                current = self.root/'home/.local/share/cagents-install/current'
                if not args.expect_console_refusal and current.resolve().name != args.old_version:
                    self.errors.append('failed update did not restore the old current version')
                serving_code, serving = self.cli('--no-start','daemon','status',check=False)
                if (serving_code or serving.get('data',{}).get('running') is not True
                        or serving.get('data',{}).get('daemon_version') != args.old_version):
                    self.errors.append('old daemon is not serving after failed update')
            elif args.expect_refusal:
                if not code or code==124:
                    self.errors.append('expected refusal did not return a normal nonzero result')
            elif code and not args.feed and args.successor_fault!='sqlite':
                self.errors.append(f'update exited {code}')
            if args.feed and not args.fail_new_daemon and not args.expect_refusal:
                # On the in-app path OLD's CLI follows OLD's worker, whose
                # record may call an update Failed that NEW's windows accept
                # (#3877). NEW serving and NEW's windows decide; the exit is noted.
                if code == 124:
                    self.errors.append('the in-app update timed out')
                elif code:
                    self.notes.append(f'OLD\'s `daemon upgrade` exited {code}')
                serving_code, serving = self.cli('--no-start','daemon','status',check=False)
                serving_error = in_app_serving_error(
                    self.root, serving_code, serving, args.old_version, args.new_version,
                    same_protocol=same_protocol,
                )
                if serving_error:
                    self.errors.append(serving_error)
                elif same_protocol and serving.get('data',{}).get('daemon_version') == args.old_version:
                    self.notes.append(
                        f'same-protocol in-app update kept compatible {args.old_version} daemon serving; '
                        f'current and CLI switched to {args.new_version}'
                    )
                code = 0 if code != 124 else code
            reopened = ['main','second']+(['empty'] if args.empty_window else [])
            try:
                self.wait_windows(reopened,timeout=args.reopen_timeout,version=args.old_version if args.fail_new_daemon or args.expect_refusal else args.new_version if code==0 else None)
            except RuntimeError as exc:
                self.errors.append(str(exc))
            if not code and not args.fail_new_daemon and not args.expect_refusal:
                # What the person sees decides the outcome. On the in-app path
                # OLD's worker writes status.json, and a worker older than NEW
                # may record Failed for an update NEW's windows rightly accept.
                _, self.shown_updated = self.watch_shown_update(args.new_version)
                incomplete = update_completed(self.root,args.new_version)
                status, _ = update_status(self.root)
                known = [reason for reason in incomplete if args.feed and OLD_PROTOCOL_VERDICT.search(reason)
                         and (status or {}).get('version') == args.new_version]
                self.notes += [f'OLD\'s worker recorded (#3877): {reason}' for reason in known]
                self.errors += [reason for reason in incomplete if reason not in known]
                # Seen only by chance (see watch_shown_update), so only a
                # sighting is worth a note.
                if self.shown_updated:
                    self.notes.append('a window confirmed "Updated to cagents '+args.new_version+'": '
                                      +', '.join(self.shown_updated))
            if args.queue_behind:
                result = queued.verify(self,new_version=args.new_version,phases=self.update_phases,
                                       owners=self.daemon_owners,held_expected=args.send_while_draining,
                                       wait_for_idle='--wait-for-idle' in args.upgrade_arg,
                                       update_logs=sorted((self.root/'logs').glob('update-*.log')))
                self.queued_summary = queued.summary(result)
            self.verify_carried(args)
            if args.permission_reviewer:
                evidence, errors = reviewer.verify(self)
                (self.root/'records/after/permission-reviewer.json').write_text(
                    json.dumps(evidence,indent=2,sort_keys=True)+'\n')
                self.errors += errors
                retried = json.loads((self.root/reviewer.EVIDENCE).read_text()).get('retried')
                if retried:
                    self.notes.append(retried)
                if not errors:
                    self.notes.append('The built-in Permission reviewer carried over the reviewer, on, with its reuse '
                                      'time, decision and opt-out, and closed its agents: '
                                      +', '.join(sorted(evidence['reviewers_closed'])))
            _, transcript_errors = queued.verify_transcripts(self.root,transcripts,self.root/'records/after/transcripts.json')
            self.errors += transcript_errors
            self.notes.append(f'{len(transcripts)} Claude transcripts saved before the update; '
                              f'{len(transcripts)-len(transcript_errors)} unchanged prefixes after it')
            # The shared recovery verifier qualifies paused presentations before
            # inspecting them. Capture again afterwards to retain the final UI.
            self.call('record','after',timeout=150)
            source_version = args.old_version if args.fail_new_daemon or args.expect_refusal else None
            restored_chats = self.capture_chats('after',source_version=source_version)
            self.capture_console('after')
            self.verify_unfinished('updated')
            code, _ = self.call('record','after',timeout=150,check=False)
            if code:
                self.errors.append('after record has evidence gaps')
            if args.feed and args.old_version == '0.2.4' and source_version is None:
                codex = next((view['selection']['session'] for view in baseline_chats
                              if view['provider'] == 'codex'), None)
                if codex is not None:
                    before, after = (records.read_json(self.root/'records'/name/'snapshot.json')
                                     for name in ('before','after'))
                    paused, _ = records.verified_pauses(before, after)
                    if codex['id'] not in paused:
                        restored = next(view['selection']['session'] for view in restored_chats
                                        if view['provider'] == 'codex')
                        verify_codex_resume(before, after, codex, restored)
                        self.notes.append(f'Codex provider resumed original thread {codex["launch"]["session_id"]}')
            if args.expect_console_refusal:
                self.errors.extend(refusal_preserved_processes(self.root/'records'))
            if args.expect_refusal:
                self.errors.extend(expected_refusal(self.root,args.expect_refusal,args.old_version))
            self.observe(self.root/'records/after/windows.json',shots='after')
            if args.plain_restart:
                import rehearse_update_restart
                recovered = self.root/'recovered'
                recovered.mkdir()
                for name in ('ui-chats-after.json','ui-console-after.json'):
                    source = self.root/name
                    if source.exists():
                        shutil.copyfile(source,recovered/name)
                for name in ('records/after','shots'):
                    shutil.copytree(self.root/name,recovered/name)
                rehearse_update_restart.restart(self,args.new_version)
                self.observe(self.root/'records/after/windows.json',shots='after-restart')
            code, _ = self.call('compare','before','after',timeout=30,check=False)
            if code:
                self.errors.append('comparison found regressions or missing evidence; see comparison step')
            # Answered only now: a run that ends takes its background agent off
            # the inventory just compared.
            self.verify_automation('updated')
            # A terminal the comparison misses says nothing of what a restart
            # keeps, so only another failure skips it.
            if args.restart_after_update and len(self.errors) == bool(code):
                self.restart_after_update(args.new_version,reopened)
                self.verify_unfinished('restarted')
                self.verify_automation('restarted')
            if args.reopen_existing_only and not self.errors:
                self.reopen_existing_only(args.new_version)
            if args.new_terminal_after_restore and not self.errors:
                self.new_terminal_after_restore(args.new_version,args.expect_terminal_restart_failure)
            if args.bundled_ceditor and not self.errors:
                self.verify_bundled_ceditor(args.new_version)
            if args.go_back:
                unfinished.go_back(self, args, visible_phrase)
        except Exception as exc:
            failure = str(exc)
            self.errors.append(failure)
            # The later destructive test must never overwrite the verified
            # preservation inventory captured before its intentional stop.
            if not (self.root/'new-terminal-after-restore.json').exists():
                self.call('record','after',timeout=150,check=False)
        finally:
            self.finish_checkpoint_watch()
            if (self.errors or failure) and (self.root/'logs').is_dir():
                self.failure_console_snapshot()
            if ((self.root/'records/before/snapshot.json').exists()
                    and (self.root/'records/after/snapshot.json').exists()
                    and not any(step['command'][0]=='compare' for step in self.steps)):
                code, _ = self.call('compare','before','after',timeout=30,check=False)
                if code:
                    self.errors.append('comparison found regressions or missing evidence')
            code, _ = self.call('stop',timeout=150,check=False)
            if code:
                self.errors.append('cleanup failed; inspect private processes and native lock')
            elapsed = time.monotonic()-start
            admission = self.root/'desktop/slot-wait-seconds'
            timings = [f'Total duration: {elapsed:.3f}s']
            if admission.is_file():
                waited = float(admission.read_text())
                timings += [f'Native desktop admission: {waited:.3f}s',
                            f'Duration excluding native desktop admission: {elapsed-waited:.3f}s']
            report = [f'Rehearsal: {self.root}',f'OLD: {args.old_version}',f'NEW: {args.new_version}',
                      f'Ceditor: {"bundled" if args.bundled_ceditor else args.ceditor or "disabled"}',
                      *timings,
                      f'Outcome: {"FAIL" if self.errors else "PASS"}', '', 'Regressions / evidence gaps:',
                      *self.errors, '', 'Notes:', *self.notes, '', 'Steps (seconds, exit):']
            for step in self.steps:
                report += [f'{step["seconds"]:.3f}s exit={step["exit"]}: {" ".join(step["command"])}']
                if step['command'][0] in ('compare','install') or (step['exit'] and step['command'][0] not in ('seed','update')):
                    report.append(step['output'])
            if getattr(self,'queued_summary',None):
                report += ['', f'Queued work (records/after/queued-work.json):', *self.queued_summary]
            report += ['', 'Update transcript (includes every prompt and refusal):']
            for path in sorted((self.root/'logs').glob('update-*.log')):
                report += [str(path),path.read_text(errors='replace')]
            receipt = self.root/'records/after/recovery-current.json'
            if receipt.exists():
                report += ['', f'Fresh readiness and inventory verification: {receipt}', receipt.read_text()]
            policy=self.root/'existing-only.json'
            if policy.exists():
                report += ['',f'Existing-only UI process replacement: {policy}',policy.read_text()]
            action=self.root/'new-terminal-after-restore.json'
            if action.exists():
                report += ['',f'Explicit daemon stop and native New terminal action: {action}',action.read_text()]
            for side in ('before','after','existing-only'):
                views = self.root/f'ui-chats-{side}.json'
                if views.exists():
                    report += ['', f'Native chat selection evidence: {views}']
                    for view in json.loads(views.read_text()):
                        selected = view['selection']
                        report.append(f'{side} {view["provider"]} {view["slot"]}: card={selected["card"]} '
                                      f'channel={selected["channel"]} session={selected["session"]["id"]} '
                                      f'thread={selected["session"]["launch"].get("session_id")} '
                                      f'screenshot={view["shot"]}')
            seeds = self.root/'seeds.json'
            if seeds.exists():
                report += ['', 'Seed verification (full inventories and diagnostics: seeds.json):']
                evidence = json.loads(seeds.read_text())
                for item in evidence['items']:
                    status = [a.get('state') for a in item.get('verified_agents',[])]
                    report.append(f'{item["state"]}: exit={item.get("exit")} states={status} verified chats={len(item.get("verified_chats",[]))} terminals={len(item.get("verified_terminals",[]))} channels={len(item.get("verified_channels",[]))}')
                    if item['state']=='old-prepare-refusal' or 'verified_status' in item:
                        details = item.get('verified_status',item.get('response'))
                        if item['state']=='old-prepare-refusal':
                            report.append(json.dumps(details,sort_keys=True))
                        else:
                            data = details.get('data',{})
                            run = data.get('run') or {}
                            report.append('status: '+json.dumps({'state':run.get('state'),'result':run.get('result'),'error':details.get('error')},sort_keys=True))
                report += evidence['errors']
            self.root.mkdir(parents=True, exist_ok=True)
            (self.root/'report.txt').write_text('\n'.join(report)+'\n')
            (self.root/'steps.json').write_text(json.dumps(self.steps,indent=2)+'\n')
            print(f'Report: {self.root}/report.txt')
        return int(bool(self.errors or failure or any(s['command'][0]=='compare' and s['exit'] for s in self.steps)))


def requires_working(args):
    return (getattr(args,'require_working',False) or args.working=='i' or args.codex_never_confirm_interrupt
            or args.codex_never_confirm_close or args.require_prepared)


def seed_options(parser):
    parser.add_argument('--untitled',type=int,choices=(0,1,2),default=2)
    parser.add_argument('--no-codex',action='store_true')
    parser.add_argument('--no-console',action='store_true',help='seed native chats and ordinary terminals without a managed agent console')
    parser.add_argument('--no-child',action='store_true')
    for flag in ('ignore-term','no-init','exit-mid-turn','uncarryable','unreachable'):
        parser.add_argument('--'+flag,action='store_true')
    parser.add_argument('--ended-provider',action='store_true',
                        help="also open a Codex chat and kill its provider after its first turn, as a crash would, so the update reviews a conversation whose provider already stopped")
    parser.add_argument('--permission-reviewer',action='store_true',
                        help="for a source with its own Permission reviewer (0.2.9 to 0.2.12): turn it on through OLD's "
                             "`cagents permission-reviewer`, have it approve a Codex chat's request and turn it off for "
                             "that chat; after the update the built-in automation must carry it over and close its agents")
    parser.add_argument('--scale-chats',type=int,default=0,metavar='N',
                        help='also open N idle chats with long transcripts, every third Codex, as a long-running daemon holds')
    parser.add_argument('--scale-entries',type=int,default=400,metavar='COUNT',
                        help='earlier messages each scale chat replays (default 400)')
    parser.add_argument('--scale-bytes',type=int,default=1536,metavar='BYTES',
                        help='approximate size of each replayed message (default 1536)')
    parser.add_argument('--queue-behind',type=int,default=0,metavar='N',
                        help=f'queue N prompts, and one message after the first, behind {queued.AGENT}\'s running turn; after the update each must run once, in order, on NEW')
    parser.add_argument('--background-agents',action='store_true',
                        help=f'also open {carried.SUBAGENT_CHAT}, a Claude chat whose busy first turn starts two background agents (#5571)')
    parser.add_argument('--held-approval',action='store_true',
                        help='also open a Claude and a Codex chat whose turns wait for the person to allow a command; after the update each must still take the answer, or say that it stopped')
    parser.add_argument('--automation-work',action='store_true',
                        help='also create a scheduled automation with a run in the background that waits for the person; after the update both must be there and the run must take the answer. A branch then marked for the steward queue must stay marked through --restart-after-update and --go-back unconverted')
    parser.add_argument('--turn-seconds',type=int,default=0,metavar='SECONDS',
                        help=f'each turn {queued.AGENT} starts, the first included, ends by itself after SECONDS unless interrupted')


def desktop_seconds(args):
    """How long the run needs its desktop, within what a native slot allows."""
    # Going back installs and opens the windows twice more.
    seconds = 1500 if args.go_back else 900
    if args.queue_behind:
        # The windows are compared after the running turn, each queued prompt
        # and the one message have had their turn.
        seconds += (args.queue_behind + 2) * args.turn_seconds
    return min(seconds, 1800)


def seed_flags(args):
    flags = ['--untitled',str(args.untitled)]
    if args.queue_behind:
        flags += ['--queue-behind',str(args.queue_behind)]
    if args.turn_seconds:
        flags += ['--turn-seconds',str(args.turn_seconds)]
    if args.scale_chats:
        flags += ['--scale-chats',str(args.scale_chats),'--scale-entries',str(args.scale_entries),
                  '--scale-bytes',str(args.scale_bytes)]
    for flag in ('no_codex','no_console','no_child','ignore_term','no_init','exit_mid_turn','uncarryable','unreachable','ended_provider',
                 'background_agents','permission_reviewer','held_approval','automation_work'):
        if getattr(args,flag):
            flags.append('--'+flag.replace('_','-'))
    return flags


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root')
    parser.add_argument('shell')
    commands=parser.add_subparsers(dest='command',required=True)
    run=commands.add_parser('run')
    for prefix in ('old','new'):
        for field in ('dir','version','installer'):
            run.add_argument('--'+prefix+'-'+field,required=True)
    editor = run.add_mutually_exclusive_group()
    editor.add_argument('--ceditor',metavar='BIN_DIR')
    editor.add_argument('--bundled-ceditor',action='store_true',
                        help='after a successful update, launch the installed ceditor and verify the mapped editor and running daemon belong to NEW')
    run.add_argument('--feed',metavar='DIR',help="update in the app, as a person does, instead of through NEW's staged CLI: OLD's own `daemon upgrade --version NEW` finds NEW in this file feed (scripts/release feed), and OLD's update worker runs the update. The feed must serve the archive in --new-dir")
    run.add_argument('--empty-window',action='store_true',help="also open a window holding nothing, after seeding: reopened, it reports ready at once, so its first read of the update's status races OLD's worker still verifying NEW")
    run.add_argument('--restart-after-update',action='store_true',help="after the update close every window, stop NEW's daemon and reopen the windows, as after a reboot: they must still show no failure, and a Complete update must stay Complete")
    run.add_argument('--unsent-text',action='store_true',help='type into a chat in each window before the update and send nothing; the text must still be there after it, and after --restart-after-update and --go-back')
    run.add_argument('--go-back',choices=('converted','unconverted'),
                     help="after the update, run OLD again: converted follows docs/daemon.md and converts the shared store first; unconverted only selects OLD. Either then selects NEW again")
    run.add_argument('--answer',default='yes')
    run.add_argument('--yes',action='store_true')
    run.add_argument('--working',default='',help='typed at the working-agents choice; empty waits for them')
    run.add_argument('--require-working',action='store_true',help='reject this case before updating unless the exact seeded Codex parent is still active; required for an intentional Enter/wait case')
    run.add_argument('--natural-idle',action='store_true',help='wait for normal completion of the original Codex parent before the baseline review; require its exact idle Resumes (1) review')
    run.add_argument('--stop',default='',help='typed at the destructive stop list; empty cancels')
    run.add_argument('--upgrade-arg',action='append',default=[],help='use --upgrade-arg=--interrupt, for example')
    run.add_argument('--expect-console-refusal', action='store_true', help='with --fail-new-daemon, require console refusal before startup and preserve all work')
    run.add_argument('--fail-new-daemon', action='store_true', help='fail private candidate startup; require old current, serving daemon and preserved work')
    run.add_argument('--successor-fault',choices=('sqlite','fence'),
                     help='lock the shared workspace across activation, or retain the standby launch fence past the first startup wait')
    run.add_argument('--reopen-existing-only',action='store_true',help='after a healthy update reopen both UI windows with --restore-existing-only; require unchanged daemon, providers and work')
    run.add_argument('--new-terminal-after-restore',action='store_true',help='after verified existing-only reopening deliberately stop the private daemon, then open and use a new terminal through the same native UI')
    run.add_argument('--expect-terminal-restart-failure',action='store_true',help='before example only: require the native new-terminal action to fail with no daemon after the deliberate stop')
    run.add_argument('--reopen-timeout',type=float,default=45)
    run.add_argument('--expect-refusal',choices=('interrupt','cancel','window-startup'),help='require the exact refusal and unchanged old service, install, windows and inventory')
    run.add_argument('--require-prepared',action='store_true',help='require this fresh job to reach source-bound Prepared before recovery')
    run.add_argument('--plain-restart',action='store_true',help='after verified recovery, crash only the private daemon and start it normally; verify the original census again')
    run.add_argument('--codex-pause',type=float,default=6,help='offline Codex turn pause in seconds (maximum 300)')
    run.add_argument('--stall-window-after-flush',metavar='SLOT',help='injected fault: SIGSTOP that source window (main or a --window slot) once it records final_flush complete=true, so it lingers holding its slot as a1 did')
    run.add_argument('--stall-suppress-flush',action='store_true',help='injected fault, with --stall-window-after-flush: also remove that final_flush record, so the update cannot prove the save')
    run.add_argument('--stall-under-lock',action='store_true',help='injected fault, with --stall-window-after-flush: SIGSTOP the window while its final_flush append still holds the diagnostics lock; the trace records whether the stop landed under it')
    run.add_argument('--stall-resume-after',type=float,metavar='SECONDS',help='injected fault, with --stall-window-after-flush: SIGCONT the stalled window after this long')
    run.add_argument('--codex-never-confirm-interrupt',action='store_true',help='offline peer acknowledges interrupt without settling the turn')
    run.add_argument('--codex-never-confirm-close',action='store_true',help='offline peer retains its connection to force Prepared recovery')
    run.add_argument('--send-while-draining',action='store_true',help=f'with --queue-behind, send {queued.AGENT} one more prompt once the confirmed update waits for turns to finish; it must wait for NEW')
    run.add_argument('--close-while-waiting',action='store_true',
                     help='with --upgrade-arg=--wait-for-idle, close a listed chat and terminal and rename a chat while the confirmed update waits; it must not ask again')
    run.add_argument('--terminals-in-handover',action='store_true',
                     help='have one terminal exit by itself and open another as the daemon is handed over; the update must still be verified')
    run.add_argument('--kill-holder-in-handover',action='store_true',
                     help='kill a terminal\'s holder as the daemon is handed over; the update must be recorded unverified, so the run reports FAIL, and its Notes say whether it was')
    run.add_argument('--confirm-twice',action='store_true',
                     help='make terminals impossible to preserve after the first confirmation until the update asks again, then confirm the same update again')
    run.add_argument('--hold-modifier',action='store_true',help='press the New terminal shortcut in a new focused terminal, so it never sees that modifier released (#5564)')
    run.add_argument('--held-tui',action='store_true',help='with --hold-modifier, run vi in the terminal holding the modifier: an idle, unviewed TUI (#5564)')
    run.add_argument('--expect-continued-run',action='store_true',
                     help=f'require the run of {carried.CODEX_AGENT} the update stopped to carry on and succeed as the same run '
                          '(#5571); needs a --codex-pause that outlasts the update prompt, such as 90')
    seed_options(run)
    seed_options(commands.add_parser('seed'))
    wait=commands.add_parser('wait')
    wait.add_argument('names',nargs='+')
    observe=commands.add_parser('observe')
    observe.add_argument('output')
    lock=commands.add_parser('wait-native-lock')
    lock.add_argument('--fd',type=int,action='append',required=True,help='one per native slot, slot 0 first')
    lock.add_argument('--queue-fd',type=int)
    lock.add_argument('--parent-pid',type=int,required=True)
    staged=commands.add_parser('staged-candidate')
    staged.add_argument('archive_dir')
    staged.add_argument('version')
    staged.add_argument('installer')
    staged.add_argument('--record',metavar='STAGE_LOG')
    args=parser.parse_args()
    if args.command=='run' and args.natural_idle and (requires_working(args) or args.no_codex
            or args.working or args.yes or args.upgrade_arg or args.fail_new_daemon or args.expect_refusal
            or any(getattr(args,flag) for flag in ('no_init','exit_mid_turn','ignore_term','uncarryable','unreachable'))
            or args.answer.lower() not in ('yes','y')):
        parser.error('--natural-idle requires ordinary yes, a seeded Codex chat, and no working/fault/override/refusal modes')
    if args.command == 'run' and requires_working(args) and approved_in_advance(args):
        parser.error('working cases forbid --yes because the actual working choice must be observed')
    if args.command in ('run','seed') and (args.queue_behind < 0 or args.turn_seconds < 0):
        parser.error('--queue-behind and --turn-seconds must not be negative')
    if args.command in ('run','seed'):
        # The message, and the prompt sent while draining, wait in the same queue.
        room = queued.MAX_QUEUED - 1 - int(getattr(args,'send_while_draining',False))
        if args.queue_behind > room:
            parser.error(f'--queue-behind takes at most {room}: the daemon holds {queued.MAX_QUEUED} prompts and '
                         'messages behind a run, the message and any prompt sent while draining among them')
    if args.command == 'run' and args.queue_behind and (args.fail_new_daemon or args.expect_refusal):
        parser.error('--queue-behind measures work after a completed update; it cannot be combined with '
                     '--fail-new-daemon or --expect-refusal')
    if args.command == 'run' and args.queue_behind and not args.turn_seconds:
        parser.error('--queue-behind needs --turn-seconds: the update carries the Claude chat, running turn '
                     'and all, so its queue moves only once that turn ends by itself')
    if args.command == 'run' and args.held_tui and not args.hold_modifier:
        parser.error('--held-tui runs vi in the terminal --hold-modifier leaves holding a modifier')
    if args.command == 'run' and args.expect_continued_run and args.no_codex:
        parser.error('--expect-continued-run checks the seeded Codex agent')
    if args.command == 'run' and args.expect_continued_run and '--wait-for-idle' in args.upgrade_arg:
        parser.error('--expect-continued-run needs an update that stops the Codex turn, not --wait-for-idle')
    if args.command == 'run' and args.send_while_draining and not args.queue_behind:
        parser.error('--send-while-draining sends to the agent --queue-behind queues for')
    if args.command == 'run' and any(getattr(args,name) for name in during.SWITCHES) and (
            args.fail_new_daemon or args.expect_refusal or args.successor_fault):
        parser.error('changing work during the update cannot be combined with --fail-new-daemon, --expect-refusal or --successor-fault')
    if args.command == 'run' and args.close_while_waiting and (args.no_codex or '--wait-for-idle' not in args.upgrade_arg):
        parser.error('--close-while-waiting needs a Codex turn to wait for and --upgrade-arg=--wait-for-idle')
    if args.command == 'run' and args.terminals_in_handover and args.kill_holder_in_handover:
        parser.error('--terminals-in-handover requires a verified update and --kill-holder-in-handover an unverified one')
    if args.command == 'run' and args.confirm_twice and (args.feed or approved_in_advance(args)):
        parser.error('--confirm-twice rehearses the worker of NEW and the review it asks again, without --feed or --yes')
    if args.command in ('run','seed') and (args.scale_chats < 0 or args.scale_entries < 0 or args.scale_bytes < 0):
        parser.error('--scale-chats, --scale-entries and --scale-bytes must not be negative')
    if args.command == 'run' and args.scale_chats and (requires_working(args) or args.natural_idle):
        parser.error('--scale-chats takes minutes to seed, longer than the Codex turn a working or natural-idle case observes')
    if args.command == 'run' and not 0 < args.codex_pause <= 300:
        parser.error('--codex-pause must be between 0 and 300 seconds')
    if args.command=='run' and args.stall_window_after_flush is None and (
            args.stall_suppress_flush or args.stall_under_lock or args.stall_resume_after is not None):
        parser.error('--stall-suppress-flush, --stall-under-lock and --stall-resume-after require --stall-window-after-flush')
    if args.command == 'run' and args.restart_after_update and (args.expect_refusal or args.fail_new_daemon or args.ceditor):
        parser.error('--restart-after-update requires a successful update without --ceditor, whose own service would outlive the restart')
    if args.command == 'run' and (args.unsent_text or args.held_approval or args.automation_work or args.go_back) and (
            args.expect_refusal or args.fail_new_daemon or args.successor_fault):
        parser.error('--unsent-text, --held-approval, --automation-work and --go-back check a completed update')
    if args.command == 'run' and args.go_back and (args.ceditor or args.new_terminal_after_restore):
        parser.error('--go-back stops the daemon that --ceditor and --new-terminal-after-restore use')
    if args.command == 'run' and args.bundled_ceditor and (args.expect_refusal or args.fail_new_daemon or args.expect_terminal_restart_failure):
        parser.error('--bundled-ceditor requires a successful update and serving NEW daemon')
    if args.command == 'run' and args.plain_restart and (args.expect_refusal or args.fail_new_daemon):
        parser.error('--plain-restart requires a successful recovery scenario')
    if args.command == 'run' and args.expect_console_refusal and (not args.fail_new_daemon or args.no_console):
        parser.error('--expect-console-refusal requires --fail-new-daemon and a seeded console')
    if args.command == 'run' and args.reopen_existing_only and (args.fail_new_daemon or args.no_codex or args.ceditor):
        parser.error('--reopen-existing-only requires a healthy update with Claude and Codex and no ceditor')
    if args.command == 'run' and args.new_terminal_after_restore and not args.reopen_existing_only:
        parser.error('--new-terminal-after-restore requires --reopen-existing-only')
    if args.command == 'run' and args.expect_terminal_restart_failure and not args.new_terminal_after_restore:
        parser.error('--expect-terminal-restart-failure requires --new-terminal-after-restore')
    if args.command in ('run','seed') and args.ended_provider and args.no_codex:
        parser.error('--ended-provider opens a Codex chat; it cannot be combined with --no-codex')
    if args.command in ('run','seed') and args.permission_reviewer and args.no_codex:
        parser.error('--permission-reviewer runs the reviewer on Codex; it cannot be combined with --no-codex')
    if args.command == 'run' and args.permission_reviewer and (args.fail_new_daemon or args.expect_refusal):
        parser.error('--permission-reviewer checks NEW after a completed update')
    if args.command == 'run' and args.feed and args.fail_new_daemon:
        parser.error('--feed installs the published archive; it cannot inject a startup failure with --fail-new-daemon')
    if args.command == 'run' and args.successor_fault and (
            args.feed or args.fail_new_daemon or args.expect_refusal or args.stall_window_after_flush
            or args.restart_after_update or args.plain_restart or not args.no_console or not args.no_codex):
        parser.error('--successor-fault requires a staged update with --no-console and --no-codex, without another startup fault or restart')
    if args.command == 'run' and args.require_working and args.no_codex:
        parser.error('--require-working requires the seeded Codex chat')
    rehearsal=Rehearsal(args.root,args.shell)
    try:
        if args.command=='staged-candidate':
            print(staged_candidate(args.root,args.archive_dir,args.version,args.installer,
                                   record=args.record is not None,transcript=args.record))
            return 0
        if args.command=='wait-native-lock':
            return wait_native_lock(args.root,args.fd,args.parent_pid,args.queue_fd)
        if args.command=='wait':
            rehearsal.wait_windows(args.names)
            return 0
        if args.command=='observe':
            rehearsal.observe(args.output)
            return 0
        return rehearsal.run(args) if args.command=='run' else rehearsal.seed(args)
    except (RuntimeError,OSError,ValueError) as exc:
        print(f'rehearse-update: {exc}',file=sys.stderr)
        return 2


if __name__=='__main__':
    sys.exit(main())
