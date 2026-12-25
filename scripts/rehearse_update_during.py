#!/usr/bin/python3
"""What changes in a person's work while a confirmed update is under way.

Each switch opens its own chats and terminals once the before record is taken,
so the comparison neither expects them to stay nor to go.

- `--close-while-waiting` closes a listed chat and a listed terminal and
  renames another chat while the update waits for turns to finish. The answer
  must stand.
- `--terminals-in-handover` has a terminal's program exit by itself as the
  daemon is handed over, and opens another terminal as soon as a daemon takes
  it. The update must still be verified.
- `--kill-holder-in-handover` kills a terminal's holder, and so its program, at
  the same moment. The update must be recorded unverified and name it.
- `--confirm-twice` makes terminals impossible to preserve once the confirmed
  inventory is saved, so that the update asks again, then possible again. The
  same update must then go through.
"""
import json
import os
from pathlib import Path
import signal
import threading
import time

EVIDENCE = 'during-update.json'
SWITCHES = ('close_while_waiting', 'terminals_in_handover', 'kill_holder_in_handover', 'confirm_twice')
UPDATE = 'home/.local/share/cagents-install/.update'
HOLDERS = 'rt/cagents/holders'
CLOSED, RENAMED, NEW_NAME = 'closed-meanwhile', 'renamed-meanwhile', 'Named while it waited'
EXIT_CODE = 3


def holder_pid(root, terminal_id):
    """The process holding TERMINAL_ID, if it is this private user's own."""
    try:
        holder = json.loads((Path(root)/HOLDERS/f'{terminal_id}.json').read_text())['holder']
        proc = Path(f'/proc/{holder["pid"]}')
        env = proc.joinpath('environ').read_bytes().split(b'\0')
        stat = proc.joinpath('stat').read_text().rsplit(')', 1)[1].split()
        argv = proc.joinpath('cmdline').read_bytes().split(b'\0')
    except (OSError, ValueError, KeyError):
        return None
    owned = (f'HOME={root}/home'.encode() in env and b'--cagents-terminal-holder' in argv
             and int(stat[19]) == holder['start'])
    return holder['pid'] if owned else None


def asked_again(phases):
    """Whether the update asked again (while it waited, after it began closing windows)."""
    names = [row['phase'] for row in phases]
    closing = names.index('ClosingWindows') if 'ClosingWindows' in names else len(names)
    waiting = names.index('WaitingForIdle') if 'WaitingForIdle' in names else closing
    return 'AwaitingConfirmation' in names[waiting:closing], 'AwaitingConfirmation' in names[closing:]


def exit_code(shown):
    """The exit code `terminal show` records for a terminal that has ended."""
    continuity = (((shown.get('data') or {}).get('terminal') or {}).get('session') or {}).get('continuity')
    for state in ('exited', 'relaunch_available'):
        if isinstance(continuity, dict) and isinstance(continuity.get(state), dict):
            return (continuity[state].get('last_exit') or {}).get('code')
    return None


