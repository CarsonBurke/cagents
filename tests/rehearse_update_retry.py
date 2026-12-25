#!/usr/bin/python3
"""Pure retry orchestration contracts; no build, daemon or compositor."""
import argparse
import copy
import io
import json
from pathlib import Path
import re
import sys
import tempfile
import subprocess
import unittest
from unittest.mock import DEFAULT, patch

REPOSITORY = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPOSITORY / 'scripts'))
import rehearse_update_retry as retry
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 60

WORK = {'claude_chat_launches': 3, 'claude_user_prompts': 4, 'codex_chat_launches': 1,
        'codex_thread_starts': 1, 'codex_turn_starts': 1}


class ProductWords(unittest.TestCase):
    """What the rehearsal reads from the product, held against the product's source."""

    def test_the_review_groups_are_the_ones_the_review_prints(self):
        printed = re.findall(r'\(\s*Outcome::\w+,\s*"([^"]+)",', (REPOSITORY / 'src/update/review.rs').read_text())
        self.assertEqual(list(retry.REVIEW_GROUPS), printed)

    def test_every_question_the_update_asks_is_recognized(self):
        source = (REPOSITORY / 'src/update/terminal_review.rs').read_text()
        choice = re.search(r'fn read_review_choice_from\(.*?let prompt = (.*?);\n', source, re.S).group(1)
        questions = [json.loads(literal) for literal in re.findall(r'"(?:[^"\\]|\\.)*"', choice)]
        self.assertGreater(len(questions), 1)
        for question in questions:
            with self.subTest(question=question):
                matched = retry.pty.PROMPTS.fullmatch(question.encode())
                self.assertIsNotNone(matched)
                self.assertEqual(matched.lastgroup, 'working' if ' i: ' in question else 'confirm')
        stops = re.findall(r'push_str\(("(?:[^"\\]|\\.)*Anything else cancels(?:[^"\\]|\\.)*")\)',
                           (REPOSITORY / 'src/update/floor_display.rs').read_text())
        self.assertEqual(len(stops), 1)
        self.assertEqual(retry.pty.PROMPTS.search(json.loads(stops[0]).encode()).lastgroup, 'stop')

    def test_a_failed_start_is_reported_in_the_words_the_release_waits_for(self):
        self.assertIn(f'"{retry.FAILED_START}{{error}}"', (REPOSITORY / 'src/update/installed.rs').read_text())

    def test_every_file_the_rehearsal_runs_is_pinned_during_a_run(self):
        run = re.findall(r'\$tool_root/([\w./-]+)', (REPOSITORY / 'scripts/rehearse-update').read_text())
        modules = [f'scripts/{path.name}' for path in (REPOSITORY / 'scripts').glob('rehearse*')]
        files = {name for name in run if (REPOSITORY / name).is_file()}
        self.assertTrue(files)
        self.assertLessEqual(files | set(modules), set(retry.fixture_sources()))