class During:
    def __init__(self, rehearsal, args):
        self.rehearsal, self.root = rehearsal, rehearsal.root
        self.chosen = [name for name in SWITCHES if getattr(args, name)]
        self.evidence, self.errors, self.threads = {}, [], []
        self.ended = threading.Event()
        self.go = self.root/'handover-started'

    def open(self):
        """Open what the chosen switches change, before the update lists it."""
        if not self.chosen:
            return
        alpha = str(self.root/'home/src/alpha')
        def spawn(noun, *argv):
            _, response = self.rehearsal.cli(noun, 'spawn', *argv, project='alpha')
            opened = response['data'][noun]
            return opened['id'] if noun == 'agent' else opened['session']['id']
        chats = []
        if 'close_while_waiting' in self.chosen:
            for name in (CLOSED, RENAMED):
                self.evidence[name] = spawn('agent', '--provider', 'claude', '--surface', 'chat', '--name', name,
                                            f'Hello from {name}')
                chats.append(self.evidence[name])
            self.evidence['closed_terminal'] = spawn('terminal', '--cwd', alpha, '--', 'sleep', '86400')
        if 'terminals_in_handover' in self.chosen:
            self.evidence['exiting_terminal'] = spawn(
                'terminal', '--cwd', alpha, '--', 'bash', '-c',
                f'until [ -e {self.go} ]; do sleep .1; done; exit {EXIT_CODE}')
        if 'kill_holder_in_handover' in self.chosen:
            self.evidence['killed_terminal'] = spawn('terminal', '--cwd', alpha, '--', 'sleep', '86400')
        deadline = time.monotonic()+30
        while chats and time.monotonic() < deadline:
            settled = {agent['id'] for agent in self.rehearsal.listed_agents()
                       if agent['state'] in ('idle', 'succeeded')}
            chats = [chat for chat in chats if chat not in settled]
            time.sleep(.2)
        if chats:
            self.errors.append('case-invalid: the chats to close and rename did not finish their first turn')
        time.sleep(2)

    def start(self):
        for name in self.chosen:
            thread = threading.Thread(target=self.attempt, args=(name,), daemon=True)
            self.threads.append(thread)
            thread.start()

    def attempt(self, name):
        try:
            getattr(self, name)()
        except Exception as error:  # the thread's failure must reach the report
            self.errors.append(f'{name}: {error!r}')

    def wait(self, condition, what):
        while True:
            ended = self.ended.is_set()
            if found := condition():
                return found
            if ended:
                raise RuntimeError(f'case-invalid: the update ended before {what}')
            self.ended.wait(.02)

    def reached(self, phase):
        self.wait(lambda: any(row['phase'] == phase for row in self.rehearsal.update_phases), phase)

    def close_while_waiting(self):
        self.reached('WaitingForIdle')
        for command in (('pane', 'rename', NEW_NAME, '--pane', self.evidence[RENAMED]),
                        ('agent', 'close', self.evidence[CLOSED]),
                        ('terminal', 'close', self.evidence['closed_terminal'])):
            self.rehearsal.cli('--no-start', *command)
        self.evidence['changes_made'] = time.time()

    def terminals_in_handover(self):
        self.reached('Installing')
        self.go.touch()
        def opened():
            code, response = self.rehearsal.cli('--no-start', 'terminal', 'spawn', '--cwd', str(self.root/'home/src/alpha'),
                                                '--', 'sleep', '86400', check=False, timeout=15)
            if code:
                time.sleep(.3)
                return None
            return response['data']['terminal']['session']['id']
        self.evidence['late_terminal'] = self.wait(opened, 'a daemon opened a terminal')
        self.evidence['opened_late'] = time.time()

    def kill_holder_in_handover(self):
        pid = holder_pid(self.root, self.evidence['killed_terminal'])
        if pid is None:
            raise RuntimeError('case-invalid: could not identify the terminal holder to kill')
        self.reached('Installing')
        if holder_pid(self.root, self.evidence['killed_terminal']) != pid:
            raise RuntimeError('case-invalid: the terminal holder changed before the hand-over')
        os.kill(pid, signal.SIGKILL)
        self.evidence['killed_holder'] = pid

    def confirm_twice(self):
        self.wait(lambda: any((self.root/UPDATE).glob('*.census.json')), 'its inventory was saved')
        holders = self.root/HOLDERS
        # The name `rehearse-update stop` restores if this run is cut short.
        saved = holders.with_name('holders.rehearsal-saved')
        holders.rename(saved)
        try:
            holders.write_text('rehearse-update: preservation unavailable\n')
            self.wait(lambda: asked_again(self.rehearsal.update_phases)[1], 'it asked again')
        finally:
            holders.unlink(missing_ok=True)
            saved.rename(holders)

    def finish(self):
        """Judge the update that has just ended, and keep what was found."""
        self.ended.set()
        for thread in self.threads:
            thread.join(30)
            if thread.is_alive():
                self.errors.append('a change made during the update was still under way when it ended')
        phases = self.rehearsal.update_phases
        waiting, closing = asked_again(phases)
        if 'confirm_twice' in self.chosen and not closing:
            self.errors.append('the update did not ask again after it had saved its inventory')
        try:
            if 'close_while_waiting' in self.chosen:
                self.verify_closed(phases, waiting)
            if {'terminals_in_handover', 'kill_holder_in_handover'} & set(self.chosen):
                self.verify_outcome(phases)
        except (OSError, ValueError, KeyError) as error:
            self.errors.append(f'the update left no evidence to judge: {error!r}')
        (self.root/EVIDENCE).write_text(json.dumps(
            {**self.evidence, 'phases': phases, 'errors': self.errors}, indent=2, sort_keys=True)+'\n')
        return [f'during the update: {error}' for error in self.errors]

    def verify_closed(self, phases, asked):
        closing = next((row['time'] for row in phases if row['phase'] == 'ClosingWindows'), None)
        if closing is None or self.evidence.get('changes_made', closing) >= closing:
            self.errors.append('case-invalid: the chat and terminal were not closed before the update stopped waiting')
        if asked:
            self.errors.append('closing a chat and a terminal and renaming a chat withdrew the answer')
        listed = {agent['id'] for agent in self.rehearsal.listed_agents()}
        if self.evidence.get(RENAMED) not in listed or self.evidence.get(CLOSED) in listed:
            self.errors.append('the renamed chat is gone or the closed one is back')

    def verify_outcome(self, phases):
        state = self.root/UPDATE
        job = json.loads((state/'status.json').read_text())['id']
        outcome = json.loads((state/f'{job}.recovery.json').read_text())['outcome']
        self.evidence['outcome'] = outcome
        if 'kill_holder_in_handover' in self.chosen:
            lost = [*outcome.get('missing', ()), *outcome.get('changed', ())]
            if outcome['state'] != 'unverified' or self.evidence['killed_terminal'] not in lost:
                self.errors.append(f'the killed terminal was not reported: the outcome is {outcome["state"]}')
            else:
                self.rehearsal.notes.append('the update was recorded unverified for the killed terminal, as it must be; '
                                            'the failed update below is this case')
            return
        if outcome['state'] != 'usable':
            self.errors.append(f'a terminal that ended or opened left the update {outcome["state"]}: {outcome.get("detail")}')
        _, shown = self.rehearsal.cli('--no-start', 'terminal', 'show', self.evidence['exiting_terminal'], check=False)
        if exit_code(shown) != EXIT_CODE:
            self.errors.append('case-invalid: the terminal that ended has no recorded exit')
        complete = next((row['time'] for row in phases if row['phase'] == 'Complete'), None)
        if complete is None or self.evidence.get('opened_late', complete) >= complete:
            self.errors.append('case-invalid: no terminal opened before the update was complete')