class RetryRun(unittest.TestCase):
    """`run_retry` itself, with the rehearsal's shell commands replaced."""

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(dir='/var/tmp')
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name) / 'root'
        self.prefix = self.root / 'home/.local/share/cagents-install'
        self.current = self.prefix / 'current'
        self.candidate = self.prefix / 'versions/new'
        self.calls = []
        # What a test makes go wrong.
        self.broken = None
        self.at_desktop = RuntimeError('the desktop was asked for')
        self.rehearsal = retry.RetryRehearsal(self.root, 'unused')
        for target, name, value in ((self.rehearsal, 'call', self.call),
                                    (self.rehearsal, 'require_fixture_state', lambda: None),
                                    (retry.socket, 'gethostname', lambda: 'fw16')):
            patcher = patch.object(target, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def serve(self, version):
        self.current.unlink(missing_ok=True)
        self.current.symlink_to(f'versions/{version}')

    def call(self, *args, **_):
        args = tuple(map(str, args))
        self.calls.append(args)
        output = ''
        if args[0] == 'init':
            (self.prefix / 'versions/old').mkdir(parents=True)
        elif '--select' in args:
            if self.broken != 'select':
                self.serve(args[args.index('--select') + 1])
            elif self.current.resolve() == self.candidate:
                self.serve('old')
        elif args[0] == 'install':
            self.serve('old')
        elif args[0] == 'stage':
            if self.broken == 'stage':
                raise RuntimeError('stage did not print the exact installed upgrade command')
            (self.candidate / 'bin').mkdir(parents=True)
            words = 'other words' if self.broken == 'words' else retry.FAILED_START
            for name in ('cagents', 'cagents-ui', 'cagentsd'):
                (self.candidate / 'bin' / name).write_text(words)
            owner = 'another' if self.broken == 'owner' else 'old'
            retry.write_json(self.candidate / '.deferred-owner.json', {'owner_version': owner})
            self.serve('new')
            archive = self.root / 'archive'
            archive.write_text('archive')
            retry.write_json(self.root / 'staged-candidate.json', {
                'command': [str(self.candidate / 'bin/cagents'), 'daemon', 'upgrade'], 'current': str(self.candidate),
                'archive': str(archive), 'archive_sha256': retry.sha256(archive)})
        elif args[:2] == ('env', 'cc'):
            if self.broken == 'compiler':
                raise RuntimeError('no compiler')
            Path(args[args.index('-o') + 1]).write_bytes(b'injector')
        elif 'inspect-pending-update-recovery' in args:
            output = json.dumps({'ok': True, 'data': {'pending': self.broken == 'pending'}})
        elif args[-1] == 'diagnostics':
            output = json.dumps({'ok': True, 'data': {'products': [
                {'product': 'daemon', 'readable': self.broken != 'diagnostics', 'records': []}]}})
        elif args[0] == 'desktop' and self.at_desktop:
            raise self.at_desktop
        return 0, output

    def run_retry(self, mode):
        args = argparse.Namespace(mode=mode, codex_pause=1, no_console=False, ceditor=None,
                                  old_dir='old-dir', old_version='old', old_installer='old-install.sh',
                                  new_dir='new-dir', new_version='new', new_installer='new-install.sh')
        with patch('sys.stdout', io.StringIO()), patch('sys.stderr', io.StringIO()):
            self.rehearsal.run_retry(args)
        return json.loads((self.root / 'retry-result.json').read_text())['error']

    def test_the_update_is_staged_and_checked_before_a_desktop_is_held(self):
        for mode in ('cancel', 'startup'):
            with self.subTest(mode=mode):
                self.setUp()
                self.assertEqual(self.run_retry(mode), 'the desktop was asked for')
                steps = [args[0] for args in self.calls]
                self.assertLess(steps.index('stage'), steps.index('desktop'))
                self.assertEqual(self.current.resolve(), self.candidate)
                # Built, but not under the name the private user's programs load.
                self.assertEqual((self.root / '.fixture/startup-bind.next.so').exists(), mode == 'startup')
                self.assertFalse((self.root / '.fixture/startup-bind.so').exists())

    def test_a_wrong_assumption_stops_the_rehearsal_before_a_desktop_is_held(self):
        for broken, error in (('stage', 'did not print'), ('owner', 'deferred owner'), ('words', 'failed start'),
                              ('select', 'did not select'), ('compiler', 'no compiler'),
                              ('pending', 'retained recovery'), ('diagnostics', 'diagnostics are unavailable')):
            with self.subTest(broken=broken):
                self.setUp()
                self.broken = broken
                self.assertIn(error, self.run_retry('startup'))
                self.assertNotIn('desktop', [args[0] for args in self.calls])

    def test_the_second_update_applies_the_staged_version_the_rollback_put_aside(self):
        for mode in ('cancel', 'startup'):
            with self.subTest(mode=mode):
                self.setUp()
                self.at_desktop = None
                attempts = []

                def attempt(name, command, cancelled, baseline):
                    attempts.append((name, command, self.current.resolve().name))
                    if name == 'second':
                        raise RuntimeError('the second update was started')
                    if not cancelled:
                        self.serve('old')
                    directory = self.root / 'retry/first'
                    (directory / 'job').mkdir(parents=True)
                    (directory / 'job/one.log').write_text('')
                    return 1, directory, 'one'

                def record(name):
                    for directory in (self.root / 'shots', self.root / 'records' / name):
                        directory.mkdir(parents=True, exist_ok=True)
                    return {'serving': {}}

                with patch.multiple(self.rehearsal, attempt=attempt, record=record, capture_chats=DEFAULT,
                                    capture_console=DEFAULT, wait_windows=DEFAULT), \
                        patch.multiple(retry, activity=lambda root: dict(WORK), require_restored=DEFAULT,
                                       reattachment_evidence=lambda before, after: {}, disarm_after_restore=DEFAULT,
                                       archive_job=lambda *_: {'id': 'one'}):
                    self.assertEqual(self.run_retry(mode), 'the second update was started')
                command = [str(self.candidate / 'bin/cagents'), 'daemon', 'upgrade']
                self.assertEqual(attempts, [('first', command, 'new'), ('second', command, 'new')])


class RetryAdmission(unittest.TestCase):
    def test_a_cancelled_update_keeps_the_staged_version_owned_by_the_old_one(self):
        with tempfile.TemporaryDirectory(dir='/var/tmp') as temporary:
            root = Path(temporary)
            prefix = root / 'home/.local/share/cagents-install'
            for version in ('old', 'new'):
                (prefix / 'versions' / version).mkdir(parents=True)
            (prefix / 'current').symlink_to('versions/new')
            retry.write_json(root / 'staged-candidate.json', {'current': str(prefix / 'versions/new')})
            owner = prefix / 'versions/new/.deferred-owner.json'
            snapshot = {'serving': {'proof': 'old'}, 'processes': [
                {'pid': 7, 'start_ticks': 1, 'executable': '/private/bin/cagents-ui'}]}
            with patch.object(retry, 'workload_preserved'), patch.object(retry.restart, 'owned_daemon', return_value=82):
                retry.write_json(owner, {'owner_version': 'old'})
                self.assertEqual(retry.require_restored(root, snapshot, snapshot, 'old', cancelled=True), 82)
                # A failed update has to put the old version back.
                with self.assertRaisesRegex(RuntimeError, 'did not restore'):
                    retry.require_restored(root, snapshot, snapshot, 'old', cancelled=False)
                retry.write_json(owner, {'owner_version': 'another'})
                with self.assertRaisesRegex(RuntimeError, 'deferred owner'):
                    retry.require_restored(root, snapshot, snapshot, 'old', cancelled=True)

    def test_each_attempt_requires_one_review_and_actual_prompt_consent(self):
        header = 'Update cagents old -> new\r\n'
        confirm = '[rehearsal prompt=\'Proceed? [Y/n] \' answer=\'no\']\n'
        self.assertEqual(retry.review_prompts(header + confirm, True)[0]['kind'], 'confirm')
        accepted = confirm.replace("answer='no'", "answer='yes'")
        self.assertEqual(retry.review_prompts(header + accepted, False)[0]['answer'], 'yes')
        idle = "[rehearsal prompt='Enter: review what stops   n: cancel' answer='yes']\n"
        self.assertEqual(retry.review_prompts(header + idle, False)[0]['kind'], 'confirm')
        self.assertEqual(retry.review_prompts(header + idle.replace("answer='yes'", "answer='no'"), True)[0]['kind'], 'confirm')
        for bad in (header, header + header + confirm, header + accepted,
                    header + idle.replace("answer='yes'", "answer='i'"),
                    header + "[rehearsal prompt='unrecognized' answer='no']\n"):
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                retry.review_prompts(bad, True)

    def test_provider_replay_is_a_hard_failure(self):
        before = {'claude_chat_launches': 3, 'claude_user_prompts': 3,
                  'codex_chat_launches': 1, 'codex_thread_starts': 1, 'codex_turn_starts': 1}
        retry.require_no_replay(before, dict(before))
        retry.require_no_replay(before, {**before, 'codex_chat_launches': 2})
        for key in ('claude_chat_launches', 'claude_user_prompts', 'codex_thread_starts', 'codex_turn_starts'):
            after = {**before, key: before[key] + 1}
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                retry.require_no_replay(before, after)

    def test_shared_paused_history_violation_remains_a_hard_failure(self):
        with patch.object(retry.records, 'compare', return_value=[{
                'regression': True, 'kind': 'paused-history', 'change': 'paused chat resumed'}]):
            with self.assertRaisesRegex(RuntimeError, 'paused chat resumed'):
                retry.workload_preserved({}, {})

    def test_changed_run_or_membership_is_not_covered_by_a_green_comparison(self):
        snapshot = {name: {} for name in retry.records.COLLECTIONS}
        snapshot.update(agents={'a': {'run': 'accepted'}}, stores={})
        with patch.object(retry.records, 'compare', return_value=[]):
            retry.workload_preserved(snapshot, copy.deepcopy(snapshot))
            changed = copy.deepcopy(snapshot)
            changed['agents']['a']['run'] = 'new-run'
            with self.assertRaisesRegex(RuntimeError, 'accepted agent run'):
                retry.workload_preserved(snapshot, changed)
            changed = copy.deepcopy(snapshot)
            changed['terminals']['extra'] = {}
            with self.assertRaisesRegex(RuntimeError, 'membership'):
                retry.workload_preserved(snapshot, changed)

    def test_console_relaunch_uses_each_hops_real_source_receipt(self):
        root = '/private'
        def proof(incarnation):
            return {'host_session_id': 'host', 'boot_id': 'boot', 'host_incarnation': incarnation}
        def snapshot(incarnation, version):
            program = f'{root}/home/.local/share/cagents-install/versions/{version}/bin/cagents'
            return {'root': root, 'errors': [], 'serving': proof(incarnation), 'windows': {}, 'sessions': {},
                    'channels': {}, 'projects': {}, 'processes': [],
                    'terminals': {'terminal': {'program': program, 'state': 'running'}},
                    'agents': {'agent': {'agent': {'id': 'agent', 'console': {'id': 'terminal',
                        'launch': {'program': program, 'arguments': ['agent', 'console', 'agent']}}},
                        'run': 'original-run', 'state': 'Running'}},
                    'stores': {'sessions': {'rows': {'cards': [{'card_id': 'console', 'workspace_id': 'workspace',
                        'ordinal': 0, 'kind_tag': 'terminal', 'existence': 'open'}], 'terminal_recipes': [{'card_id': 'console', 'terminal_id': 'terminal'}]}}}}
        def bind_receipt(source, target, transaction):
            census = {'version': 1, 'transaction': transaction, 'source': source['serving']}
            receipt = {'version': 1, 'transaction': transaction, 'census_digest': transaction,
                       'outcome': {'state': 'usable', 'serving': target['serving']}}
            target['recovery'] = {'census': census, 'issued': receipt, 'current': receipt, 'digest': transaction}
            target['target'] = {'version': 'new'}
            target['update_status'] = {'id': transaction, 'version': 'new', 'phase': 'Complete'}
        before, restored, after = snapshot('original', 'old'), snapshot('restored', 'old'), snapshot('target', 'new')
        bind_receipt(before, restored, 'first')
        bind_receipt(restored, after, 'second')
        retry.workload_preserved(before, restored)
        retry.workload_preserved(restored, after)
        retry.workload_identities(before, after)
        with self.assertRaisesRegex(RuntimeError, 'workload preservation failed'):
            retry.workload_preserved(before, after)


class RawJobs(unittest.TestCase):
    def test_first_raw_job_survives_second_status_and_receipt(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as temporary:
            root = Path(temporary)
            state = root / 'home/.local/share/cagents-install/.update'
            state.mkdir(parents=True)
            first, second = 'a' * 36, 'b' * 36
            for identifier, phase in ((first, 'Cancelled'), (second, 'Complete')):
                payload = {'id': identifier, 'phase': phase, 'log_path': str(state / f'{identifier}.log')}
                (state / 'status.json').write_text(json.dumps(payload))
                (state / f'{identifier}.log').write_text('raw-' + identifier)
                (state / f'{identifier}.census.json').write_text('verbatim-census-' + identifier)
                retry.archive_job(root, root / identifier, phase)
            self.assertEqual((root / first / f'{first}.log').read_text(), 'raw-' + first)
            self.assertEqual((root / first / f'{first}.census.json').read_text(), 'verbatim-census-' + first)
            self.assertEqual(json.loads((root / first / 'status.json').read_text())['phase'], 'Cancelled')
            self.assertEqual(json.loads((root / second / 'status.json').read_text())['phase'], 'Complete')

    def test_wrong_phase_or_external_log_cannot_qualify_an_attempt(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as temporary:
            root = Path(temporary)
            state = root / 'home/.local/share/cagents-install/.update'
            state.mkdir(parents=True)
            payload = {'id': 'a' * 36, 'phase': 'Failed', 'log_path': '/outside/log'}
            (state / 'status.json').write_text(json.dumps(payload))
            for phase in ('Failed', 'Cancelled'):
                with self.subTest(phase=phase), self.assertRaises(RuntimeError):
                    retry.archive_job(root, root / 'copy', phase)


class Reattachments(unittest.TestCase):
    def baseline(self):
        return {'fixture_events': [
            {'event': 'listening', 'pid': 10, 'socket': '/private/first.sock'},
            {'event': 'notification', 'method': 'turn/started', 'thread_id': 'parent'},
            {'event': 'notification', 'method': 'turn/started', 'thread_id': 'child'},
            {'event': 'request', 'method': 'thread/resume', 'thread_id': 'parent',
             'pid': 10, 'socket': '/private/first.sock', 'errors': []},
        ]}

    def resume(self, thread, pid=20, socket='/private/second.sock'):
        return {'event': 'request', 'method': 'thread/resume', 'thread_id': thread,
                'pid': pid, 'socket': socket, 'errors': []}

    def test_known_parent_and_child_can_reattach_once_per_identified_listener(self):
        before = self.baseline()
        additions = [{'event': 'listening', 'pid': 20, 'socket': '/private/second.sock'},
                     self.resume('parent'), self.resume('child')]
        after = {'fixture_events': [*before['fixture_events'], *additions]}
        evidence = retry.reattachment_evidence(before, after)
        self.assertEqual(evidence['known_threads'], ['child', 'parent'])
        self.assertEqual(evidence['new_thread_resumes'], additions[1:])
        after['fixture_events'] += [{'event': 'listening', 'pid': 30, 'socket': '/private/third.sock'},
                                   self.resume('parent', 30, '/private/third.sock')]
        self.assertEqual(len(retry.reattachment_evidence(before, after)['new_thread_resumes']), 3)

    def test_unknown_duplicate_unidentified_or_failed_reattachment_is_rejected(self):
        before = self.baseline()
        listener = {'event': 'listening', 'pid': 20, 'socket': '/private/second.sock'}
        cases = ([listener, self.resume('unknown')],
                 [listener, self.resume('parent'), self.resume('parent')],
                 [self.resume('parent', 10, '/private/first.sock')],
                 [self.resume('parent')],
                 [listener, {**self.resume('parent'), 'errors': ['provider refused']}])
        for additions in cases:
            with self.subTest(additions=additions), self.assertRaises(RuntimeError):
                retry.reattachment_evidence(before, {'fixture_events': [*before['fixture_events'], *additions]})

    def test_new_thread_cannot_become_known_from_an_after_update_notification(self):
        before = self.baseline()
        after = {'fixture_events': [*before['fixture_events'],
            {'event': 'listening', 'pid': 20, 'socket': '/private/second.sock'},
            {'event': 'notification', 'method': 'turn/started', 'thread_id': 'new-thread'},
            self.resume('new-thread')]}
        with self.assertRaisesRegex(RuntimeError, 'absent before'):
            retry.reattachment_evidence(before, after)

    def test_event_log_replacement_or_truncation_cannot_hide_a_resume(self):
        before = self.baseline()
        for events in ([], before['fixture_events'][1:], [*before['fixture_events'][:-1], self.resume('child')]):
            with self.subTest(events=events), self.assertRaisesRegex(RuntimeError, 'replaced or truncated'):
                retry.reattachment_evidence(before, {'fixture_events': events})


class ReviewEvidence(unittest.TestCase):
    def test_child_exit_race_before_final_kill_still_reaps_the_reserved_pid(self):
        with patch.object(sys, 'argv', ['pty', '--timeout', '.1', '--', 'unused']), \
                patch.object(retry.pty.pty, 'fork', return_value=(123, 99)), \
                patch.object(retry.pty.time, 'monotonic', side_effect=[0, 1]), \
                patch.object(retry.pty.time, 'sleep'), \
                patch.object(retry.pty.os, 'killpg', side_effect=ProcessLookupError), \
                patch.object(retry.pty.os, 'waitpid', side_effect=[(0, 0)] * 30 + [(123, 0)]) as wait, \
                patch.object(retry.pty.os, 'close') as close, \
                patch.object(retry.pty.signal, 'pthread_sigmask', return_value=set()), \
                patch.object(sys, 'stdout', io.StringIO()):
            self.assertEqual(retry.pty.main(), 124)
        wait.assert_called_with(123, 0)
        close.assert_called_once_with(99)

    def test_second_native_capture_reads_the_restored_baseline(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as temporary:
            root = Path(temporary)
            agent = {'id': 'a', 'placement': {'Channel': 'c'},
                     'spec': {'provider': 'Claude', 'target': {'repository': '/private/project'}},
                     'session': {'Chat': {'launch': {'provider': 'Claude'}}}}
            retry.write_json(root / 'seeds.json', {'items': [{'state': 'named-chat', 'response': {'data': {'agent': agent}}}]})
            retry.write_json(root / 'ui-chats-after-first.json', [])
            for name in ('after-first', 'after'):
                (root / 'records' / name).mkdir(parents=True)
                retry.write_json(root / 'records' / name / 'snapshot.json', {'source': name})
            rehearsal = retry.scenario.Rehearsal(root, 'unused')
            responses = [(0, {'data': {'channels': [{'id': 'c', 'title': 'Chat'}]}}),
                         (0, {'data': {'agent': agent, 'run': {'id': 'r', 'state': 'Succeeded'}}})]
            with patch.object(rehearsal, 'cli', side_effect=responses), \
                    patch.object(rehearsal, 'mapped', side_effect=RuntimeError('native boundary reached')):
                with self.assertRaisesRegex(RuntimeError, 'native boundary reached'):
                    rehearsal.capture_chats('after', baseline='after-first')
            self.assertFalse((root / 'ui-chats-before.json').exists())

    def test_real_confirmation_is_copied_verbatim_before_consent(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as temporary:
            root = Path(temporary)
            (root / '.rehearse-update').write_text(str(root))
            (root / ".cagents-fixture-root").touch()
            state = root / 'home/.local/share/cagents-install/.update'
            state.mkdir(parents=True)
            (root / 'retry/first').mkdir(parents=True)
            path = state / 'status.json'
            raw = b'{"id":"actual-job", "confirmation":{"nonce":"actual-nonce","preview":{}}}\n'
            path.write_bytes(raw)
            path.chmod(0o600)
            retry.pty.capture_review(root, root / 'retry/first/previews', 1)
            self.assertEqual((root / 'retry/first/previews/prompt-1.status.json').read_bytes(), raw)
            path.chmod(0o644)
            with self.assertRaises(ValueError):
                retry.pty.capture_review(root, root / 'retry/first/previews', 2)

    def test_truncated_wrong_target_or_missing_workload_review_cannot_pass(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as temporary:
            folder = Path(temporary)
            baseline = {'terminals': {'t': {}}, 'sessions': {'chat': {'id': 'c'}}}
            preview = {'from_version': 'old', 'candidate': {'version': 'new'}, 'windows': 2,
                       'daemon': {'sessions': [{'id': 'c', 'title': 'Chat', 'disposition': 'waits_for_idle'},
                                               {'id': 't', 'title': 'Shell', 'disposition': 'continues'}]}}
            path = folder / 'prompt-1.status.json'
            raw = {'id': 'actual-job', 'version': 'new', 'confirmation': {'preview': preview}}
            retry.write_json(path, raw)
            body = 'Update cagents old -> new\n2 windows close and reopen.\n  Keep running (1)\n  Working now (1)\n    Chat\n[rehearsal prompt='
            self.assertEqual(retry.reviewed_inventory(body, folder, baseline, 'old', 'new'), 'actual-job')
            self.assertEqual(retry.reviewed_inventory(body.replace('\n', '\r\n'), folder, baseline, 'old', 'new'), 'actual-job')
            for bad in (body.replace('new', 'other'), body.replace('  Working now (1)\n    Chat\n', ''),
                        body.replace('-> new', '-> new-wrong'), body.replace('cagents old', 'cagents old-wrong'),
                        body.replace('    Chat\n', ''), body.replace('2 windows close and reopen.\n', '')):
                with self.subTest(body=bad), self.assertRaises(RuntimeError):
                    retry.reviewed_inventory(bad, folder, baseline, 'old', 'new')
            # A paused pane is listed by its name in the review, not by its saved label.
            preview.update(labels={'t': 'Renamed shell'}, stopped=[{'pane': 't', 'label': 'Shell'}])
            retry.write_json(path, raw)
            paused = body.replace('  Keep running (1)\n', '').replace('[rehearsal', '  Come back paused (1)\n    Renamed shell: reopen it\n[rehearsal')
            self.assertEqual(retry.reviewed_inventory(paused, folder, baseline, 'old', 'new'), 'actual-job')
            with self.assertRaisesRegex(RuntimeError, 'recovery label'):
                retry.reviewed_inventory(paused.replace('Renamed shell', 'Shell'), folder, baseline, 'old', 'new')
            baseline['terminals']['missing'] = {}
            with self.assertRaisesRegex(RuntimeError, 'omitted original'):
                retry.reviewed_inventory(body, folder, baseline, 'old', 'new')

    def test_capture_failure_terminates_the_prompt_child_instead_of_waiting_for_answer(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as temporary:
            root = Path(temporary)
            (root / '.rehearse-update').write_text(str(root))
            (root / ".cagents-fixture-root").touch()
            (root / 'retry/first').mkdir(parents=True)
            # The child outlasts the hang guard, so the helper returning at all
            # shows it ended the child instead of waiting for an answer.
            child = f'import time;print("Proceed? [Y/n] ",flush=True);time.sleep({2 * HANG_GUARD})'
            result = subprocess.run([sys.executable, '-B', retry.pty.__file__, '--review-root', root,
                                     '--review-output', root / 'retry/first/previews', '--', sys.executable, '-c', child],
                                    capture_output=True, text=True, timeout=HANG_GUARD)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('FileNotFoundError', result.stderr)


class FaultRelease(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        (self.root / ".cagents-fixture-root").touch()
        self.candidate = self.root / 'home/.local/share/cagents-install/versions/new'
        (self.root / '.fixture').mkdir()
        (self.root / 'retry/first').mkdir(parents=True)
        (self.root / 'logs').mkdir()
        self.sentinel = self.root / '.fixture/fail-new-daemon.armed'
        self.sentinel.write_text(str(self.candidate / 'bin/cagentsd') + '\n')
        library = self.root / '.fixture/startup-bind.so'
        library.write_bytes(b'private immutable injector')
        retry.write_json(self.root / '.fixture/manifest.json', {'library_sha256': retry.sha256(library)})
        self.log = self.root / 'logs/startup-bind.tsv'
        address = self.root / 'rt/cagents/cagentsd.sock'
        self.log.write_text(f'81\t{self.candidate}/bin/cagentsd\t{address}\tfail-armed\n'
                            f'82\t{self.root}/home/.local/share/cagents-install/versions/old/bin/cagentsd\t{address}\tpass-source\n')

    def release(self):
        retry.disarm_after_restore(self.root, {}, {'serving': {'proof': 'real'}}, 'old', dict(WORK),
                                   self.candidate, retry.FAILED_START + 'the reason', self.diagnostics())

    def diagnostics(self):
        return {'ok': True, 'data': {'products': [{'product': 'daemon', 'readable': True, 'records': [
            {'pid': 81, 'version': 'new', 'run': 'failed-run', 'event': {'kind': 'startup_failed'}},
            {'pid': 81, 'version': 'new', 'run': 'failed-run', 'event': {'kind': 'exit', 'success': False}}]}]}}

    def test_qualified_release_records_explicit_source_bound_disarm(self):
        with patch.object(retry, 'require_restored', return_value=82), patch.object(retry, 'activity', return_value=dict(WORK)):
            self.release()
        self.assertFalse(self.sentinel.exists())
        self.assertTrue(self.sentinel.with_suffix('.disarmed').is_file())
        record = json.loads((self.root / 'retry/first/disarm.json').read_text())
        self.assertEqual(record['source_pid'], 82)
        self.assertEqual(record['event'], 'explicit_fixture_disarm')

    def test_failed_recovery_or_provider_replay_cannot_disarm(self):
        for recovery_error, count in ((True, 4), (False, 5)):
            with self.subTest(recovery_error=recovery_error), patch.object(retry, 'require_restored',
                    side_effect=RuntimeError('recovery not proved') if recovery_error else None, return_value=82), \
                    patch.object(retry, 'activity', return_value={**WORK, 'claude_user_prompts': count}), self.assertRaises(RuntimeError):
                self.release()
            self.assertTrue(self.sentinel.exists())
            self.assertFalse((self.root / 'retry/first/disarm.json').exists())

    def test_release_requires_actual_candidate_error_and_restored_source_bind(self):
        original = self.log.read_text()
        for bad in ('', original.replace('pass-source', 'pass-other'), original.replace('fail-armed', 'pass-disarmed')):
            self.log.write_text(bad)
            with self.subTest(log=bad), patch.object(retry, 'require_restored', return_value=82), \
                    patch.object(retry, 'activity', return_value=dict(WORK)), self.assertRaises(RuntimeError):
                self.release()
            self.assertTrue(self.sentinel.exists())
        self.log.write_text(original)
        with patch.object(retry, 'require_restored', return_value=82), \
                patch.object(retry, 'activity', return_value=dict(WORK)), self.assertRaises(RuntimeError):
            retry.disarm_after_restore(self.root, {}, {'serving': {}}, 'old', dict(WORK), self.candidate, 'unrelated failure', self.diagnostics())
        self.assertTrue(self.sentinel.exists())

    def test_changed_sentinel_and_duplicate_release_fail_closed(self):
        self.sentinel.write_text('another candidate\n')
        with patch.object(retry, 'require_restored', return_value=82), \
                patch.object(retry, 'activity', return_value=dict(WORK)), self.assertRaises(RuntimeError):
            self.release()
        self.assertTrue(self.sentinel.exists())

    def test_changed_injector_cannot_disarm(self):
        (self.root / '.fixture/startup-bind.so').write_bytes(b'another library')
        with patch.object(retry, 'require_restored', return_value=82), \
                patch.object(retry, 'activity', return_value=dict(WORK)), self.assertRaisesRegex(RuntimeError, 'injector bytes changed'):
            self.release()
        self.assertTrue(self.sentinel.exists())

    def test_crash_or_wrong_process_diagnostics_cannot_disarm(self):
        for change in ('pid', 'panic', 'exit'):
            diagnostic = self.diagnostics()
            events = diagnostic['data']['products'][0]['records']
            if change == 'pid':
                events[0]['pid'] = 999
            elif change == 'panic':
                events.append({'pid': 81, 'version': 'new', 'run': 'failed-run', 'event': {'kind': 'panic'}})
            else:
                events[1]['event']['success'] = True
            with self.subTest(change=change), patch.object(retry, 'require_restored', return_value=82), \
                    patch.object(retry, 'activity', return_value=dict(WORK)), self.assertRaisesRegex(RuntimeError, 'normal startup-error exit'):
                retry.disarm_after_restore(self.root, {}, {'serving': {}}, 'old', dict(WORK), self.candidate,
                                           retry.FAILED_START + 'the reason', diagnostic)
            self.assertTrue(self.sentinel.exists())


if __name__ == '__main__':
    unittest.main()
