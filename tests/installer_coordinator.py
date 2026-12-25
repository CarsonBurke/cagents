#!/usr/bin/env python3
"""Run the real installer with private coordinator/host process fixtures.

The fixtures exercise archive extraction, coordinator selection, re-entry and
publication without compiling Rust, opening windows or starting a real daemon.
They do not replace the Rust source-inspection or install-guard contracts.
"""
import contextlib
import fcntl
import gzip
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
VERSION = "9.9.9"
JOB = "00000000-0000-4000-8000-000000000001"
TOP = f"cagents-{VERSION}"
SOURCE_EDITOR_LINK = "../lib/ceditor/current/bin/ceditor"
# What install.sh requires of an archive that carries the CEF browser host.
BROWSER_REQUIRED = (
    "bin/browser/cagents-browser",
    "bin/browser/libcef.so",
    "bin/browser/icudtl.dat",
    "bin/browser/v8_context_snapshot.bin",
    "bin/browser/resources.pak",
    "bin/browser/chrome_100_percent.pak",
    "bin/browser/chrome_200_percent.pak",
    "bin/browser/locales/en-US.pak",
    "share/doc/cagents/CEF-CREDITS.html",
)
EDITOR_MEMBERS = (
    "bin/ceditor",
    "share/applications/io.github.cagents.ceditor.desktop",
    "share/icons/hicolor/scalable/apps/io.github.cagents.ceditor.svg",
)
# Preparation deliberately runs syncfs. Parallel gate compilation can leave
# substantial shared-filesystem writeback ahead of this private fixture tree.
INSTALL_TIMEOUT_SECONDS = 60

COORDINATOR = r'''
import fcntl, hashlib, json, os, pathlib, signal, subprocess, sys, time
args = sys.argv[1:]
log = pathlib.Path(os.environ['FIXTURE_CALLS'])
def record(event, **fields):
    with log.open('a') as output:
        output.write(json.dumps(dict(event=event, **fields)) + '\n')
fence = os.environ.get('FIXTURE_LAUNCH_FENCE')
def inherited_fence_is_valid():
    descriptor = os.environ['CAGENTS_UI_UPDATE_GUARD_FD']
    if not fence:
        return descriptor == 'fixture-only'
    return os.path.sameopenfile(int(descriptor), os.open(fence, os.O_RDONLY)) and fence_state() == 'held'
def fence_state():
    probe = os.open(fence, os.O_RDONLY)
    try:
        fcntl.flock(probe, fcntl.LOCK_SH | fcntl.LOCK_NB)
        return 'free'
    except BlockingIOError:
        return 'held'
    finally:
        os.close(probe)
forbidden = os.environ.get('FIXTURE_FORBIDDEN_CLI')
if forbidden and pathlib.Path(sys.argv[0]).resolve() == pathlib.Path(forbidden):
    pathlib.Path(os.environ['FIXTURE_FORBIDDEN_EXECUTION']).write_text('executed\n')
    sys.exit(97)
# Fixture-only readiness is represented by a private marker, never a native
# serving socket. Census/receipt envelopes still use the production schema.
fixture_proof = {'host_session_id': 'fixture-daemon', 'boot_id': 'fixture-boot',
                 'host_incarnation': 'fixture-incarnation'}
replacement_proof = dict(fixture_proof, host_session_id='fixture-replacement',
                         host_incarnation='fixture-replacement-incarnation')
replace_after_compatibility = os.environ.get('FIXTURE_REPLACE_AFTER_COMPATIBLE_STATUS')
commands = ('coordinate-install', 'verify-install-guard', 'record-deferred-install', 'select-install')
if len(args) == 2 and args[0] in commands and args[1] == '--help':
    print('Options:\n  --stage-only  Preserve the running application')
elif args[0] == 'coordinate-install':
    executable = pathlib.Path(sys.argv[0]).resolve()
    helper = executable.with_name('cagentsd')
    # The real coordinator resolves this exact sibling, never a PATH fallback.
    inspected = subprocess.run([str(helper), '--inspect-upgrade-source', 'fixture'],
                               check=True, capture_output=True, text=True)
    assert json.loads(inspected.stdout) == {'Ok': {'stopped': [], 'stopped_windows': [], 'labels': {}}}
    record('coordinate', executable=str(executable), helper=str(helper),
           mode=helper.stat().st_mode & 0o777,
           executable_sha256=hashlib.sha256(executable.read_bytes()).hexdigest(),
           helper_sha256=hashlib.sha256(helper.read_bytes()).hexdigest())
    installer = args[args.index('--installer') + 1]
    child_args = args[args.index('--') + 1:]
    environment = dict(os.environ, CAGENTS_UI_UPDATE_GUARD_FD='fixture-only')
    result = subprocess.run(['/bin/sh', installer, *child_args], env=environment)
    if os.environ.get('FIXTURE_CANCELLED_AS_IT_FINISHES'):
        # The installer passes the signal on, too late to stop this.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.kill(os.getppid(), signal.SIGTERM)
        time.sleep(0.2)
    if result.returncode == 0 and os.environ.get('FIXTURE_SELECT_BEFORE_RETIRING_STAGE'):
        assert '--stage-for-upgrade' in child_args
        prefix = pathlib.Path(child_args[child_args.index('--prefix') + 1])
        version = child_args[child_args.index('--version') + 1]
        assert (prefix / 'versions' / version / '.cagents-local-candidate-v1').is_file()
        selected = prefix / '.fixture-selection'
        selected.symlink_to(f'versions/{version}')
        selected.replace(prefix / 'current')
    sys.exit(result.returncode)
elif args[0] == 'verify-install-guard':
    assert args in (['verify-install-guard'], ['verify-install-guard', '--stage-only'])
    assert inherited_fence_is_valid()
    stage_only = args[1:] == ['--stage-only']
    versions = pathlib.Path(os.environ.get('FIXTURE_PREFIX', os.devnull)) / 'versions'
    record('verify', stage_only=stage_only,
           versions=sorted(path.name for path in versions.iterdir()) if versions.is_dir() else None)
    if os.environ.get('FIXTURE_WINDOWS_PREPARED') and not stage_only:
        print('application windows have not finished closing', file=sys.stderr)
        sys.exit(1)
elif args[:2] == ['record-deferred-install', '--stage-only']:
    assert len(args) == 6 and args[2] == '--prefix' and args[4] == '--version-root'
    assert inherited_fence_is_valid()
    version_root = pathlib.Path(args[5])
    assert version_root.parent == pathlib.Path(args[3]) / 'versions'
    assert (version_root / 'bin/cagents').is_file()
    routing = version_root / '.deferred-owner.json'
    with routing.open('x') as marker:
        marker.write('{"version":1,"owner_version":null}\n')
    routing.chmod(0o600)
    if os.environ.get('FIXTURE_INTERRUPT_AFTER_ROUTING'):
        os.kill(os.getppid(), 9)
elif args[:1] == ['ui']:
    record('open-ui', executable=str(pathlib.Path(sys.argv[0]).resolve()))
elif args[0] == 'select-install':
    assert args[1::2] == ['--prefix', '--version-root', '--expect-current']
    assert inherited_fence_is_valid()
    prefix, selected = pathlib.Path(args[2]), pathlib.Path(args[4])
    assert (prefix / 'current').readlink() == pathlib.Path(args[6])
    assert (selected / 'bin/cagents').is_file()
    switch = prefix / '.select-fixture'
    switch.symlink_to(selected.relative_to(prefix))
    switch.replace(prefix / 'current')
elif args[0] == 'take-over-update':
    assert len(args) == 2
    assert inherited_fence_is_valid()
    outcomes = os.environ.get('FIXTURE_TAKE_OVER')
    if outcomes:
        version_root = pathlib.Path(sys.argv[0]).resolve().parents[1]
        assert (version_root / '.cagents-prepared-candidate-v1.json').is_file()
        record('take-over', job=args[1], executable=str(version_root / 'bin/cagents'))
        runs = sum(json.loads(line)['event'] == 'take-over' for line in log.read_text().splitlines())
        outcome = outcomes.split()[runs - 1]
        if outcome in ('updated', 'updated-then-killed'):
            prefix = version_root.parents[1]
            switch = prefix / '.select-fixture'
            switch.symlink_to(version_root.relative_to(prefix))
            switch.replace(prefix / 'current')
        if outcome.endswith('killed'):
            os.kill(os.getpid(), 9)
        sys.exit(outcome == 'failed')
elif args == ['--version'] and os.environ.get('FIXTURE_UPDATE'):
    print('cagents ' + pathlib.Path(sys.argv[0]).resolve().parents[1].name)
elif args == ['update', '--help'] and os.environ.get('FIXTURE_UPDATE'):
    print('Usage: cagents update')
elif args[0] == 'update':
    version_root = pathlib.Path(sys.argv[0]).resolve().parents[1]
    assert args == ['update', version_root.name]
    current = version_root.parents[1] / 'current'
    record('update', executable=str(version_root / 'bin/cagents'), current=str(current.readlink()),
           staged_beside=(version_root / '.cagents-local-candidate-v1').read_text().strip())
    if os.environ['FIXTURE_UPDATE'] == 'went-back':
        print("cagents: It didn't work here, so the old one is back.", file=sys.stderr)
        sys.exit(3)
    switch = current.with_name('.select-fixture')
    switch.symlink_to(version_root.relative_to(current.parent))
    switch.replace(current)
    print('Updated to cagents ' + version_root.name)
elif args[0] == 'settle-editor-install':
    assert len(args) == 2 and os.environ.get('FIXTURE_COMPATIBLE_WORKER')
    record('settle-editor-install', previous=args[1])
elif args[:2] == ['daemon', 'capture-update-census']:
    assert args[2] == '--output' and args[4] == '--candidate-cli' and len(args) == 6
    assert pathlib.Path(args[5]).is_file()
    if replace_after_compatibility:
        assert pathlib.Path(os.environ['FIXTURE_DAEMON_STATE']).read_text() == 'original\n'
    record('census-capture')
    pathlib.Path(args[3]).write_text(json.dumps({'version': 1, 'transaction': '00000000-0000-4000-8000-000000000001',
                                               'source': fixture_proof if replace_after_compatibility else None,
                                               'terminals': [], 'chats': [],
                                               'checkpoint_before': os.environ.get('FIXTURE_CHECKPOINT_BEFORE')}, separators=(',', ':')))
elif args[:2] == ['daemon', 'settle-interrupted-update'] and os.environ.get('FIXTURE_INTERRUPTED_UPDATE'):
    # The real command asks in the terminal; its own tests cover the answers.
    if args[2:] == ['--help']:
        print('Usage: cagents daemon settle-interrupted-update')
        sys.exit(0)
    assert args[2] == '--prefix' and args[4:] in ([], ['--yes'], ['--yes', '--ignore-running-agents'])
    assert 'CAGENTS_UI_UPDATE_GUARD_FD' not in os.environ
    record('settle', executable=pathlib.Path(sys.argv[0]).name, prefix=args[3], answers=args[4:])
    answer = os.environ['FIXTURE_INTERRUPTED_UPDATE']
    if answer == 'refused':
        print('cagents: Nothing was changed.', file=sys.stderr)
        sys.exit(1)
    if answer == 'set-aside':
        print('set-aside')
elif args[:2] == ['daemon', 'inspect-pending-update-recovery']:
    assert args[2] == '--candidate-cli' and len(args) in (4, 6)
    if len(args) == 6:
        assert args[4] == '--census'
    record('pending-inspect', executable=str(pathlib.Path(sys.argv[0]).resolve()), candidate=args[3])
    if os.environ.get('FIXTURE_PENDING_RECOVERY'):
        print(f"Run '{args[3]}' --no-start daemon recover-update --checkpoint " + 'a' * 64 + ' --yes', file=sys.stderr)
        sys.exit(1)
elif args[:2] in (['daemon', 'verify-update-census'], ['daemon', 'inspect-update-recovery']):
    import hashlib
    assert args[2] == '--census' and args[4] == '--outcome'
    census_path, outcome_path = pathlib.Path(args[3]), pathlib.Path(args[5])
    census = json.loads(census_path.read_text())
    assert census == {'version': 1, 'transaction': '00000000-0000-4000-8000-000000000001',
                      'source': fixture_proof if replace_after_compatibility else None, 'terminals': [], 'chats': [],
                      'checkpoint_before': os.environ.get('FIXTURE_CHECKPOINT_BEFORE')}
    assert not census_path.stat().st_mode & 0o077
    if args[1] == 'inspect-update-recovery':
        assert args[6] == '--candidate-cli' and len(args) == 8
        flags = set()
    else:
        flags = set(args[6:])
    assert flags <= {'--allow-absent', '--require-original', '--require-absent', '--validate-only'}
    daemon_state = pathlib.Path(os.environ['FIXTURE_DAEMON_STATE'])
    if args[1] == 'verify-update-census' and not flags and os.environ.get('FIXTURE_EXIT_BEFORE_FINAL_CENSUS'):
        daemon_state.unlink(missing_ok=True)
    ready = daemon_state.exists()
    serving = fixture_proof if ready else None
    if ready and replace_after_compatibility and daemon_state.read_text() == 'replacement\n':
        serving = replacement_proof
    if '--require-absent' in flags:
        state, accepted = ('no_source', True) if not ready and census['checkpoint_before'] is None else ('unverified', False)
    elif args[1] == 'inspect-update-recovery':
        state, accepted = 'restart_permitted', True
    elif '--validate-only' in flags:
        state, accepted = 'unverified', True
    elif '--require-original' in flags:
        if ready and (census['source'] == serving or os.environ.get('FIXTURE_COMPATIBLE_WORKER')):
            state, accepted = 'usable', True
        else:
            state, accepted = ('no_source', True) if not ready and '--allow-absent' in flags else ('unverified', False)
    elif ready and not os.environ.get('FIXTURE_CENSUS_VERIFICATION_FAILS'):
        state, accepted = 'usable', True
    elif '--allow-absent' in flags and census['checkpoint_before'] is None:
        state, accepted = 'no_source', True
    else:
        state, accepted = 'unverified', False
    record('census-inspect' if args[1] == 'inspect-update-recovery' else 'census-verify', state=state)
    outcome = {'state': state}
    if state == 'usable':
        outcome.update(serving=serving, terminals=0, chats=0)
    elif state == 'unverified':
        outcome.update(serving=serving,
                       readiness='ready' if ready else None,
                       surviving_terminals=0, expected_terminals=0,
                       missing=[], unexpected=[], changed=[],
                       detail='fixture-only service authorization or readiness is unverified')
    outcome_path.write_text(json.dumps({'version': 1, 'transaction': census['transaction'],
        'census_digest': hashlib.sha256(census_path.read_bytes()).hexdigest(),
        'outcome': outcome, 'checkpoint_before': census['checkpoint_before']}))
    if not accepted:
        print('Terminal readiness is unverified; inspect --no-start daemon status and --no-start terminal list.', file=sys.stderr)
        sys.exit(1)
elif args == ['--json', 'daemon', 'status']:
    record('status')
    if 'FIXTURE_STATUS_REPLY' in os.environ:
        print(os.environ['FIXTURE_STATUS_REPLY'])
        sys.exit(0)
    rewrite = os.environ.get('FIXTURE_STATUS_REWRITES')
    rewritten = log.with_suffix('.status-rewritten')
    if rewrite and not rewritten.exists():
        # One independent write after the check, not a mutating status probe
        # on every cleanup observation of that same path.
        path = pathlib.Path(rewrite)
        path.unlink()
        path.write_text('written during the installation\n')
        rewritten.write_text('done\n')
    daemon_state = pathlib.Path(os.environ['FIXTURE_DAEMON_STATE'])
    data = {'running': daemon_state.exists()}
    if data['running'] and os.environ.get('FIXTURE_EXIT_AFTER_COMPATIBLE_STATUS'):
        data['daemon_version'] = 'old'
        daemon_state.unlink()
        record('compatible-daemon-exited')
    elif data['running'] and replace_after_compatibility:
        data['daemon_version'] = 'old'
        if daemon_state.read_text() == 'original\n':
            daemon_state.write_text('replacement\n')
            record('compatible-daemon-replaced')
    print(json.dumps({'ok': True, 'command': 'daemon.status', 'data': data},
                     separators=(',', ':')))
elif args == ['daemon', 'stop', '--require-empty']:
    record('daemon-stop')
    pathlib.Path(os.environ['FIXTURE_DAEMON_STATE']).unlink()
    if os.environ.get('FIXTURE_UPDATE_DURING_STOP'):
        # An in-app update starting now takes its job lock as update.rs does.
        import fcntl
        state = pathlib.Path(os.environ['FIXTURE_UPDATE_DURING_STOP']) / '.update'
        try:
            state.mkdir(mode=0o700)
        except FileExistsError:
            pass
        lock = os.open(state / 'lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            record('update-started')
        except BlockingIOError:
            record('update-busy')
elif args == ['daemon', 'start', '--help']:
    if os.environ.get('FIXTURE_WORKSPACE_START_PROBE_FAILS'):
        sys.exit(75)
    if not os.environ.get('FIXTURE_LEGACY_WORKSPACE_START'):
        print('Installer handoff: CAGENTS_INSTALL_CANDIDATE_DAEMON')
elif args == ['daemon', 'start']:
    record('daemon-start-fixture', executable=str(pathlib.Path(sys.argv[0]).resolve()),
           workspace_candidate=os.environ.get('CAGENTS_INSTALL_CANDIDATE_DAEMON'))
    starts = sum(json.loads(line)['event'] == 'daemon-start-fixture' for line in log.read_text().splitlines())
    if os.environ.get('FIXTURE_DAEMON_START_FAILS') and (not os.environ.get('FIXTURE_FAIL_FIRST_DAEMON_START') or starts == 1):
        sys.exit(1)
    pathlib.Path(os.environ['FIXTURE_DAEMON_STATE']).write_text('ready\n')
    if os.environ.get('FIXTURE_START_NONZERO_AFTER_READY'):
        sys.exit(1)
elif args[:2] == ['daemon', 'upgrade']:
    record('upgrade', executable=str(pathlib.Path(sys.argv[0]).resolve()), arguments=args[2:])
elif args[:2] in (['daemon', 'store-schema'], ['daemon', 'downgrade-store']) \
        and not os.environ.get('FIXTURE_CLI_PREDATES_STORE_COMMANDS'):
    if args[2:] == ['--help']:
        print('Usage: cagents daemon ' + args[1])
    else:
        # The real command runs its matched sibling daemon's store option.
        helper = pathlib.Path(sys.argv[0]).resolve().with_name('cagentsd')
        option = ['--stored-schema'] if args[1] == 'store-schema' else ['--downgrade-store', *args[2:]]
        completed = subprocess.run([str(helper), *option], capture_output=True, text=True)
        sys.stdout.write(completed.stdout)
        sys.exit(completed.returncode)
else:
    # An older command line rejects a subcommand it does not know.
    raise AssertionError(args)
'''

INSPECTOR = r'''
import json, os, pathlib, sys
args = sys.argv[1:]
def record(event, **fields):
    with pathlib.Path(os.environ['FIXTURE_CALLS']).open('a') as output:
        output.write(json.dumps(dict(event=event, source=SOURCE, **fields)) + '\n')
if args == ['--stored-schema']:
    record('stored-schema')
    if os.environ.get('FIXTURE_STORED_SCHEMA_FAILS'):
        sys.exit(1)
    # Empty when there is no store yet.
    print(os.environ.get('FIXTURE_STORED_SCHEMA', '22'))
elif args[:1] == ['--downgrade-store']:
    selection = os.environ.get('FIXTURE_SELECTION_AT_DOWNGRADE')
    if selection:
        assert pathlib.Path(selection).resolve() == pathlib.Path(sys.argv[0]).resolve().parents[1]
    record('downgrade-store', target=args[1])
    if os.environ.get('FIXTURE_DOWNGRADE_FAILS'):
        sys.exit(1)
elif args == ['--inspect-upgrade-source', 'fixture']:
    record('inspect')
    print(json.dumps({'Ok': {'stopped': [], 'stopped_windows': [], 'labels': {}}}))
else:
    # A release before the converter would start a daemon here.
    record('unexpected', args=args)
    sys.exit(2)
'''


@unittest.skipUnless(
    platform.system() == "Linux" and platform.machine() == "x86_64" and os.getuid() != 0,
    "the installer requires an ordinary Linux x86_64 user",
)
class InstallerCoordinator(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-installer-coordinator-")
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.home = self.directory / "home with spaces"
        self.home.mkdir()
        self.runtime = self.directory / "runtime"
        self.runtime.mkdir(mode=0o700)
        self.downloads = self.directory / "downloads"
        self.downloads.mkdir()
        self.tools = self.directory / "tools"
        self.tools.mkdir()
        self.prefix = self.directory / "prefix with spaces"
        self.calls = self.directory / "calls.jsonl"
        # No credentials, caller authority or live application paths cross
        # into the subprocess. Any accidental network access fails the fixture.
        self.environment = {
            "PATH": str(self.tools) + os.pathsep + os.defpath,
            "HOME": str(self.home),
            "XDG_DATA_HOME": str(self.home / "data"),
            "XDG_CONFIG_HOME": str(self.home / "config"),
            "XDG_RUNTIME_DIR": str(self.runtime),
            "TMPDIR": str(self.downloads),
            "FIXTURE_CALLS": str(self.calls),
            "FIXTURE_DAEMON_STATE": str(self.directory / "daemon-ready"),
            "FIXTURE_SYNC_CALL": str(self.directory / "sync-call"),
        }
        self.executable(self.tools / "getconf", '#!/bin/sh\nprintf "glibc 2.99\\n"\n')
        self.executable(self.tools / "sync", '#!/bin/sh\nprintf "%s\\n" "$*" > "$FIXTURE_SYNC_CALL"\n'
                        '[ -z "${FIXTURE_SYNC_FAIL:-}" ] || exit 7\nexec /usr/bin/sync "$@"\n')
        for name in ("curl", "wget", "gh"):
            self.executable(self.tools / name, '#!/bin/sh\nexit 97\n')
        self.executable(self.tools / "cagentsd", '#!/bin/sh\nexit 96\n')
        # The installer keeps every version while a program that may be ours hides which one it is.
        # Some tests start such a program, and the suite's parts run side by side, so each test sees
        # only those that it started itself.
        find, awk = (shutil.which(name, path=os.defpath) for name in ("find", "awk"))
        self.executable(self.tools / "find", f"""#!/bin/sh
[ "$1" = /proc ] || exec {find} "$@"
{find} "$@" | {awk} -F '\\t' '
    $2 == "" {{
        pid = $1
        sub(".*/", "", pid)
        while (pid + 0 > 1 && pid + 0 != {os.getpid()}) {{
            status = "/proc/" pid "/status"
            pid = 0
            while ((getline line < status) > 0) if (split(line, field) == 2 && field[1] == "PPid:") pid = field[2]
            close(status)
        }}
        if (pid + 0 != {os.getpid()}) next
    }}
    {{ print }}'
""")
        # The real user manager must never see a fixture's boot unit.
        self.systemctl_calls = self.directory / "systemctl-calls"
        self.executable(
            self.tools / "systemctl",
            f'#!/bin/sh\nprintf "%s\\n" "$*" >> \'{self.systemctl_calls}\'\n'
            'if [ "$2" = show ]; then printf "%s\\n" "${FIXTURE_SYSTEMD_FRAGMENT-}"; fi\n',
        )
        self.executable(
            self.tools / "busctl",
            '#!/bin/sh\n'
            'case "${DBUS_SESSION_BUS_ADDRESS-}" in\n'
            '    "unix:path=/fixture/session-bus") ;;\n'
            '    "") [ "${FIXTURE_BUS_RUNTIME_UNAVAILABLE-0}" = 0 ] || exit 1 ;;\n'
            '    *) exit 1 ;;\n'
            'esac\n'
            'case "$4 $8" in\n'
            '    "call GetUnitFileLinks") printf "%s\\n" "${FIXTURE_SYSTEMD_LINKS-as 0}" ;;\n'
            '    "get-property UnitPath") printf "%s\\n" "${FIXTURE_SYSTEMD_PATHS-as 0}" ;;\n'
            '    "get-property Environment") printf "%s\\n" "${FIXTURE_SYSTEMD_ENVIRONMENT-as 0}" ;;\n'
            '    *) exit 2 ;;\n'
            'esac\n',
        )
        self.payload = self.directory / TOP
        self.python(self.payload / "bin/cagents", COORDINATOR)
        self.python(self.payload / "bin/cagentsd", "SOURCE = 'candidate'\n" + INSPECTOR)
        self.executable(self.payload / "bin/cagents-ui", '#!/bin/sh\nexit 98\n')
        self.executable(self.payload / "bin/cagents-dictate", '#!/bin/sh\nexit 95\n')
        # The installer, not the archive, decides the helper's mode.
        (self.payload / "bin/cagents-dictate").chmod(0o700)
        self.executable(self.payload / "bin/cagents-uninstall", (ROOT / "packaging/cagents-uninstall").read_text())
        self.write(self.payload / "bin/.cagents-ui-lease-v1", "1\n")
        for name in ("applications/dev.cagents.Cagents.desktop",
                     "autostart/dev.cagents.Cagents.Daemon.desktop",
                     "icons/hicolor/scalable/apps/dev.cagents.Cagents.svg",
                     "icons/hicolor/128x128/apps/dev.cagents.Cagents.png",
                     "metainfo/dev.cagents.Cagents.metainfo.xml", "doc/cagents/LICENSE",
                     "doc/cagents/THIRD-PARTY-NOTICES"):
            source = "LICENSE" if name == "doc/cagents/LICENSE" else "packaging/" + Path(name).name
            path = self.payload / "share" / name
            path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / source, path)
        self.checksums = self.directory / "SHA256SUMS"
        self.package()

    def package(self, *, exclude=(), version=VERSION, extra_members=()):
        top = f"cagents-{version}"
        self.archive = self.directory / f"{top}-x86_64-unknown-linux-gnu.tar.gz"
        excluded = {f"{top}/{member}" for member in ((exclude,) if isinstance(exclude, str) else exclude)}
        with tarfile.open(self.archive, "w:gz") as archive:
            archive.add(self.payload, arcname=top,
                        filter=lambda entry: None if entry.name in excluded else entry)
            for entry in extra_members:
                archive.addfile(entry)
        self.checksums.write_text(f"{hashlib.sha256(self.archive.read_bytes()).hexdigest()}  {self.archive.name}\n")
        self.environment.update(CAGENTS_ARCHIVE=str(self.archive), CAGENTS_CHECKSUMS=str(self.checksums))

    @staticmethod
    def write(path, text):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def executable(self, path, text):
        self.write(path, text)
        path.chmod(0o755)

    def python(self, path, body):
        self.executable(path, f"#!{sys.executable}\n" + body)

    def install(self, *options, version=VERSION, pass_fds=()):
        command = ["/bin/sh", str(ROOT / "install.sh"), "--prefix", str(self.prefix)]
        if version is not None:
            command.extend(("--version", version))
        command.extend(options)
        with subprocess.Popen(command, env=self.environment, cwd=self.directory,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              text=True, start_new_session=True, pass_fds=pass_fds) as process:
            try:
                stdout, stderr = process.communicate(timeout=INSTALL_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired:
                # The fixture coordinator and inner installer are in this
                # private process group. A deadline must not orphan them.
                try:
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                stdout, stderr = process.communicate()
                self.fail(f"installer fixture exceeded {INSTALL_TIMEOUT_SECONDS}s: {command!r}\n"
                          f"stdout: {stdout}\nstderr: {stderr}")
            return subprocess.CompletedProcess(command, process.returncode, stdout, stderr)

    def events(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()]

    def installed_cli(self, *, guarded, version="old"):
        previous = self.prefix / "versions" / version / "bin"
        previous.mkdir(parents=True)
        self.write(self.prefix / ".cagents-install-root", "cagents install root\n")
        (self.prefix / "current").symlink_to(f"versions/{version}")
        if guarded:
            self.python(previous / "cagents", COORDINATOR)
            self.python(previous / "cagentsd", "SOURCE = 'installed'\n" + INSPECTOR)
        else:
            self.executable(previous / "cagents", '#!/bin/sh\nexit 64\n')
        return previous

    def assert_installed(self, result, source):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"Installed cagents {VERSION}", result.stdout)
        self.assertEqual(os.readlink(self.prefix / "current"), f"versions/{VERSION}")
        installed = self.prefix / "current/bin"
        for name in ("cagents", "cagentsd", "cagents-ui"):
            self.assertEqual((installed / name).read_bytes(), (self.payload / "bin" / name).read_bytes())
        if (self.payload / "bin/cagents-dictate").exists():
            helper = installed / "cagents-dictate"
            self.assertEqual(helper.read_bytes(), (self.payload / "bin/cagents-dictate").read_bytes())
            self.assertEqual(stat.S_IMODE(helper.stat().st_mode), 0o755)
        self.assertEqual(os.readlink(self.home / ".local/bin/cagents"), str(installed / "cagents"))
        events = self.events()
        self.assertEqual([e['source'] for e in events if e['event'] == 'inspect'], [source])
        self.assertEqual(sum(e['event'] == 'verify' for e in events), 1)
        self.assertEqual(sum(e['event'] == 'daemon-start-fixture' for e in events), 1)
        self.assertEqual(list(self.downloads.iterdir()), [], "downloaded coordinator pair was not cleaned")
        return next(e for e in events if e['event'] == 'coordinate')

    def prepared_by_the_service(self, version, digest="0123456789ab", *, base=False):
        """The folder of a version that Cagents prepared itself, without its
        window as on a computer without a screen."""
        tree = self.prefix / "versions" / (f"{version}-{digest}" + ("-base" if base else ""))
        shutil.copytree(self.payload, tree)
        if base:
            for name in ("cagents-ui", "cagents-dictate"):
                (tree / "bin" / name).unlink()
        self.write(tree / ".cagents-files.json", json.dumps(
            {"schema": 1, "product": "cagents", "version": version, "target": "x86_64-unknown-linux-gnu",
             "files": []}, separators=(",", ":")))
        self.write(self.prefix / ".cagents-install-root", "cagents install root\n")
        return tree

    def select(self, **links):
        for link, tree in links.items():
            (self.prefix / link).unlink(missing_ok=True)
            (self.prefix / link).symlink_to(f"versions/{tree.name}")

    def selected(self):
        """The folders that current, previous and next name."""
        return [(self.prefix / link).readlink().name if (self.prefix / link).is_symlink() else None
                for link in ("current", "previous", "next")]

    def versions(self):
        return {tree.name for tree in (self.prefix / "versions").iterdir()}

    def assert_replaces_a_prepared_version(self, installed):
        current = self.prepared_by_the_service(installed)
        previous = self.prepared_by_the_service("9.9.7")
        # The same version waits already, in the folder Cagents gave it.
        waiting = self.prepared_by_the_service(VERSION)
        self.select(current=current, previous=previous, next=waiting)
        shutil.copytree(self.payload, self.prefix / "versions/9.9.0")
        (self.prefix / "incoming").mkdir()
        self.write(self.prefix / "incoming/arriving", "half a version\n")
        self.assert_installed(self.install(), "candidate")
        self.assertEqual(self.selected(), [VERSION, None, None])
        # The service deletes its own, and knows whether something needs them.
        self.assertEqual(self.versions(), {VERSION, current.name, previous.name, waiting.name})
        self.assertTrue((self.prefix / "incoming/arriving").exists())

    def test_a_newer_version_replaces_one_cagents_prepared_itself(self):
        self.assert_replaces_a_prepared_version("9.9.8")

    def test_an_older_version_replaces_one_cagents_prepared_itself(self):
        self.assert_replaces_a_prepared_version("9.9.10")

    def test_the_same_version_leaves_the_one_cagents_prepared_as_it_is(self):
        tree = self.prepared_by_the_service(VERSION)
        others = [self.prepared_by_the_service(version) for version in ("9.9.8", "9.9.10")]
        self.select(current=tree, previous=others[0], next=others[1])
        before = {path: path.stat().st_ino for path in tree.rglob("*")}
        for options in ((), ("--stage-only",), ("--stage-for-upgrade",)):
            with self.subTest(options=options):
                refused = self.install(*options)
                self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
                self.assertIn(f"version {VERSION} is already installed", refused.stderr)
                self.assertIn(f"'{tree}/bin/cagents'", refused.stderr)
                self.assertEqual(self.selected(), [tree.name, "9.9.8-0123456789ab", "9.9.10-0123456789ab"])
                self.assertEqual({path: path.stat().st_ino for path in tree.rglob("*")}, before)
                self.assertEqual(self.versions(), {tree.name, *(other.name for other in others)})
        self.assertFalse(any(e["event"] == "daemon-start-fixture" for e in self.events()))

    def test_a_damaged_version_that_cagents_prepared_gets_a_whole_one_beside_it(self):
        tree = self.prepared_by_the_service(VERSION)
        (tree / "bin/cagentsd").write_text("damaged\n")
        self.select(current=tree)
        self.assert_installed(self.install(), "candidate")
        self.assertEqual(self.selected(), [VERSION, None, None])
        self.assertEqual((tree / "bin/cagentsd").read_text(), "damaged\n")

    def test_the_installer_adds_the_window_to_a_version_prepared_without_it(self):
        tree = self.prepared_by_the_service(VERSION, base=True)
        self.select(current=tree)
        self.assert_installed(self.install(), "candidate")
        self.assertEqual(self.versions(), {VERSION, tree.name})

    def test_a_failed_update_selects_what_was_selected_again(self):
        trees = [self.prepared_by_the_service(version) for version in ("9.9.8", "9.9.7", "9.9.10")]
        self.select(**dict(zip(("current", "previous", "next"), trees)))
        self.environment.update(FIXTURE_DAEMON_START_FAILS="1", FIXTURE_CHECKPOINT_BEFORE="a" * 64)
        failed = self.install("--restart-daemon")
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertIn("the new background service did not start", failed.stderr)
        self.assertEqual(self.selected(), [tree.name for tree in trees])

    def test_a_version_is_selected_by_its_name_in_the_folder_cagents_gave_it(self):
        tree = self.prepared_by_the_service("9.9.8")
        self.select(current=tree)
        staged = self.install("--stage-only", "--appimage-current", f"versions/{tree.name}")
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(self.selected(), [VERSION, None, None])
        withdrawn = self.install("--stage-only", "--select", "9.9.8")
        self.assertEqual(withdrawn.returncode, 0, withdrawn.stdout + withdrawn.stderr)
        self.assertEqual(self.selected(), [tree.name, None, None])

    def test_staging_keeps_the_versions_before_and_after_the_running_one(self):
        current = self.installed_cli(guarded=True, version="9.9.8").parent
        self.write(current / ".cagents-local-source-v1", "9.9.5\n")
        (current / ".cagents-local-source-v1").chmod(0o600)
        for name in ("9.9.6", "9.9.7", "9.9.10"):
            shutil.copytree(self.payload, self.prefix / "versions" / name)
        self.select(previous=self.prefix / "versions/9.9.7", next=self.prefix / "versions/9.9.10")
        staged = self.install("--stage-for-upgrade")
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(self.selected(), ["9.9.8", "9.9.7", "9.9.10"])
        self.assertEqual(self.versions(), {VERSION, "9.9.8", "9.9.7", "9.9.10"})

    def test_a_prepared_candidate_may_share_files_with_other_versions_only(self):
        candidate = self.prepare_candidate()
        shared = candidate / "bin/cagents-ui"
        other = self.prepared_by_the_service("9.9.8") / "bin/cagents-ui"
        elsewhere = self.directory / "elsewhere"
        self.environment.pop("FIXTURE_WINDOWS_PREPARED")
        # Unpacking the archive means that the manifest wasn't enough.
        tar = self.tools / "tar"
        self.executable(tar, "#!/bin/sh\nexit 99\n")
        shared.unlink()
        os.link(other, shared)
        os.link(other, elsewhere)
        refused = self.install("--prepared-candidate", JOB)
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")
        elsewhere.unlink()
        finished = self.install("--prepared-candidate", JOB)
        self.assertEqual(finished.returncode, 0, finished.stdout + finished.stderr)
        self.assertEqual(self.selected(), [VERSION, None, None])

    def test_nothing_is_selected_or_removed_while_the_versions_are_locked(self):
        tree = self.prepared_by_the_service("9.9.8")
        waiting = self.prepared_by_the_service("9.9.10")
        self.select(current=tree, next=waiting)
        with (self.prefix / ".stage.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            for change in (self.install, lambda: self.uninstall("install.sh")):
                refused = change()
                self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
                self.assertIn("something else is changing the installation", refused.stderr)
                self.assertEqual(self.selected(), [tree.name, None, waiting.name])
                self.assertTrue((tree / "bin/cagents").is_file())
        removed = self.uninstall("install.sh")
        self.assertEqual(removed.returncode, 0, removed.stdout + removed.stderr)
        self.assertFalse(self.prefix.exists())

    def test_a_file_system_without_locks_still_installs(self):
        self.select(current=self.prepared_by_the_service("9.9.8"))
        self.executable(self.tools / "flock", "#!/bin/sh\nexit 71\n")
        self.assert_installed(self.install(), "candidate")
        self.assertEqual(self.selected(), [VERSION, None, None])

    def test_every_script_reads_a_version_alike(self):
        def function(path):
            text = path.read_text()
            begin, end = "\ntree_version() {\n", "\n}\n"
            self.assertEqual(text.count(begin), 1, path)
            start = text.index(begin)
            return text[start:text.index(end, start) + len(end)]
        reader = function(ROOT / "install.sh")
        for script in ("install-macos.sh", "packaging/appimage/AppRun", "packaging/macos/first-launch"):
            self.assertEqual(function(ROOT / script), reader, script)

        digest = "0123456789ab"
        versions = self.directory / "versions"
        for folder, listed, expected in (
            ("9.9.9", None, "9.9.9"),
            ("9.9.9+local.abcdef012", None, "9.9.9+local.abcdef012"),
            ("9.9.9-rc.1", None, "9.9.9-rc.1"),
            (f"9.9.9-{digest}", "9.9.9", "9.9.9"),
            (f"9.9.9-rc.1-{digest}-base", "9.9.9-rc.1", "9.9.9-rc.1"),
            ("anything", "9.9.9+local.1", "9.9.9+local.1"),
            # Without a version that can be read, its name has it.
            (f"9.9.8-{digest}", None, "9.9.8"),
            (f"9.9.8-{digest}-base", "../../9.9.9", "9.9.8"),
            (f"9.9.7-{digest}", "9.9..9", "9.9.7"),
            (f"9.9.6-{digest}", "9.9.9'; exit 1", "9.9.6"),
        ):
            with self.subTest(folder=folder, listed=listed):
                tree = versions / folder
                tree.mkdir(parents=True)
                if listed is not None:
                    self.write(tree / ".cagents-files.json", json.dumps(
                        {"schema": 1, "product": "cagents", "version": listed,
                         "files": [{"path": "bin/cagents", "size": 1}]}, separators=(",", ":")))
                read = subprocess.run(["/bin/sh", "-eu", "-c", reader + 'tree_version "$1"', "sh", str(tree)],
                                      capture_output=True, text=True)
                self.assertEqual((read.returncode, read.stdout, read.stderr), (0, expected + "\n", ""))

    def test_install_prunes_only_unneeded_release_trees(self):
        versions = self.prefix / 'versions'
        names = ('9.9.0', '9.9.1', '9.9.2', '9.9.3', '9.9.4', '9.9.5+local.123', '9.9.6', '9.9.7')
        for name in names:
            shutil.copytree(self.payload, versions / name)
        self.write(self.prefix / '.cagents-install-root', 'cagents install root\n')
        (self.prefix / 'current').symlink_to('versions/9.9.1')
        (versions / '9.9.8').symlink_to('9.9.1')
        self.write(versions / '9.9.3' / 'notes.txt', 'keep my notes\n')
        self.write(versions / '9.9.4' / '.cagents-prepared-candidate-v1.json', '{}\n')
        old_marker = versions / '9.9.6' / '.cagents-retained-candidate-v1.json'
        self.write(old_marker, '{}\n')
        expired = time.time() - 15 * 86400
        os.utime(old_marker, (expired, expired))
        self.write(versions / '9.9.7' / '.deferred-owner.json', '{}\n')

        # Execute the binary itself so the kernel names the installed tree.
        live = versions / '9.9.2/bin/cagentsd'
        shutil.copy2(shutil.which('sleep'), live)
        with subprocess.Popen([live, '60']) as process:
            try:
                self.assertEqual(os.readlink(f'/proc/{process.pid}/exe'), str(live))
                self.assert_installed(self.install(), 'candidate')
            finally:
                process.terminate()

        self.assertEqual({path.name for path in versions.iterdir()},
                         {VERSION, '9.9.1', '9.9.2', '9.9.3', '9.9.4', '9.9.8'})
        self.assertEqual((versions / '9.9.3/notes.txt').read_text(), 'keep my notes\n')

    def test_a_hidden_process_that_may_be_ours_keeps_every_release_tree(self):
        versions = self.prefix / 'versions'
        for name in ('9.9.0', '9.9.1'):
            shutil.copytree(self.payload, versions / name)
        self.write(self.prefix / '.cagents-install-root', 'cagents install root\n')
        (self.prefix / 'current').symlink_to('versions/9.9.1')
        # Non-dumpable, so its own user cannot read its executable, and named
        # as one of ours, so it could be running from the tree.
        hidden = textwrap.dedent("""\
            import ctypes, sys
            libc = ctypes.CDLL(None, use_errno=True)
            if libc.prctl(4, 0, 0, 0, 0) or libc.prctl(15, b"cagentsd", 0, 0, 0):
                raise SystemExit("prctl failed")
            print("hidden", flush=True)
            sys.stdin.read()
        """)
        with subprocess.Popen([sys.executable, '-c', hidden], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              text=True) as process:
            try:
                self.assertEqual(process.stdout.readline(), 'hidden\n')
                with self.assertRaises(PermissionError):
                    os.readlink(f'/proc/{process.pid}/exe')
                self.assert_installed(self.install(), 'candidate')
            finally:
                process.stdin.close()
        # Without it, as test_install_prunes_only_unneeded_release_trees shows, 9.9.0 would go.
        self.assertEqual({path.name for path in versions.iterdir()}, {VERSION, '9.9.0', '9.9.1'})

    def test_a_process_of_ours_that_is_ending_keeps_no_release_tree(self):
        versions = self.prefix / 'versions'
        for name in ('9.9.0', '9.9.1'):
            shutil.copytree(self.payload, versions / name)
        self.write(self.prefix / '.cagents-install-root', 'cagents install root\n')
        (self.prefix / 'current').symlink_to('versions/9.9.1')
        # Once it has given up its memory, and for a moment before it is a zombie, nobody can
        # read its executable, and its status says this.
        uid = os.getuid()
        self.write(self.directory / 'ending/status', 'Name:\tcagentsd\nState:\tR (running)\n'
                                                     f'Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n')
        find = self.tools / 'find'
        listed = find.with_name('find-listed')
        find.rename(listed)
        self.executable(find, f"""#!/bin/sh
[ "$1" != /proc ] || printf '%s\\t\\n' '{self.directory}/ending'
exec {listed} "$@"
""")
        self.assert_installed(self.install(), 'candidate')
        self.assertEqual({path.name for path in versions.iterdir()}, {VERSION, '9.9.1'})

    def test_a_process_scan_that_misses_the_installer_keeps_every_release_tree(self):
        versions = self.prefix / 'versions'
        for name in ('9.9.0', '9.9.1'):
            shutil.copytree(self.payload, versions / name)
        self.write(self.prefix / '.cagents-install-root', 'cagents install root\n')
        (self.prefix / 'current').symlink_to('versions/9.9.1')
        # A find that lists no process, as a restricted /proc would.
        find = shutil.which('find', path=os.defpath)
        self.executable(self.tools / 'find', f'#!/bin/sh\n[ "$1" != /proc ] || exit 0\nexec {find} "$@"\n')
        self.assert_installed(self.install(), 'candidate')
        self.assertEqual({path.name for path in versions.iterdir()}, {VERSION, '9.9.0', '9.9.1'})

    def test_staging_prunes_obsolete_versions_only_after_publication(self):
        self.installed_cli(guarded=True)
        obsolete = self.prefix / 'versions/9.9.0'
        shutil.copytree(self.payload, obsolete)
        self.environment['FIXTURE_PENDING_RECOVERY'] = '1'
        failed = self.install('--stage-only')
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertTrue(obsolete.is_dir())

        del self.environment['FIXTURE_PENDING_RECOVERY']
        staged = self.install('--stage-only')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertTrue((self.prefix / 'versions/old').is_dir())
        self.assertFalse(obsolete.exists())

    def test_a_temporary_folder_programs_cannot_run_from_is_named(self):
        # A noexec mount denies execute access whatever the mode. A chmod that
        # leaves the coordinator without its execute bits looks the same.
        self.executable(self.tools / 'chmod', """#!/bin/sh
/usr/bin/chmod "$@"
for path do case $path in */cagents-install-coordinator) /usr/bin/chmod 0600 "$path" ;; esac; done
""")
        for options in ((), ('--stage-only',)):
            with self.subTest(options=options):
                failed = self.install(*options)
                self.assertNotEqual(failed.returncode, 0)
                self.assertIn(f"programs can't run from {self.downloads} on this computer.", failed.stderr)
                self.assertIn('export TMPDIR="$HOME"', failed.stderr)
                self.assertFalse((self.prefix / 'versions').exists())
                self.assertEqual(list(self.downloads.iterdir()), [])

    def test_appimage_stages_only_over_the_selection_it_opened(self):
        self.installed_cli(guarded=True, version='9.9.8')
        for source in ('-', 'versions/9.9.7'):
            failed = self.install('--stage-only', '--appimage-current', source)
            self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
            self.assertIn('the installed version changed', failed.stderr)
            self.assertEqual((self.prefix / 'current').readlink(), Path('versions/9.9.8'))
            self.assertFalse((self.prefix / 'versions' / VERSION).exists())
        staged = self.install('--stage-only', '--appimage-current', 'versions/9.9.8')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual((self.prefix / 'current').readlink(), Path(f'versions/{VERSION}'))
        self.assertFalse(any(event['event'] == 'daemon-start-fixture' for event in self.events()))

    def appimage(self):
        self.prefix = Path(self.environment['XDG_DATA_HOME']) / 'cagents-install'
        appdir = self.directory / 'AppDir'
        appdir.mkdir()
        shutil.copy2(ROOT / 'packaging/appimage/AppRun', appdir)
        shutil.copy2(ROOT / 'install.sh', appdir)
        shutil.copy2(self.archive, appdir)
        shutil.copy2(self.checksums, appdir)
        (appdir / 'VERSION').write_text(VERSION + '\n')
        return appdir / 'AppRun'

    def assert_appimage_retries_first_install(self, *, after_selector):
        appimage = self.appimage()
        move = self.tools / 'mv'
        if after_selector:
            self.executable(move, '''#!/bin/sh
/usr/bin/mv "$@" || exit
for destination do :; done
case "$destination" in
    # Its parent holds the lock for the installer.
    */current) kill -KILL $(ps -o ppid= -p "$PPID") "$PPID" ;;
esac
''')
        else:
            self.environment['FIXTURE_INTERRUPT_AFTER_ROUTING'] = '1'

        def launch():
            return subprocess.run([appimage], env=self.environment, text=True, capture_output=True,
                                  timeout=INSTALL_TIMEOUT_SECONDS)

        interrupted = launch()
        self.assertNotEqual(interrupted.returncode, 0, interrupted.stdout + interrupted.stderr)
        move.unlink(missing_ok=True)
        self.environment.pop('FIXTURE_INTERRUPT_AFTER_ROUTING', None)

        current = self.prefix / 'current'
        candidate = self.prefix / 'versions' / VERSION
        executable = candidate / 'bin/cagents'
        original = executable.stat()
        public = self.home / '.local/bin/cagents'
        self.assertEqual(current.is_symlink(), after_selector)
        self.assertTrue((candidate / '.deferred-owner.json').is_file())
        self.assertFalse(public.is_symlink())

        if after_selector:
            receipt = candidate / '.cagents-retained-candidate-v1.json'
            saved = receipt.read_text()
            marker = json.loads(saved)
            marker['archive_sha256'] = '0' * 64
            receipt.write_text(json.dumps(marker, separators=(',', ':')) + '\n')
            refused = launch()
            self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
            self.assertIn('no matching first AppImage install', refused.stderr)
            self.assertEqual(current.readlink(), Path(f'versions/{VERSION}'))
            self.assertFalse(any(event['event'] == 'open-ui' for event in self.events()))
            receipt.write_text(saved)

            self.write(public, 'unrelated command\n')
            refused = launch()
            self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
            self.assertIn('refusing to replace existing file', refused.stderr)
            self.assertEqual(public.read_text(), 'unrelated command\n')
            self.assertFalse(any(event['event'] == 'open-ui' for event in self.events()))
            public.unlink()

        retried = launch()
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        self.assertEqual(current.readlink(), Path(f'versions/{VERSION}'))
        self.assertEqual(public.resolve(), executable)
        self.assertTrue(os.path.samestat(original, executable.stat()))
        for link in ('applications/dev.cagents.Cagents.desktop',
                     'icons/hicolor/scalable/apps/dev.cagents.Cagents.svg',
                     'icons/hicolor/128x128/apps/dev.cagents.Cagents.png',
                     'metainfo/dev.cagents.Cagents.metainfo.xml'):
            self.assertTrue((self.home / 'data' / link).is_file(), link)
        self.assertTrue((self.home / 'config/autostart/dev.cagents.Cagents.Daemon.desktop').is_file())
        self.assertFalse((candidate / '.cagents-retained-candidate-v1.json').exists())

        self.assertEqual(self.events()[-1], {'event': 'open-ui', 'executable': str(executable)})
        before_reopen = len(self.events())
        reopened = launch()
        self.assertEqual(reopened.returncode, 0, reopened.stdout + reopened.stderr)
        self.assertEqual(self.events()[before_reopen:], [
            {'event': 'open-ui', 'executable': str(executable)},
        ])
        self.assertFalse(any(event['event'] == 'daemon-start-fixture' for event in self.events()))

    def test_appimage_retries_first_install_interrupted_after_routing(self):
        self.assert_appimage_retries_first_install(after_selector=False)

    def test_appimage_retries_first_install_interrupted_after_selection(self):
        self.assert_appimage_retries_first_install(after_selector=True)

    def test_appimage_can_finish_a_first_install_started_by_the_ordinary_installer(self):
        appimage = self.appimage()
        rmdir = self.tools / 'rmdir'
        self.executable(rmdir, '''#!/bin/sh
/usr/bin/rmdir "$@" || exit
case "${1##*/}" in
    .staging.*) kill -KILL "$PPID" ;;
esac
''')
        interrupted = self.install()
        self.assertNotEqual(interrupted.returncode, 0, interrupted.stdout + interrupted.stderr)
        rmdir.unlink()

        candidate = self.prefix / 'versions' / VERSION
        executable = candidate / 'bin/cagents'
        original = executable.stat()
        self.assertFalse((self.prefix / 'current').is_symlink())
        self.assertTrue((candidate / '.cagents-retained-candidate-v1.json').is_file())
        retried = subprocess.run([appimage], env=self.environment, text=True, capture_output=True,
                                 timeout=INSTALL_TIMEOUT_SECONDS)
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        self.assertTrue(os.path.samestat(original, executable.stat()))
        self.assertEqual((self.home / '.local/bin/cagents').resolve(), executable)
        self.assertEqual(self.events()[-1], {'event': 'open-ui', 'executable': str(executable)})

    def test_staging_for_upgrade_keeps_the_public_cli_on_the_source(self):
        previous = self.installed_cli(guarded=True, version='9.9.8')
        public_cli = self.home / '.local/bin/cagents'
        public_cli.parent.mkdir(parents=True)
        public_cli.symlink_to(self.prefix / 'current/bin/cagents')
        original = public_cli.stat()
        staged = self.install('--stage-for-upgrade')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual((self.prefix / 'current').readlink(), Path('versions/9.9.8'))
        self.assertEqual(public_cli.resolve(), previous / 'cagents')
        self.assertTrue(os.path.samestat(original, public_cli.stat()))
        candidate = self.prefix / 'versions' / VERSION
        marker = candidate / '.cagents-local-candidate-v1'
        self.assertEqual(marker.read_text(), '9.9.8\n')
        self.assertEqual(stat.S_IMODE(marker.stat().st_mode), 0o600)
        self.assertFalse((candidate / '.deferred-owner.json').exists())
        self.assertTrue(os.access(candidate / 'bin/cagents', os.X_OK))
        self.assertFalse(any(e['event'] == 'daemon-start-fixture' for e in self.events()))

    def test_staging_for_upgrade_without_a_source_publishes_the_first_installation(self):
        staged = self.install('--stage-for-upgrade')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual((self.prefix / 'current').readlink(), Path(f'versions/{VERSION}'))
        self.assertFalse((self.prefix / 'current/.cagents-local-candidate-v1').exists())
        self.assertTrue((self.home / '.local/bin/cagents').is_file())
        self.assertIn('The background service starts when you open cagents.', staged.stdout)
        self.assertNotIn('daemon upgrade', staged.stdout)

    def test_a_stale_private_stage_revalidates_before_it_binds_to_another_source(self):
        self.installed_cli(guarded=True, version='9.9.7')
        self.assertEqual(self.install('--stage-for-upgrade').returncode, 0)
        candidate = self.prefix / 'versions' / VERSION
        cli = candidate / 'bin/cagents'
        source = candidate / '.cagents-local-candidate-v1'
        originally = cli.stat()
        old = self.prefix / 'versions/9.9.7'
        new = self.prefix / 'versions/9.9.8'
        shutil.copytree(old, new)
        (self.prefix / 'current').unlink()
        (self.prefix / 'current').symlink_to('versions/9.9.8')
        accepted = self.install('--stage-for-upgrade')
        self.assertEqual(accepted.returncode, 0, accepted.stdout + accepted.stderr)
        self.assertEqual(source.read_text(), '9.9.8\n')
        self.assertTrue(os.path.samestat(originally, cli.stat()))
        cli.write_text('changed locally\n')
        refused = self.install('--stage-for-upgrade')
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('the prepared candidate contents changed', refused.stderr)
        self.assertEqual(source.read_text(), '9.9.8\n')
        self.assertEqual((self.prefix / 'current').readlink(), Path('versions/9.9.8'))

    def test_private_stage_prunes_obsolete_builds_and_keeps_its_rollback_source(self):
        active = self.installed_cli(guarded=True, version='9.9.8').parent
        self.write(active / '.cagents-local-source-v1', '9.9.7\n')
        (active / '.cagents-local-source-v1').chmod(0o600)
        versions = self.prefix / 'versions'
        for version in ['9.9.7', '9.9.6', '9.9.5', '9.9.4']:
            shutil.copytree(self.payload, versions / version)
        expired = versions / '9.9.5/.cagents-local-candidate-v1'
        self.write(expired, '9.9.4\n')
        old = time.time() - 16 * 86400
        os.utime(expired, (old, old))
        self.write(versions / '9.9.4/.cagents-local-candidate-v1', '9.9.7\n')
        staged = self.install('--stage-for-upgrade')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual({root.name for root in versions.iterdir()},
                         {'9.9.4', '9.9.7', '9.9.8', VERSION})

    def test_private_stage_with_an_optional_new_editor_keeps_the_existing_cli(self):
        previous = self.installed_cli(guarded=True, version='9.9.8')
        self.add_editor_to_archive()
        result = self.install('--stage-for-upgrade')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.managed_link('bin/cagents').resolve(), previous / 'cagents')
        self.assertTrue(os.access(self.managed_link('bin/cagents'), os.X_OK))
        self.assertTrue((self.prefix / 'versions' / VERSION / 'bin/ceditor').is_file())
        self.assertFalse((self.prefix / '.ceditor-launcher').exists())
        for member in EDITOR_MEMBERS:
            self.assertFalse(os.path.lexists(self.managed_link(member)), member)

    def test_private_stage_leaves_the_standalone_editor_callable(self):
        self.installed_cli(guarded=True, version='9.9.8')
        self.install_source_editor()
        self.add_editor_to_archive()
        staged = self.install('--stage-for-upgrade')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(self.managed_link('bin/ceditor').readlink(), Path(SOURCE_EDITOR_LINK))
        self.assert_editor_launches('source')
        self.assertFalse((self.prefix / '.ceditor-launcher').exists())
        for member in EDITOR_MEMBERS[1:]:
            self.assertFalse(os.path.lexists(self.managed_link(member)), member)

    def test_install_defers_pruning_when_a_live_cagents_executable_cannot_be_read(self):
        self.installed_cli(guarded=True)
        self.add_editor_to_archive()
        obsolete = self.prefix / 'versions/9.9.0'
        shutil.copytree(self.payload, obsolete)
        hidden = obsolete / 'bin/ceditor'
        shutil.copy2(sys.executable, hidden)
        program = '''
import ctypes, time
assert ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) == 0  # PR_SET_DUMPABLE
print('ready', flush=True)
time.sleep(60)
'''
        with subprocess.Popen([hidden, '-c', program], stdout=subprocess.PIPE, text=True) as process:
            try:
                self.assertEqual(process.stdout.readline(), 'ready\n')
                with self.assertRaises(PermissionError):
                    os.readlink(f'/proc/{process.pid}/exe')
                self.assert_installed(self.install(), 'installed')
                self.assertTrue(obsolete.is_dir())
            finally:
                process.terminate()

    def test_install_defers_pruning_when_version_tree_contains_a_mount(self):
        self.installed_cli(guarded=True)
        obsolete = self.prefix / 'versions/9.9.0'
        shutil.copytree(self.payload, obsolete)
        mountinfo = self.directory / 'mountinfo'
        mounted = str(obsolete / 'share').replace(' ', r'\040')
        mountinfo.write_text(f'42 41 8:1 /other/share {mounted} rw - ext4 /dev/sda1 rw\n')
        self.environment['FIXTURE_MOUNTINFO'] = str(mountinfo)
        self.executable(self.tools / 'awk', '''#!/bin/bash
if [[ ${!#} == /proc/self/mountinfo ]]; then
    set -- "${@:1:$#-1}" "$FIXTURE_MOUNTINFO"
fi
exec /usr/bin/awk "$@"
''')

        self.assert_installed(self.install(), 'installed')
        self.assertTrue(obsolete.is_dir())

    def test_verifying_the_current_candidate_preserves_its_rollback_version(self):
        self.prepare_candidate()
        # Older installers could leave the prepared marker on a published tree.
        current = self.prefix / 'current'
        current.unlink()
        current.symlink_to(f'versions/{VERSION}')
        rollback = self.prefix / 'versions/9.9.0'
        shutil.copytree(self.payload, rollback)
        self.select(previous=rollback)
        del self.environment['FIXTURE_WINDOWS_PREPARED']

        result = self.install('--prepared-candidate', JOB)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f'Installed cagents {VERSION}', result.stdout)
        self.assertFalse((current / '.cagents-prepared-candidate-v1.json').exists())
        self.assertTrue(rollback.is_dir())
        self.assertEqual(self.selected(), [VERSION, '9.9.0', None])

    def test_fresh_prefix_uses_the_verified_candidate_pair(self):
        real_tar = shutil.which("tar")
        version = subprocess.run([real_tar, "--version"], env={"LC_ALL": "C"}, capture_output=True)
        listings = ["-tvzf"] if version.stdout.startswith(b"tar (GNU tar) ") else ["-tzf", "-tvzf"]
        members = (f"{TOP}/bin/cagents", f"{TOP}/bin/cagentsd")
        self.python(self.tools / "tar", f'''
import json, os, sys

args = sys.argv[1:]
requested = [arg for arg in args if arg in {members!r}]
if requested:
    with open(os.environ["FIXTURE_CALLS"], "a") as calls:
        calls.write(json.dumps(dict(event="bootstrap-extract", members=requested)) + "\\n")
elif args[0] in ("-tzf", "-tvzf"):
    with open(os.environ["FIXTURE_CALLS"], "a") as calls:
        calls.write(json.dumps(dict(event="inventory", mode=args[0])) + "\\n")
os.execv({real_tar!r}, [{real_tar!r}, *args])
''')
        self.assertFalse(self.prefix.exists())
        coordinator = self.assert_installed(self.install(), 'candidate')
        executable = Path(coordinator['executable'])
        self.assertEqual(executable.name, 'cagents-install-coordinator')
        self.assertEqual(Path(coordinator['helper']), executable.with_name('cagentsd'))
        self.assertEqual(coordinator['mode'], 0o700)
        for role, name in (("executable", "cagents"), ("helper", "cagentsd")):
            digest = hashlib.sha256((self.payload / "bin" / name).read_bytes()).hexdigest()
            self.assertEqual(coordinator[f'{role}_sha256'], digest)
        events = self.events()
        self.assertEqual([event["members"] for event in events
                          if event["event"] == "bootstrap-extract"], [list(members)] * 2)
        # The outer installer validates before invoking the coordinator,
        # then the guarded installer re-entry validates its own archive copy.
        self.assertEqual([event["mode"] if event["event"] == "inventory" else event["event"] for event in events
                          if event["event"] in ("inventory", "coordinate", "verify")],
                         [*listings, "coordinate", *listings, "verify"])

    def test_public_downloads_disable_curl_configuration(self):
        self.environment.update(
            CAGENTS_REPOSITORY="CarsonBurke/cagents",
            FIXTURE_ARCHIVE=self.environment.pop("CAGENTS_ARCHIVE"),
            FIXTURE_CHECKSUMS=self.environment.pop("CAGENTS_CHECKSUMS"),
        )
        self.python(self.tools / "curl", fr'''
import json
import os
import shutil
import sys

args = sys.argv[1:]
url = args[-1]
with open(os.environ["FIXTURE_CALLS"], "a") as calls:
    calls.write(json.dumps(dict(event="curl", option=args[0], url=url)) + "\n")
if url.endswith("/latest"):
    print(url.removesuffix("/latest") + "/tag/v{VERSION}", end="")
else:
    key = "FIXTURE_CHECKSUMS" if url.endswith("/SHA256SUMS") else "FIXTURE_ARCHIVE"
    shutil.copyfile(os.environ[key], args[args.index("-o") + 1])
''')
        self.assert_installed(self.install(version=None), 'candidate')
        requests = [(event['option'], event['url']) for event in self.events()
                    if event['event'] == 'curl']
        base = "https://github.com/CarsonBurke/cagents/releases"
        self.assertEqual(requests, [
            ("--disable", f"{base}/latest"),
            ("--disable", f"{base}/download/v{VERSION}/{self.archive.name}"),
            ("--disable", f"{base}/download/v{VERSION}/SHA256SUMS"),
        ])

    def test_old_cli_without_install_guard_uses_the_verified_candidate_pair(self):
        previous = self.installed_cli(guarded=False)
        coordinator = self.assert_installed(self.install(), 'candidate')
        self.assertNotEqual(Path(coordinator['executable']).parent, previous)
        self.assertEqual((previous / "cagents").read_text(), '#!/bin/sh\nexit 64\n')

    def test_installed_coordinator_keeps_its_own_source_inspector(self):
        previous = self.installed_cli(guarded=True)
        coordinator = self.assert_installed(self.install(), 'installed')
        self.assertEqual(Path(coordinator['executable']), previous / "cagents")
        self.assertEqual(Path(coordinator['helper']), previous / "cagentsd")

    def test_source_inspector_extraction_failure_stops_before_publication(self):
        real_tar = shutil.which("tar")
        members = [f"{TOP}/bin/cagents", f"{TOP}/bin/cagentsd"]
        self.python(self.tools / "tar", f'''
import os, subprocess, sys
args = sys.argv[1:]
if args[-2:] == {members!r}:
    # Leave only the coordinator extracted, as a mid-extraction error would.
    subprocess.run([{real_tar!r}, *args[:-1]], check=True)
    sys.exit(23)
os.execv({real_tar!r}, [{real_tar!r}, *args])
''')
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('could not extract the verified update coordinator and source inspector', result.stderr)
        self.assertFalse(self.prefix.exists())
        self.assertFalse(self.calls.exists())
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_bad_checksum_rejects_the_pair_before_either_executable_runs(self):
        with self.archive.open('ab') as archive:
            archive.write(b'tampered')
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('archive SHA-256 verification failed', result.stderr)
        self.assertFalse(self.prefix.exists())
        self.assertFalse(self.calls.exists())
        self.assertEqual(list(self.downloads.iterdir()), [])

    def assert_missing_member_rejected(self, member):
        # Recompute the checksum so this reaches the archive completeness gate.
        self.package(exclude=member)
        self.assert_archive_refused('archive has an unexpected or incomplete entry structure')

    def assert_archive_refused(self, reason):
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertRegex(result.stderr, reason)
        self.assertFalse(self.prefix.exists())
        self.assertFalse(self.calls.exists(), 'an incomplete archive executed its coordinator')
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_a_prefix_without_room_for_the_release_is_refused_before_anything_changes(self):
        self.add_browser_to_archive()
        df = self.tools / "df"
        # The prefix does not exist yet: the room asked about is its parent's.
        self.executable(df, '#!/bin/sh\n[ "$3" = "$FIXTURE_SPACE_DIRECTORY" ] || exit 9\n'
                        'printf "Filesystem 1024-blocks Used Available Capacity Mounted on\\n"\n'
                        'printf "fixture 100000 99000 %s 99%% /\\n" "$FIXTURE_AVAILABLE_KIB"\n')
        self.environment.update(FIXTURE_SPACE_DIRECTORY=str(self.directory), FIXTURE_AVAILABLE_KIB="8")
        self.assert_archive_refused(
            rf"(?m)^cagents-install: cagents {VERSION} needs 1 MiB free in {re.escape(str(self.directory))}, which has 0 MiB")
        self.environment["FIXTURE_AVAILABLE_KIB"] = "100000"
        self.assert_installed(self.install(), 'candidate')
        # Installing a version already there unpacks it again to compare.
        self.environment.update(FIXTURE_SPACE_DIRECTORY=str(self.prefix), FIXTURE_AVAILABLE_KIB="8")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"needs 1 MiB free in {self.prefix}, which has 0 MiB", result.stderr)
        self.assertEqual(list(self.prefix.glob(".staging.*")), [])

    def test_archive_requires_the_ui_lease_marker_independently_of_autostart(self):
        self.assert_missing_member_rejected('bin/.cagents-ui-lease-v1')

    def test_archive_validation_ignores_user_tar_options(self):
        self.environment["TAR_OPTIONS"] = "--quoting-style=shell-always"
        self.assert_installed(self.install(), 'candidate')

    def test_archive_validation_keeps_the_legacy_listing_for_other_tar_implementations(self):
        real_tar = shutil.which("tar")
        self.python(self.tools / "tar", f'''
import os, sys

args = sys.argv[1:]
if args == ["--version"]:
    print("compatible fixture tar")
    sys.exit(0)
if any(arg.startswith("--quoting-style=") or arg == "--numeric-owner" for arg in args):
    sys.exit(97)
os.execv({real_tar!r}, [{real_tar!r}, *args])
''')
        self.assert_installed(self.install(), 'candidate')

    def test_archive_refuses_duplicate_members_and_ambiguous_names(self):
        member = f"{TOP}/bin/cagents"
        bad_structure = 'unexpected or incomplete entry structure'
        bad_name = bad_structure + '|archive contains links, special files, or invalid entry types'
        self.package(extra_members=(tarfile.TarInfo(member),))
        self.assert_archive_refused(bad_structure)
        for name in (f" {member}", f"{member} ", f"{member}\n{member}", f'{member}"'):
            with self.subTest(name=name):
                self.package(exclude="bin/cagents", extra_members=(tarfile.TarInfo(name),))
                self.assert_archive_refused(bad_name)

    def test_archive_refuses_links_and_special_files_before_bootstrap(self):
        for kind in (tarfile.SYMTYPE, tarfile.LNKTYPE, tarfile.FIFOTYPE, tarfile.CHRTYPE, tarfile.BLKTYPE):
            with self.subTest(kind=kind):
                entry = tarfile.TarInfo(f"{TOP}/bin/cagents")
                entry.type = kind
                entry.linkname = f"{TOP}/bin/cagentsd"
                self.package(exclude="bin/cagents", extra_members=(entry,))
                self.assert_archive_refused('archive contains links, special files, or invalid entry types')

    def test_archive_refuses_a_failed_listing_even_if_it_printed_the_inventory(self):
        real_tar = shutil.which("tar")
        self.python(self.tools / "tar", f'''
import os, subprocess, sys

args = sys.argv[1:]
if args[0] == "-tvzf":
    subprocess.run([{real_tar!r}, *args], check=True)
    sys.exit(23)
os.execv({real_tar!r}, [{real_tar!r}, *args])
''')
        self.assert_archive_refused('archive metadata cannot be listed')

    def test_archive_requires_autostart_independently_of_the_ui_lease_marker(self):
        self.assert_missing_member_rejected('share/autostart/dev.cagents.Cagents.Daemon.desktop')

    def test_archive_from_before_dictation_installs_without_the_helper(self):
        for member in ("bin/cagents-dictate", "share/doc/cagents/THIRD-PARTY-NOTICES"):
            (self.payload / member).unlink()
        self.package()
        self.assert_installed(self.install(), 'candidate')
        self.assertFalse((self.prefix / "current/bin/cagents-dictate").exists())

    def test_archive_ships_the_helper_only_with_its_notices(self):
        for member in ("bin/cagents-dictate", "share/doc/cagents/THIRD-PARTY-NOTICES"):
            with self.subTest(missing=member):
                self.assert_missing_member_rejected(member)

    def add_editor_to_archive(self):
        editor, *assets = EDITOR_MEMBERS
        self.executable(self.payload / editor, '#!/bin/sh\nprintf "%s\\n" bundled "$@"\n')
        for asset in assets:
            target = self.payload / asset
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / "packaging" / target.name, target)
        self.package()

    def install_source_editor(self):
        private = self.home / ".local/lib/ceditor"
        product = private / "releases/build.fixture/bin/ceditor"
        self.executable(product, '#!/bin/sh\nprintf "%s\\n" source "$@"\n')
        self.write(product.with_name(".ceditor-companions"), "ceditor companions v1\n")
        (private / "current").symlink_to("releases/build.fixture")
        launcher = self.managed_link("bin/ceditor")
        launcher.parent.mkdir(parents=True, exist_ok=True)
        launcher.symlink_to(SOURCE_EDITOR_LINK)
        return product

    def assert_editor_launches(self, edition, launcher=None):
        launcher = launcher or self.managed_link("bin/ceditor")
        result = subprocess.run([str(launcher), "file with spaces.rs"],
                                env=self.environment, capture_output=True, text=True,
                                timeout=INSTALL_TIMEOUT_SECONDS)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), [edition, "file with spaces.rs"])

    def test_archive_ships_the_editor_only_with_its_desktop_entry_and_icon(self):
        self.add_editor_to_archive()
        for member in EDITOR_MEMBERS:
            with self.subTest(missing=member):
                self.assert_missing_member_rejected(member)

    def add_browser_to_archive(self):
        for member in BROWSER_REQUIRED:
            self.write(self.payload / member, member + "\n")
        # Whatever else the pinned CEF version ships beside them.
        for member in ("libvk_swiftshader.so", "vk_swiftshader_icd.json", "libvulkan.so.1", "locales/de.pak"):
            self.write(self.payload / "bin/browser" / member, member + "\n")
        (self.payload / "bin/browser/cagents-browser").chmod(0o700)
        (self.payload / "bin/browser/libcef.so").chmod(0o777)
        self.package()

    def test_archive_installs_the_browser_runtime_with_its_own_modes(self):
        self.add_browser_to_archive()
        self.assert_installed(self.install(), 'candidate')
        browser = self.prefix / "current/bin/browser"
        self.assertEqual((browser / "libcef.so").read_text(), "bin/browser/libcef.so\n")
        self.assertEqual((browser / "locales/de.pak").read_text(), "locales/de.pak\n")
        mode = lambda path: stat.S_IMODE(path.stat().st_mode)
        self.assertEqual(mode(browser / "cagents-browser"), 0o755)
        self.assertEqual(mode(browser / "libcef.so"), 0o644)
        self.assertEqual(mode(browser / "locales/en-US.pak"), 0o644)
        self.assertEqual(mode(browser), 0o755)
        self.assertEqual(mode(browser / "locales"), 0o755)
        self.assertTrue((self.prefix / "current/share/doc/cagents/CEF-CREDITS.html").is_file())

    def test_archive_ships_the_browser_runtime_only_complete(self):
        self.add_browser_to_archive()
        for member in (*BROWSER_REQUIRED, "bin/browser/locales"):
            with self.subTest(missing=member):
                self.assert_missing_member_rejected(member)

    def test_archive_refuses_browser_members_outside_its_layout(self):
        self.add_browser_to_archive()
        directory = tarfile.TarInfo(f"{TOP}/bin/browser/swiftshader")
        directory.type = tarfile.DIRTYPE
        link = tarfile.TarInfo(f"{TOP}/bin/browser/libEGL.so")
        link.type = tarfile.SYMTYPE
        link.linkname = "libcef.so"
        for extra in ((directory,), (tarfile.TarInfo(f"{TOP}/bin/browser/.hidden"),),
                      (tarfile.TarInfo(f"{TOP}/bin/browser/locales/fr/fr.pak"),), (link,),
                      (tarfile.TarInfo(f"{TOP}/bin/browser/locales"),)):
            with self.subTest(member=extra[0].name):
                self.package(extra_members=extra)
                self.assert_archive_refused(
                    'unexpected or incomplete entry structure|archive contains links, special files')

    def test_install_prunes_release_trees_that_carry_the_browser(self):
        self.add_browser_to_archive()
        versions = self.prefix / 'versions'
        for name in ('9.9.0', '9.9.1'):
            shutil.copytree(self.payload, versions / name)
        # A CEF version that names its data otherwise is still a release tree.
        for member in ('icudtl.dat', 'resources.pak', 'locales/en-US.pak'):
            (versions / '9.9.0/bin/browser' / member).unlink()
        self.write(versions / '9.9.0/bin/browser/resources-v2.pak', 'other\n')
        self.write(self.prefix / '.cagents-install-root', 'cagents install root\n')
        (self.prefix / 'current').symlink_to('versions/9.9.1')
        self.assert_installed(self.install(), 'candidate')
        self.assertEqual({path.name for path in versions.iterdir()}, {VERSION, '9.9.1'})

    def test_new_install_links_the_bundled_editor_and_its_desktop_files(self):
        self.add_editor_to_archive()
        (self.payload / "bin/ceditor").chmod(0o700)
        self.package()
        self.assert_installed(self.install(), "candidate")
        self.assert_editor_launches("bundled")
        self.assertEqual(stat.S_IMODE((self.prefix / "current/bin/ceditor").stat().st_mode), 0o755)
        for asset in EDITOR_MEMBERS[1:]:
            self.assertEqual(self.managed_link(asset).readlink(), self.prefix / "current" / asset)
        self.assertIn(f'TryExec={self.prefix / ".ceditor-launcher"}\n',
                      self.managed_link(EDITOR_MEMBERS[1]).read_text())
        result = self.uninstall("packaged helper")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(self.prefix.exists())
        for member in EDITOR_MEMBERS:
            self.assertFalse(self.managed_link(member).is_symlink())

    def test_uninstall_recognizes_editor_links_published_from_the_physical_prefix(self):
        physical = self.prefix
        alias = self.directory / 'alias'
        alias.symlink_to(self.directory, target_is_directory=True)
        self.prefix = alias / physical.name
        self.install_source_editor()
        self.add_editor_to_archive()
        installed = self.install()
        self.assertEqual(installed.returncode, 0, installed.stdout + installed.stderr)

        # The native updater uses the canonical prefix even when the caller
        # of install.sh used an alias in one of its ancestors.
        public = self.managed_link('bin/ceditor')
        public.unlink()
        public.symlink_to(physical / '.ceditor-launcher')
        for member in EDITOR_MEMBERS[1:]:
            asset = self.managed_link(member)
            asset.unlink()
            asset.symlink_to(physical / 'current' / member)
        self.assert_editor_launches('bundled')

        removed = self.uninstall('packaged helper')
        self.assertEqual(removed.returncode, 0, removed.stdout + removed.stderr)
        self.assert_editor_launches('source')
        self.assertFalse(physical.exists())
        for member in EDITOR_MEMBERS[1:]:
            self.assertFalse(os.path.lexists(self.managed_link(member)))

    def test_staging_and_selecting_older_release_routes_editor_through_current(self):
        self.environment["XDG_DATA_HOME"] = str(self.home / ".local/share")
        source = self.install_source_editor()
        self.installed_cli(guarded=True, version="9.9.8")
        self.add_editor_to_archive()
        for member in EDITOR_MEMBERS[1:]:
            self.place_copy(member, (self.payload / member).read_bytes())
        before = self.install("--stage-only")
        self.assertEqual(before.returncode, 0, before.stdout + before.stderr)
        self.assert_editor_launches("bundled")
        selected = self.install("--stage-only", "--select", "9.9.8")
        self.assertEqual(selected.returncode, 0, selected.stdout + selected.stderr)
        self.assert_editor_launches("source")
        for member in EDITOR_MEMBERS[1:]:
            asset = self.managed_link(member)
            self.assertFalse(asset.is_symlink())
            self.assertEqual(asset.read_bytes(), (self.payload / member).read_bytes())
        selected = self.install("--stage-only", "--select", VERSION)
        self.assertEqual(selected.returncode, 0, selected.stdout + selected.stderr)
        self.assert_editor_launches("bundled")
        self.assertTrue(source.is_file())

    def test_withdrawal_retires_editor_links_and_reselection_restores_them(self):
        self.installed_cli(guarded=True, version="9.9.8")
        self.add_editor_to_archive()
        staged = self.install("--stage-only")
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        withdrawn = self.install("--stage-only", "--select", "9.9.8")
        self.assertEqual(withdrawn.returncode, 0, withdrawn.stdout + withdrawn.stderr)
        self.assertFalse((self.prefix / ".ceditor-launcher").exists())
        for member in EDITOR_MEMBERS:
            self.assertFalse(self.managed_link(member).is_symlink())

        selected = self.install("--stage-only", "--select", VERSION)
        self.assertEqual(selected.returncode, 0, selected.stdout + selected.stderr)
        self.assert_editor_launches("bundled")
        for asset in EDITOR_MEMBERS[1:]:
            self.assertEqual(self.managed_link(asset).readlink(), self.prefix / "current" / asset)

    def test_first_bundled_editor_schedules_cleanup_for_compatible_update_worker(self):
        previous = self.installed_cli(guarded=True).parent
        self.add_editor_to_archive()
        census = self.prefix / ".update" / f"{JOB}.census.json"
        self.write(census, json.dumps({"version": 1, "transaction": JOB, "source": None,
                                       "terminals": [], "chats": [], "checkpoint_before": None}))
        census.chmod(0o600)
        Path(self.environment["FIXTURE_DAEMON_STATE"]).touch()
        self.environment.update(
            CAGENTS_UI_UPDATE_GUARD_FD="fixture-only",
            CAGENTS_INSTALL_CENSUS_PATH=str(census),
            CAGENTS_INSTALL_OUTCOME_PATH=str(census.with_suffix(".outcome.json")),
            FIXTURE_COMPATIBLE_WORKER="1",
            FIXTURE_STATUS_REPLY='{"ok":true,"command":"daemon.status","data":'
                                 '{"running":true,"daemon_version":"old"}}',
        )
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assert_editor_launches("bundled")
        self.assertEqual([event["previous"] for event in self.events()
                          if event["event"] == "settle-editor-install"], [str(previous)])

    def test_source_launcher_and_data_survive_failed_update_and_uninstall(self):
        source = self.install_source_editor()
        self.installed_cli(guarded=True)
        self.add_editor_to_archive()
        desktop = self.managed_link(EDITOR_MEMBERS[1])
        self.write(desktop, "source desktop configuration\n")
        config = self.home / "config/ceditor/settings.toml"
        state = self.home / ".local/state/ceditor/workspace.json"
        for item in (config, state):
            self.write(item, "editor data\n")
        before = self.managed_link("bin/ceditor").readlink()
        self.environment.update(FIXTURE_DAEMON_START_FAILS="1", FIXTURE_CHECKPOINT_BEFORE="a" * 64)
        failed = self.install("--restart-daemon")
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertIn("the new background service did not start", failed.stderr)
        self.assertEqual(self.managed_link("bin/ceditor").readlink(), before)
        self.assert_editor_launches("source")
        self.assertFalse((self.prefix / ".ceditor-launcher").exists())
        self.assertEqual(list(self.managed_link("bin/ceditor").parent.glob(".ceditor.cagents-install.*")), [])

        del self.environment["FIXTURE_DAEMON_START_FAILS"], self.environment["FIXTURE_CHECKPOINT_BEFORE"]
        staged = self.install("--stage-only")
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assert_editor_launches("bundled")
        result = self.uninstall("install.sh", "--purge")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.managed_link("bin/ceditor").readlink(), before)
        self.assert_editor_launches("source")
        self.assertTrue(source.is_file())
        self.assertEqual(desktop.read_text(), "source desktop configuration\n")
        for item in (config, state):
            self.assertEqual(item.read_text(), "editor data\n")

    def test_explicit_source_reinstall_survives_signed_updates(self):
        source = self.install_source_editor()
        self.add_editor_to_archive()
        self.assert_installed(self.install(), "candidate")
        self.assert_editor_launches("bundled")
        public = self.managed_link("bin/ceditor")
        managed = self.prefix / ".ceditor-launcher"
        self.assertEqual(public.readlink(), managed)

        # A source reinstall selects a private build with a preference marker.
        # A managed desktop entry in XDG_DATA_HOME still calls the same script.
        preference = source.parent.parent / ".prefer-source"
        preference.touch()
        public.unlink()
        public.symlink_to(SOURCE_EDITOR_LINK)
        self.package(version="9.10.0")
        result = self.install("--stage-only", version="9.10.0")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(public.readlink(), Path(SOURCE_EDITOR_LINK))
        self.assert_editor_launches("source")
        self.assert_editor_launches("source", managed)

        preference.unlink()
        self.package(version="9.10.1")
        result = self.install("--stage-only", version="9.10.1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(public.readlink(), managed)
        self.assert_editor_launches("bundled")

    def test_managed_launcher_upgrade_is_atomic_and_rolls_back_on_failure(self):
        self.installed_cli(guarded=True)
        self.add_editor_to_archive()
        managed = self.prefix / ".ceditor-launcher"
        v1 = '#!/bin/sh\n# cagents managed ceditor launcher v1\nprintf "%s\\n" old "$@"\n'
        self.executable(managed, v1)
        public = self.managed_link("bin/ceditor")
        public.parent.mkdir(parents=True, exist_ok=True)
        public.symlink_to(managed)
        inode = managed.stat().st_ino

        self.environment.update(FIXTURE_DAEMON_START_FAILS="1", FIXTURE_CHECKPOINT_BEFORE="a" * 64)
        failed = self.install("--restart-daemon")
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertIn("the new background service did not start", failed.stderr)
        self.assertEqual(managed.stat().st_ino, inode)
        self.assertEqual(managed.read_text(), v1)
        self.assert_editor_launches("old")
        self.assertEqual(list(self.prefix.glob(".ceditor-launcher.*")), [])

        del self.environment["FIXTURE_DAEMON_START_FAILS"], self.environment["FIXTURE_CHECKPOINT_BEFORE"]
        result = self.install("--stage-only")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertNotEqual(managed.stat().st_ino, inode)
        self.assertEqual(managed.read_text().splitlines()[1:3], [
            "# cagents managed ceditor launcher v1", "# cagents ceditor launcher revision 2",
        ])
        self.assertEqual(public.readlink(), managed)
        self.assert_editor_launches("bundled")
        self.assertEqual(list(self.prefix.glob(".ceditor-launcher.*")), [])

    def test_installer_keeps_newer_managed_launcher_and_uninstaller_recognizes_it(self):
        self.installed_cli(guarded=True)
        self.add_editor_to_archive()
        managed = self.prefix / ".ceditor-launcher"
        future = '#!/bin/sh\n# cagents managed ceditor launcher v1\n# cagents ceditor launcher revision 3\nprintf "%s\\n" future "$@"\n'
        self.executable(managed, future)
        self.assert_installed(self.install(), "installed")
        self.assertEqual(managed.read_text(), future)
        self.assert_editor_launches("future")

        result = self.uninstall("packaged helper")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(managed.exists())
        self.assertFalse(self.managed_link("bin/ceditor").is_symlink())

    def test_installer_refuses_an_unowned_file_at_managed_launcher_path(self):
        self.installed_cli(guarded=True)
        self.add_editor_to_archive()
        managed = self.prefix / ".ceditor-launcher"
        content = "#!/bin/sh\n# cagents managed ceditor launcher v1 unrelated\nexit 1\n"
        self.executable(managed, content)
        result = self.install()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"refusing to replace existing file {managed}", result.stderr)
        self.assertEqual(managed.read_text(), content)

    def test_bundled_editor_preserves_an_unrelated_public_launcher(self):
        self.add_editor_to_archive()
        custom = self.home / "custom-editor"
        self.executable(custom, '#!/bin/sh\nprintf "%s\\n" custom "$@"\n')
        public = self.managed_link("bin/ceditor")
        public.parent.mkdir(parents=True)
        public.symlink_to(custom)
        self.assert_installed(self.install(), "candidate")
        self.assertEqual(public.readlink(), custom)
        self.assert_editor_launches("custom")
        self.assert_editor_launches("bundled", self.prefix / ".ceditor-launcher")

    def managed_link(self, member):
        if member.startswith("bin/"):
            return self.home / ".local" / member
        if member.startswith("share/autostart/"):
            return self.home / "config/autostart" / Path(member).name
        return Path(self.environment["XDG_DATA_HOME"]) / member.removeprefix("share/")

    def place_copy(self, member, content):
        """A regular file where the installer keeps a link, as desktop tools leave it."""
        copy = self.managed_link(member)
        copy.parent.mkdir(parents=True, exist_ok=True)
        copy.write_bytes(content)
        return copy

    def assert_no_backups(self, copy):
        self.assertEqual(sorted(p.name for p in copy.parent.iterdir() if p.name != copy.name), [])

    def assert_adopted(self, result, member):
        copy = self.managed_link(member)
        self.assertEqual(os.readlink(copy), str(self.prefix / "current" / member))
        self.assertEqual(result.stderr.count("was an unchanged copy of the installed file"), 1,
                         result.stderr)
        self.assertIn(f"{copy} was an unchanged copy", result.stderr)
        self.assert_no_backups(copy)

    def test_copy_of_the_candidate_file_becomes_the_managed_link(self):
        member = "share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg"
        self.place_copy(member, (self.payload / member).read_bytes())
        result = self.install()
        self.assert_installed(result, 'candidate')
        self.assert_adopted(result, member)

    def test_copy_of_the_current_version_file_becomes_the_managed_link(self):
        # The candidate's file differs: the copy matches the version it was made from.
        previous = self.installed_cli(guarded=True).parent
        member = "share/metainfo/dev.cagents.Cagents.metainfo.xml"
        self.write(previous / member, "<component>previous</component>\n")
        self.place_copy(member, (previous / member).read_bytes())
        result = self.install()
        self.assert_installed(result, 'installed')
        self.assert_adopted(result, member)

    def test_copy_of_the_generated_autostart_entry_becomes_the_managed_link(self):
        # The workstation case: the entry an older install.sh generated, in its
        # words, copied over its link.
        previous = self.installed_cli(guarded=True).parent
        member = "share/autostart/dev.cagents.Cagents.Daemon.desktop"
        self.write(previous / member, (
            "[Desktop Entry]\nType=Application\nName=cagents daemon\n"
            "Comment=Keep cagents sessions available in the system tray\n"
            f'Exec="{self.prefix}/current/bin/cagents" daemon start\n'
            "Terminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n"))
        self.place_copy(member, (previous / member).read_bytes())
        result = self.install()
        self.assert_installed(result, 'installed')
        self.assert_adopted(result, member)
        self.assertIn("\nName=cagents background service\n", self.managed_link(member).read_text())

    def test_copy_of_an_entry_the_service_wrote_becomes_the_managed_link(self):
        self.installed_cli(guarded=True)
        member = "share/autostart/dev.cagents.Cagents.Daemon.desktop"
        written = b"[Desktop Entry]\nName=an older version's\n"
        mark = b"# Kept up to date by cagents until somebody changes it: "
        entry = mark + hashlib.sha256(written).hexdigest().encode() + b"\n" + written
        copy = self.place_copy(member, entry + b"Hidden=true\n")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"refusing to replace existing file {copy}", result.stderr)
        self.place_copy(member, entry)
        self.calls.unlink()
        result = self.install()
        self.assert_installed(result, 'installed')
        self.assert_adopted(result, member)

    def test_changed_copy_is_refused_before_installation_changes(self):
        previous = self.installed_cli(guarded=True).parent
        for member in ("bin/cagents", "share/applications/dev.cagents.Cagents.desktop",
                       "share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg",
                       "share/icons/hicolor/128x128/apps/dev.cagents.Cagents.png",
                       "share/metainfo/dev.cagents.Cagents.metainfo.xml",
                       "share/autostart/dev.cagents.Cagents.Daemon.desktop"):
            with self.subTest(member=member):
                self.write(previous / member, "previous\n")
                copy = self.place_copy(member, b"edited by the user\n")
                result = self.install()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"refusing to replace existing file {copy}", result.stderr)
                self.assertEqual(copy.read_bytes(), b"edited by the user\n")
                self.assert_no_backups(copy)
                self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")
                self.assertFalse((self.prefix / "versions" / VERSION).exists())
                self.assertFalse(any(e['event'] == 'daemon-start-fixture' for e in self.events()))
                copy.unlink()

    def test_directory_at_a_link_path_is_still_refused(self):
        member = "share/autostart/dev.cagents.Cagents.Daemon.desktop"
        self.managed_link(member).mkdir(parents=True)
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"refusing to replace existing file {self.managed_link(member)}", result.stderr)
        self.assertTrue(self.managed_link(member).is_dir())

    def test_failed_update_restores_the_adopted_copy(self):
        previous = self.installed_cli(guarded=True).parent
        member = "share/autostart/dev.cagents.Cagents.Daemon.desktop"
        self.write(previous / member, "[Desktop Entry]\nName=previous\n")
        copy = self.place_copy(member, (previous / member).read_bytes())
        before = copy.stat()
        self.environment["FIXTURE_DAEMON_START_FAILS"] = "1"
        self.environment["FIXTURE_CHECKPOINT_BEFORE"] = "a" * 64
        result = self.install("--restart-daemon")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the new background service did not start", result.stderr)
        self.assertIn(f"{copy} was an unchanged copy", result.stderr, "the copy was never replaced")
        self.assertIn(
            f"rolled back; restored the original file at {copy}",
            result.stderr,
            "the user was not told the earlier replacement was undone",
        )
        self.assertFalse(copy.is_symlink())
        self.assertEqual(copy.read_bytes(), (previous / member).read_bytes())
        self.assertEqual(copy.stat().st_ino, before.st_ino, "the original file was not the one restored")
        self.assert_no_backups(copy)
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")
        self.assertTrue((self.prefix / "versions" / VERSION).exists(),
                        "unverified service availability must retain its recovery target")

    def failed_update(self, **environment):
        self.installed_cli(guarded=True)
        # These store-conversion fixtures retain an already Ready checkpoint.
        # They cannot qualify for the fresh/empty installation exception.
        self.environment.update(FIXTURE_DAEMON_START_FAILS="1", FIXTURE_CHECKPOINT_BEFORE="a" * 64, **environment)
        result = self.install("--restart-daemon")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the new background service did not start", result.stderr)
        events = self.events()
        self.assertEqual(
            [e for e in events if e['event'] == 'unexpected'], [],
            "the installer ran a daemon with an option it may not know",
        )
        conversion = [(e['event'], e.get('source'), e.get('target')) for e in events
                      if e['event'] in ('stored-schema', 'downgrade-store', 'daemon-start-fixture')]
        return result, conversion

    def test_failed_update_converts_the_store_back_to_the_schema_it_had(self):
        result, conversion = self.failed_update(FIXTURE_STORED_SCHEMA="23")
        self.assertEqual(
            conversion,
            [("stored-schema", "candidate", None), ("daemon-start-fixture", None, None),
             ("downgrade-store", "candidate", "23")],
            "the store was not converted back to the schema recorded before the replacement started",
        )
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")
        self.assertTrue((self.prefix / "versions" / VERSION).exists(),
                        "unverified service availability must retain its recovery target")

    def test_stopped_upgrade_restores_the_store_schema_if_the_candidate_disappears(self):
        self.installed_cli(guarded=True)
        self.environment.update(FIXTURE_STORED_SCHEMA="34", FIXTURE_EXIT_BEFORE_FINAL_CENSUS="1",
                                FIXTURE_SELECTION_AT_DOWNGRADE=str(self.prefix / "current"))
        result = self.install()

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("the installation did not prove that the background service", result.stderr)
        conversion = [(event["event"], event.get("source"), event.get("target")) for event in self.events()
                      if event["event"] in ("stored-schema", "daemon-start-fixture", "downgrade-store")]
        self.assertEqual(conversion, [("stored-schema", "candidate", None), ("daemon-start-fixture", None, None),
                                      ("downgrade-store", "candidate", "34")])
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")

    def test_compatible_upgrade_does_not_start_a_replacement_if_the_daemon_exits(self):
        self.installed_cli(guarded=True)
        Path(self.environment["FIXTURE_DAEMON_STATE"]).touch()
        self.environment.update(FIXTURE_EXIT_AFTER_COMPATIBLE_STATUS="1",
                                FIXTURE_EXIT_BEFORE_FINAL_CENSUS="1")

        result = self.install()

        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("the installation did not prove that the background service", result.stderr)
        events = [event["event"] for event in self.events()]
        self.assertEqual(events.count("compatible-daemon-exited"), 1)
        self.assertNotIn("daemon-start-fixture", events)
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")

    def test_compatible_upgrade_rejects_a_different_ready_daemon(self):
        self.installed_cli(guarded=True)
        daemon_state = Path(self.environment['FIXTURE_DAEMON_STATE'])
        daemon_state.write_text('original\n')
        self.environment['FIXTURE_REPLACE_AFTER_COMPATIBLE_STATUS'] = '1'

        result = self.install()

        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('the installation did not prove that the background service', result.stderr)
        self.assertIn('the original background service could not be verified', result.stderr)
        events = [event['event'] for event in self.events()]
        self.assertEqual(events.count('compatible-daemon-replaced'), 1)
        self.assertNotIn('daemon-start-fixture', events)
        self.assertEqual(daemon_state.read_text(), 'replacement\n')
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')

    def test_failed_update_converts_a_store_the_replacement_created_back_to_the_oldest_schema(self):
        _, conversion = self.failed_update(FIXTURE_STORED_SCHEMA="")
        self.assertEqual(conversion[-1], ("downgrade-store", "candidate", "22"))
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")

    def test_store_that_cannot_be_converted_back_keeps_the_new_installation(self):
        result, _ = self.failed_update(FIXTURE_DOWNGRADE_FAILS="1")
        self.assertIn("could not convert the shared-model store back to schema 22", result.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), f"versions/{VERSION}")
        self.assertTrue((self.prefix / "versions" / VERSION / "bin/cagentsd").exists())

    def test_replacement_without_store_commands_is_installed_without_running_its_daemon(self):
        # Releases before the store commands: their daemon would start serving
        # when given an option, so only their command line may be asked.
        self.installed_cli(guarded=True)
        self.environment.update(FIXTURE_CLI_PREDATES_STORE_COMMANDS="1")
        result = self.install("--restart-daemon")
        self.assert_installed(result, "installed")
        events = [e['event'] for e in self.events()]
        self.assertNotIn("unexpected", events)
        self.assertNotIn("stored-schema", events)

    def test_failed_update_to_a_replacement_without_store_commands_converts_nothing_back(self):
        result, conversion = self.failed_update(FIXTURE_CLI_PREDATES_STORE_COMMANDS="1")
        self.assertEqual(conversion, [("daemon-start-fixture", None, None)])
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")
        self.assertTrue((self.prefix / "versions" / VERSION).exists(),
                        "unverified service availability must retain its recovery target")

    def test_unreadable_store_schema_leaves_the_installation_unchanged(self):
        self.installed_cli(guarded=True)
        self.environment.update(FIXTURE_STORED_SCHEMA_FAILS="1")
        result = self.install("--restart-daemon")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot read the shared-model store schema", result.stderr)
        events = self.events()
        self.assertNotIn("daemon-start-fixture", [e['event'] for e in events])
        self.assertNotIn("downgrade-store", [e['event'] for e in events])
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")
        self.assertTrue((self.prefix / "versions" / VERSION).exists(),
                        "unverified service availability must retain its recovery target")

    def test_copy_rewritten_after_the_check_is_kept_and_refused(self):
        previous = self.installed_cli(guarded=True).parent
        member = "share/autostart/dev.cagents.Cagents.Daemon.desktop"
        self.write(previous / member, "[Desktop Entry]\nName=previous\n")
        copy = self.place_copy(member, (previous / member).read_bytes())
        self.environment["FIXTURE_STATUS_REWRITES"] = str(copy)
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"refusing to replace existing file {copy}", result.stderr)
        self.assertEqual(copy.read_text(), "written during the installation\n")
        self.assert_no_backups(copy)
        self.assertEqual(os.readlink(self.prefix / "current"), "versions/old")

    def assert_files_installed_for_login(self, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), f"versions/{VERSION}")
        self.assertTrue((self.prefix / "versions" / VERSION / "bin/cagents").exists())
        self.assertTrue((self.home / "config/autostart/dev.cagents.Cagents.Daemon.desktop").is_symlink())
        self.assertIn("will start at graphical login", result.stdout)
        self.assertNotIn("your chats and terminals are ready", result.stdout)
        self.assertIn("command that starts the background service failed", result.stderr)
        self.assertFalse(Path(self.environment["FIXTURE_DAEMON_STATE"]).exists())
        proofs = [e['state'] for e in self.events() if e['event'] == 'census-verify']
        self.assertIn('no_source', proofs)
        self.assertNotIn('usable', proofs, 'failed first startup is not verified readiness')

    def test_fresh_install_keeps_files_and_login_autostart_when_daemon_start_fails(self):
        self.environment["FIXTURE_DAEMON_START_FAILS"] = "1"
        self.assert_files_installed_for_login(self.install())

    def test_legacy_candidate_starts_without_the_workspace_marker(self):
        self.environment.update(
            FIXTURE_LEGACY_WORKSPACE_START='1',
            CAGENTS_INSTALL_CANDIDATE_DAEMON='/stale/cagentsd',
        )

        result = self.install()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        starts = [e for e in self.events() if e['event'] == 'daemon-start-fixture']
        self.assertEqual(len(starts), 1)
        self.assertIsNone(starts[0]['workspace_candidate'])

    def test_candidate_starts_unmarked_when_the_workspace_marker_probe_fails(self):
        self.environment.update(
            FIXTURE_WORKSPACE_START_PROBE_FAILS='1',
            CAGENTS_INSTALL_CANDIDATE_DAEMON='/stale/cagentsd',
        )

        result = self.install()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        starts = [event for event in self.events() if event['event'] == 'daemon-start-fixture']
        self.assertEqual(len(starts), 1)
        self.assertIsNone(starts[0]['workspace_candidate'])
        self.assertIn('the check for how to start the background service failed', result.stderr)
        self.assertIn('usable', [event['state'] for event in self.events()
                                 if event['event'] == 'census-verify'])

    def test_absent_source_install_keeps_files_and_login_autostart_when_daemon_start_fails(self):
        self.installed_cli(guarded=True)
        self.environment["FIXTURE_DAEMON_START_FAILS"] = "1"
        self.assert_files_installed_for_login(self.install())

    def test_explicit_restart_without_a_source_keeps_files_and_login_autostart_after_failed_start(self):
        self.environment['FIXTURE_DAEMON_START_FAILS'] = '1'
        self.assert_files_installed_for_login(self.install('--restart-daemon'))

    def test_downgrade_refusal_starts_the_selected_candidate_and_verifies_ready(self):
        result, conversion = self.failed_update(FIXTURE_DOWNGRADE_FAILS='1', FIXTURE_FAIL_FIRST_DAEMON_START='1')
        self.assertEqual(conversion[-2:], [('downgrade-store', 'candidate', '22'), ('daemon-start-fixture', None, None)])
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertTrue(Path(self.environment['FIXTURE_DAEMON_STATE']).exists())
        receipt_paths = list(self.downloads.glob('*/update-outcome.json'))
        self.assertEqual(len(receipt_paths), 1)
        self.assertEqual(json.loads(receipt_paths[0].read_text())['outcome']['state'], 'usable')

    def test_downgrade_refusal_with_failed_restart_prints_the_exact_selected_start_command(self):
        result, _ = self.failed_update(FIXTURE_DOWNGRADE_FAILS='1')
        command = f"'{self.prefix / 'versions' / VERSION / 'bin/cagents'}' daemon start"
        self.assertIn(command, result.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertFalse(Path(self.environment['FIXTURE_DAEMON_STATE']).exists())

    def test_downgrade_refusal_with_started_unverified_service_gives_inspection_without_another_start(self):
        result, _ = self.failed_update(FIXTURE_DOWNGRADE_FAILS='1', FIXTURE_FAIL_FIRST_DAEMON_START='1',
                                       FIXTURE_CENSUS_VERIFICATION_FAILS='1')
        cli = self.prefix / 'versions' / VERSION / 'bin/cagents'
        self.assertIn('command that starts the background service completed, but readiness and the original inventory remain unverified', result.stderr)
        self.assertIn(f"'{cli}' --no-start daemon status", result.stderr)
        self.assertIn(f"'{cli}' --no-start terminal list", result.stderr)
        self.assertNotIn('Start it with', result.stderr)
        self.assertNotIn(f"'{cli}' daemon start", result.stderr)
        starts = [e['executable'] for e in self.events() if e['event'] == 'daemon-start-fixture']
        self.assertEqual(starts, [str(cli), str(cli)], 'a completed target start must not be retried or replaced')
        workspace_candidates = [e['workspace_candidate'] for e in self.events()
                                if e['event'] == 'daemon-start-fixture']
        self.assertEqual(workspace_candidates, [str(cli.with_name('cagentsd'))] * 2)
        self.assertTrue(Path(self.environment['FIXTURE_DAEMON_STATE']).exists())
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        paths = list(self.downloads.glob('*/update-outcome.json'))
        self.assertEqual(len(paths), 1)
        receipt = json.loads(paths[0].read_text())['outcome']
        self.assertEqual(receipt['state'], 'unverified')
        self.assertEqual(receipt['serving']['host_session_id'], 'fixture-daemon')
        self.assertEqual(receipt['readiness'], 'ready')

    def test_downgrade_refusal_with_nonzero_start_but_serving_unverified_service_is_not_restarted(self):
        result, _ = self.failed_update(FIXTURE_DOWNGRADE_FAILS='1', FIXTURE_FAIL_FIRST_DAEMON_START='1',
                                       FIXTURE_CENSUS_VERIFICATION_FAILS='1', FIXTURE_START_NONZERO_AFTER_READY='1')
        cli = self.prefix / 'versions' / VERSION / 'bin/cagents'
        self.assertIn('command that starts the background service failed, but a stopped service was not proven', result.stderr)
        self.assertIn(f"'{cli}' --no-start daemon status", result.stderr)
        self.assertIn(f"'{cli}' --no-start terminal list", result.stderr)
        self.assertNotIn('Start it with', result.stderr)
        self.assertNotIn(f"'{cli}' daemon start", result.stderr)
        self.assertEqual([e['executable'] for e in self.events() if e['event'] == 'daemon-start-fixture'],
                         [str(cli), str(cli)])
        self.assertTrue(Path(self.environment['FIXTURE_DAEMON_STATE']).exists())
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        receipts = list(self.downloads.glob('*/update-outcome.json'))
        self.assertEqual(len(receipts), 1)
        self.assertEqual(json.loads(receipts[0].read_text())['outcome']['state'], 'unverified')

    def test_same_version_pending_recovery_is_reported_before_already_installed_or_capture(self):
        first = self.install()
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        self.calls.unlink()
        self.environment.update(CAGENTS_UI_UPDATE_GUARD_FD='fixture-only', FIXTURE_PENDING_RECOVERY='1')
        retry = self.install('--restart-daemon')
        self.assertNotEqual(retry.returncode, 0)
        self.assertIn(f"'{self.prefix / 'versions' / VERSION / 'bin/cagents'}' --no-start daemon recover-update", retry.stderr)
        self.assertNotIn('already installed', retry.stderr)
        self.assertEqual([e['event'] for e in self.events()], ['verify', 'pending-inspect'])

    def test_retained_failed_candidate_can_resume_the_same_version_after_revalidation(self):
        self.failed_update(FIXTURE_DOWNGRADE_FAILS='1')
        candidate = self.prefix / 'versions' / VERSION
        inode = (candidate / 'bin/cagents').stat().st_ino
        marker = candidate / '.cagents-retained-candidate-v1.json'
        self.assertEqual(marker.stat().st_mode & 0o777, 0o600)
        self.assertEqual(json.loads(marker.read_text()), {'version': 1, 'archive_sha256': hashlib.sha256(self.archive.read_bytes()).hexdigest()})
        self.calls.unlink()
        self.environment.pop('FIXTURE_DAEMON_START_FAILS')
        self.environment.pop('FIXTURE_DOWNGRADE_FAILS')
        self.environment['CAGENTS_UI_UPDATE_GUARD_FD'] = 'fixture-only'
        retried = self.install('--restart-daemon')
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        self.assertEqual((candidate / 'bin/cagents').stat().st_ino, inode)
        self.assertTrue(Path(self.environment['FIXTURE_DAEMON_STATE']).exists())
        self.assertFalse(marker.exists(), 'a verified completed install clears failure bookkeeping')

    def test_interrupted_first_marker_write_allows_an_ordinary_install_retry(self):
        marker = self.prefix / ".cagents-install-root"
        self.write(marker, "")
        marker.chmod(0o600)

        retry = self.install()

        self.assertEqual(retry.returncode, 0, retry.stdout + retry.stderr)
        self.assertEqual(marker.read_text(), "cagents install root\n")
        self.assertEqual((self.prefix / "current").readlink(), Path(f"versions/{VERSION}"))
        self.assertTrue((self.home / ".local/bin/cagents").is_file())

    def test_upgrade_repairs_the_marker_of_an_existing_legacy_install(self):
        previous = "9.9.8"
        self.package(version=previous)
        first = self.install(version=previous)
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        marker = self.prefix / ".cagents-install-root"
        # The old comparison stripped trailing newlines and let this
        # interrupted marker survive a successful install.
        marker.write_text("cagents install root")
        Path(self.environment["FIXTURE_DAEMON_STATE"]).unlink()
        self.package()

        upgrade = self.install()

        self.assertEqual(upgrade.returncode, 0, upgrade.stdout + upgrade.stderr)
        self.assertEqual(marker.read_bytes(), b"cagents install root\n")
        self.assertEqual((self.prefix / "current").readlink(), Path(f"versions/{VERSION}"))
        self.assertTrue((self.prefix / "versions" / previous / "bin/cagents").is_file())

    def test_legacy_marker_does_not_claim_a_prefix_with_an_aliased_version(self):
        first = self.install()
        self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
        marker = self.prefix / ".cagents-install-root"
        marker.write_text("cagents install root")
        selected = self.prefix / "versions" / VERSION
        unrelated = self.directory / "another version"
        selected.rename(unrelated)
        selected.symlink_to(unrelated)

        retry = self.install()

        self.assertNotEqual(retry.returncode, 0, retry.stdout + retry.stderr)
        self.assertIn("refusing to use non-empty unowned directory", retry.stderr)
        self.assertEqual(marker.read_bytes(), b"cagents install root")
        self.assertEqual(selected.readlink(), unrelated)

    def test_interrupted_marker_publication_leaves_a_recoverable_pending_file(self):
        move = self.tools / "mv"
        self.executable(move, '''#!/bin/sh
for argument do destination=$argument; done
case $destination in
    */.cagents-install-root) exit 7 ;;
esac
exec /usr/bin/mv "$@"
''')
        marker = self.prefix / ".cagents-install-root"

        interrupted = self.install()

        self.assertNotEqual(interrupted.returncode, 0, interrupted.stdout + interrupted.stderr)
        self.assertIn("cannot publish the installation marker", interrupted.stderr)
        self.assertFalse(marker.exists())
        pending, = self.prefix.glob(".cagents-install-root.pending.??????")
        self.assertEqual(pending.read_text(), "cagents install root\n")
        self.assertEqual(pending.stat().st_mode & 0o777, 0o600)
        self.assertFalse((self.prefix / "current").exists())
        move.unlink()

        retry = self.install()

        self.assertEqual(retry.returncode, 0, retry.stdout + retry.stderr)
        self.assertEqual(marker.read_text(), "cagents install root\n")
        self.assertFalse(pending.exists())
        self.assertEqual((self.prefix / "current").readlink(), Path(f"versions/{VERSION}"))

    def test_incomplete_first_marker_does_not_claim_a_prefix_with_user_files(self):
        marker = self.prefix / ".cagents-install-root"
        unrelated = self.prefix / "unrelated"
        self.write(marker, "cagents install root")
        marker.chmod(0o600)
        self.write(unrelated, "fixture user file\n")

        result = self.install()

        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(marker.read_text(), "cagents install root")
        self.assertIn("refusing to use non-empty unowned directory", result.stderr)
        self.assertEqual(unrelated.read_text(), "fixture user file\n")
        self.assertFalse((self.prefix / "current").exists())

    def test_incomplete_first_marker_does_not_claim_a_shared_prefix(self):
        marker = self.prefix / ".cagents-install-root"
        self.write(marker, "cagents install")
        marker.chmod(0o600)
        self.prefix.chmod(0o775)

        result = self.install()

        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("directory you do not privately own", result.stderr)
        self.assertEqual(marker.read_text(), "cagents install")
        self.assertFalse((self.prefix / "current").exists())

    def test_first_marker_refuses_an_unsafe_pending_path(self):
        marker = self.prefix / ".cagents-install-root"
        pending = marker.with_name(".cagents-install-root.pending.AbCd12")
        unrelated = self.directory / "user file outside the prefix"
        self.write(unrelated, "")
        unrelated.chmod(0o600)
        self.prefix.mkdir()
        pending.symlink_to(unrelated)

        result = self.install()

        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("unsafe pending installation marker", result.stderr)
        self.assertEqual(pending.readlink(), unrelated)
        self.assertEqual(unrelated.read_text(), "")
        self.assertFalse(marker.exists())
        self.assertFalse((self.prefix / "current").exists())

    def test_first_marker_can_be_published_while_another_pending_file_is_written(self):
        marker = self.prefix / ".cagents-install-root"
        pending = marker.with_name(".cagents-install-root.pending.AbCd12")
        self.write(pending, "")
        pending.chmod(0o600)
        self.executable(self.tools / "find", '''#!/bin/sh
/usr/bin/find "$@" || exit
case $1 in
    */.cagents-install-root.pending.AbCd12) printf '%s\\n' 'cagents install root' > "$1" ;;
esac
''')

        result = self.install()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(marker.read_text(), "cagents install root\n")
        self.assertFalse(pending.exists())
        self.assertEqual((self.prefix / "current").readlink(), Path(f"versions/{VERSION}"))

    def test_competing_publication_can_collect_a_pending_marker_before_rename(self):
        self.executable(self.tools / "mv", '''#!/bin/sh
set -eu
for argument do destination=$argument; done
case $destination in
    */.cagents-install-root)
        competing=$(mktemp "$destination.pending.XXXXXX")
        cat "$2" > "$competing"
        /usr/bin/mv -Tf "$competing" "$destination"
        rm -f "$2"
        exit 7
        ;;
esac
exec /usr/bin/mv "$@"
''')
        marker = self.prefix / ".cagents-install-root"

        result = self.install()

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(marker.read_text(), "cagents install root\n")
        self.assertEqual(list(self.prefix.glob(".cagents-install-root.pending.*")), [])
        self.assertEqual((self.prefix / "current").readlink(), Path(f"versions/{VERSION}"))

    def test_published_marker_retry_only_cleans_its_own_pending_names(self):
        marker = self.prefix / ".cagents-install-root"
        residue = self.prefix / ".cagents-install-root.pending.AbCd12"
        foreign = self.prefix / ".cagents-install-root.pending.!!!!!!"
        self.write(marker, "cagents install root\n")
        self.write(residue, "cagents install")
        self.write(foreign, "")
        residue.chmod(0o600)
        foreign.chmod(0o600)

        retry = self.install()

        self.assertEqual(retry.returncode, 0, retry.stdout + retry.stderr)
        self.assertFalse(residue.exists())
        self.assertEqual(foreign.read_text(), "")
        self.assertEqual((self.prefix / "current").readlink(), Path(f"versions/{VERSION}"))

    def test_interrupted_candidate_move_allows_an_ordinary_install_retry(self):
        rmdir = self.tools / 'rmdir'
        self.executable(rmdir, '''#!/bin/sh
/usr/bin/rmdir "$@" || exit
case ${1##*/} in
    .staging.*) kill -KILL "$PPID" ;;
esac
''')
        interrupted = self.install()
        self.assertNotEqual(interrupted.returncode, 0, interrupted.stdout + interrupted.stderr)
        rmdir.unlink()
        candidate = self.prefix / 'versions' / VERSION
        executable = candidate / 'bin/cagents'
        original = executable.stat()
        self.assertFalse((self.prefix / 'current').is_symlink())
        self.assertFalse(Path(self.environment['FIXTURE_DAEMON_STATE']).exists())

        retry = self.install()
        self.assertEqual(retry.returncode, 0, retry.stdout + retry.stderr)
        self.assertTrue(os.path.samestat(original, executable.stat()))
        self.assertEqual((self.prefix / 'current').readlink(), Path(f'versions/{VERSION}'))
        self.assertTrue((self.home / '.local/bin/cagents').is_file())
        self.assertFalse((candidate / '.cagents-retained-candidate-v1.json').exists())

    def local_install_fixture(self):
        self.prefix = self.home / 'data/cagents-install'
        checkout = self.directory / 'checkout'
        scripts = checkout / 'scripts'
        scripts.mkdir(parents=True)
        shutil.copy2(ROOT / 'install.sh', checkout / 'install.sh')
        shutil.copy2(ROOT / 'scripts/install-local', scripts / 'install-local')
        self.write(checkout / 'Cargo.toml', '[package]\nname = "fixture"\nversion = "9.9.9"\n')
        self.write(checkout / 'mise.toml', '')
        builds = self.directory / 'builds'
        self.executable(scripts / 'package-linux.sh', '''#!/bin/sh
set -eu
printf '%s\n' "$VERSION" >> "$FIXTURE_BUILDS"
cp "$CAGENTS_ARCHIVE" "$CAGENTS_CHECKSUMS" "$CAGENTS_DIST_DIR/"
''')
        self.executable(self.tools / 'readelf', '#!/bin/sh\necho GLIBC_2.35\n')
        self.environment.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1',
                                GIT_AUTHOR_NAME='Fixture', GIT_AUTHOR_EMAIL='fixture@example.invalid',
                                GIT_COMMITTER_NAME='Fixture', GIT_COMMITTER_EMAIL='fixture@example.invalid',
                                FIXTURE_BUILDS=str(builds))

        def git(*arguments):
            return subprocess.run(['git', *arguments], cwd=checkout, env=self.environment,
                                  check=True, text=True, capture_output=True).stdout.strip()

        git('init', '-q', '--initial-branch=main')
        git('add', '.')
        git('commit', '-qm', 'fixture')
        def run(*arguments):
            return subprocess.run(['bash', str(scripts / 'install-local'), '--this-commit', *arguments],
                                  cwd=checkout, env=self.environment, text=True, capture_output=True,
                                  timeout=INSTALL_TIMEOUT_SECONDS)

        version = f'{VERSION}+local.{git("rev-parse", "--short=9", "HEAD")}'
        self.package(version=version)
        return version, builds, git, run

    def local_archive_cache(self):
        cache_key = hashlib.sha256(os.fsencode(self.prefix.resolve()) + b'\n').hexdigest()
        return self.downloads / 'cagents-install-local' / cache_key

    def assert_first_local_install_retries(self, *, after_selector):
        self.add_editor_to_archive()
        version, builds, _, run = self.local_install_fixture()
        if after_selector:
            interruption_tool = self.tools / 'mv'
            self.executable(interruption_tool, '''#!/bin/sh
/usr/bin/mv "$@" || exit
for destination do :; done
case "$destination" in
    # Its parent holds the lock for the installer.
    */current) kill -KILL $(ps -o ppid= -p "$PPID") "$PPID" ;;
esac
''')
        else:
            interruption_tool = self.tools / 'rmdir'
            self.executable(interruption_tool, '''#!/bin/sh
/usr/bin/rmdir "$@" || exit
case ${1##*/} in
    .staging.*) kill -KILL "$PPID" ;;
esac
''')
        interrupted = run('--stage-only')
        self.assertNotEqual(interrupted.returncode, 0, interrupted.stdout + interrupted.stderr)
        interruption_tool.unlink()

        current = self.prefix / 'current'
        candidate = self.prefix / 'versions' / version
        executable = candidate / 'bin/cagents'
        original = executable.stat()
        public = self.home / '.local/bin/cagents'
        self.assertFalse(public.is_symlink())
        self.assertEqual(current.is_symlink(), after_selector)
        receipt = candidate / '.cagents-local-first-install-v1'
        self.assertEqual(receipt.read_text().strip(), hashlib.sha256(self.archive.read_bytes()).hexdigest())
        self.assertEqual(stat.S_IMODE(receipt.stat().st_mode), 0o600)
        if not after_selector:
            self.installed_cli(guarded=True, version='9.9.8')
            refused = run('--stage-only')
            self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
            self.assertIn('a different version is already selected', refused.stderr)
            self.assertEqual(current.readlink(), Path('versions/9.9.8'))
            self.assertFalse(public.is_symlink())
            self.assertTrue(receipt.exists())
            current.unlink()

        retried = run('--yes')
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        self.assertIn('The background service starts when you open cagents.', retried.stdout)
        self.assertEqual(current.readlink(), Path(f'versions/{version}'))
        self.assertEqual(public.resolve(), executable)
        self.assertTrue(os.path.samestat(original, executable.stat()))
        self.assertTrue((self.home / 'config/autostart/dev.cagents.Cagents.Daemon.desktop').is_file())
        self.assert_editor_launches('bundled')
        self.assertEqual(builds.read_text().splitlines(), [version])
        self.assertFalse((self.local_archive_cache() / version).exists())
        self.assertFalse(receipt.exists())
        self.assertFalse((candidate / '.cagents-local-candidate-v1').exists())
        self.assertFalse((candidate / '.cagents-retained-candidate-v1.json').exists())
        self.assertFalse(any(e['event'] in ('daemon-start-fixture', 'daemon-stop', 'upgrade')
                             for e in self.events()))

    def test_install_local_retries_a_first_install_interrupted_after_tree_publication(self):
        self.assert_first_local_install_retries(after_selector=False)

    def test_install_local_retries_a_first_install_interrupted_after_selector_publication(self):
        self.assert_first_local_install_retries(after_selector=True)

    def test_install_local_retries_an_interrupted_private_stage(self):
        version, builds, git, run = self.local_install_fixture()
        previous = self.installed_cli(guarded=True, version='9.9.8')
        daemon = Path(self.environment['FIXTURE_DAEMON_STATE'])
        daemon.write_text('original owner\n')
        original_daemon = daemon.stat()
        public = self.home / '.local/bin/cagents'
        public.parent.mkdir(parents=True)
        public.symlink_to(self.prefix / 'current/bin/cagents')
        output = self.local_archive_cache() / version
        candidate = self.prefix / 'versions' / version
        receipt = candidate / '.cagents-local-stage-archive-v1'
        marker = candidate / '.cagents-local-candidate-v1'
        pending = candidate / '.cagents-retained-candidate-v1.json'

        rmdir = self.tools / 'rmdir'
        self.executable(rmdir, '''#!/bin/sh
/usr/bin/rmdir "$@" || exit
case ${1##*/} in
    .staging.*) kill -KILL "$PPID" ;;
esac
''')
        interrupted = run('--stage-only')
        self.assertNotEqual(interrupted.returncode, 0, interrupted.stdout + interrupted.stderr)
        rmdir.unlink()
        original = (candidate / 'bin/cagents').stat()
        self.assertEqual(public.resolve(), previous / 'cagents')
        self.assertFalse(marker.exists())
        self.assertEqual(json.loads(pending.read_text())['archive_sha256'],
                         hashlib.sha256(self.archive.read_bytes()).hexdigest())
        self.assertTrue(os.path.samestat(original_daemon, daemon.stat()))

        current = self.prefix / 'current'
        prior_target = current.readlink()
        current.unlink()
        refused = run('--stage-only')
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertIn('the private stage no longer has a selected installation', refused.stderr)
        self.assertFalse(current.is_symlink())
        self.assertTrue(pending.exists())
        current.symlink_to(prior_target)

        legacy = self.install('--stage-only', version=version)
        self.assertNotEqual(legacy.returncode, 0, legacy.stdout + legacy.stderr)
        self.assertIn('the private stage requires the local installer and its verified archive', legacy.stderr)
        self.assertEqual(public.resolve(), previous / 'cagents')

        # A self-consistent replacement manifest does not authenticate the old
        # stage. Refuse before either installer coordinator can run.
        saved = output / self.archive.name
        saved_manifest = output / self.checksums.name
        contents, manifest = saved.read_bytes(), saved_manifest.read_bytes()
        saved.write_bytes(gzip.compress(gzip.decompress(contents), compresslevel=1, mtime=1))
        self.assertNotEqual(saved.read_bytes(), contents)
        saved_manifest.write_text(f'{hashlib.sha256(saved.read_bytes()).hexdigest()}  {saved.name}\n')
        calls_before = self.calls.read_bytes()
        rejected = run('--stage-only')
        self.assertNotEqual(rejected.returncode, 0, rejected.stdout + rejected.stderr)
        self.assertIn('staged archive differs', rejected.stderr)
        self.assertEqual(self.calls.read_bytes(), calls_before)
        self.environment.update(CAGENTS_ARCHIVE=str(saved), CAGENTS_CHECKSUMS=str(saved_manifest))
        direct = self.install('--stage-for-upgrade', version=version)
        self.assertNotEqual(direct.returncode, 0, direct.stdout + direct.stderr)
        self.assertIn('staged archive differs', direct.stderr)
        self.assertEqual(self.calls.read_bytes(), calls_before)
        self.environment.update(CAGENTS_ARCHIVE=str(self.archive), CAGENTS_CHECKSUMS=str(self.checksums))
        saved.write_bytes(contents)
        saved_manifest.write_bytes(manifest)

        receipt.chmod(0o644)
        rejected = run('--stage-only')
        self.assertNotEqual(rejected.returncode, 0, rejected.stdout + rejected.stderr)
        self.assertIn('unsafe local stage archive receipt', rejected.stderr)
        self.assertEqual(self.calls.read_bytes(), calls_before)
        receipt.chmod(0o600)

        # A later interruption can leave the private routing write behind.
        routing = candidate / '.deferred-owner.json'
        self.write(routing, '{"version":1,"owner_version":null}\n')
        routing.chmod(0o600)
        # A stage created by an earlier install-local still uses its original
        # archives, provided the installed receipt authenticates them.
        legacy_output = self.downloads / 'cagents-install-local' / version
        output.rename(legacy_output)
        retried = run('--stage-only')
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        legacy_output.rename(output)
        self.assertFalse(routing.exists())
        self.assertFalse(pending.exists())
        self.assertTrue(os.path.samestat(original, (candidate / 'bin/cagents').stat()))
        self.assertEqual(marker.read_text(), '9.9.8\n')
        self.assertEqual(receipt.read_text(), f'{hashlib.sha256(contents).hexdigest()}\n')
        self.assertEqual(public.resolve(), previous / 'cagents')
        self.assertEqual(builds.read_text().splitlines(), [version])
        self.assertFalse(any(e['event'] in ('daemon-start-fixture', 'daemon-stop') for e in self.events()))
        self.assertTrue(os.path.samestat(original_daemon, daemon.stat()))

        upgraded = run('--yes')
        self.assertEqual(upgraded.returncode, 0, upgraded.stdout + upgraded.stderr)
        self.assertEqual(self.events()[-1], {'event': 'upgrade',
                                             'executable': str(candidate / 'bin/cagents'),
                                             'arguments': ['--yes']})
        (candidate / 'bin/cagents').write_text('#!/bin/sh\nexit 97\n')
        rejected = run('--yes')
        self.assertNotEqual(rejected.returncode, 0, rejected.stdout + rejected.stderr)
        self.assertIn('the prepared candidate contents changed', rejected.stderr)
        self.assertEqual(sum(e['event'] == 'upgrade' for e in self.events()), 1)
        self.assertEqual(public.resolve(), previous / 'cagents')

        # Model a standby publishing its selection before reporting readiness.
        shutil.copyfile(self.payload / 'bin/cagents', candidate / 'bin/cagents')
        self.environment['FIXTURE_SELECT_BEFORE_RETIRING_STAGE'] = '1'
        staged = run('--stage-only')
        del self.environment['FIXTURE_SELECT_BEFORE_RETIRING_STAGE']
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(current.readlink(), Path(f'versions/{version}'))
        self.assertTrue(saved.exists())
        marker.rename(candidate / '.cagents-local-source-v1')
        # The standby exits, and rollback restores the original installation.
        current.unlink()
        current.symlink_to(prior_target)
        git('commit', '-q', '--allow-empty', '-m', 'next fixture build')
        following = f'{VERSION}+local.{git("rev-parse", "--short=9", "HEAD")}'
        self.package(version=following)

        next_stage = run('--stage-only')

        self.assertEqual(next_stage.returncode, 0, next_stage.stdout + next_stage.stderr)
        self.assertEqual(current.readlink(), prior_target)
        self.assertTrue((self.prefix / 'versions' / following / marker.name).is_file())
        self.assertEqual(receipt.read_text(), f'{hashlib.sha256(contents).hexdigest()}\n')
        self.assertTrue(saved.is_file(), 'rollback lost the cached retry archive')
        self.assertEqual(saved.read_bytes(), contents)
        self.assertEqual(saved_manifest.read_bytes(), manifest)

    def test_install_local_restages_the_same_archive_after_stopped_candidate_rollback(self):
        version, builds, _, run = self.local_install_fixture()
        previous = self.installed_cli(guarded=True, version='9.9.8')
        daemon = Path(self.environment['FIXTURE_DAEMON_STATE'])
        daemon.write_text('recovered owner\n')
        original_daemon = daemon.stat()
        staged = run('--stage-only')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)

        current = self.prefix / 'current'
        public = self.home / '.local/bin/cagents'
        candidate = self.prefix / 'versions' / version
        cli = candidate / 'bin/cagents'
        original_cli = cli.stat()
        stage = candidate / '.cagents-local-candidate-v1'
        source = candidate / '.cagents-local-source-v1'
        routing = candidate / '.deferred-owner.json'
        receipt = candidate / '.cagents-local-stage-archive-v1'
        digest = receipt.read_bytes()
        # Reproduce the on-disk state left by publication and selector rollback.
        selection = self.prefix / '.fixture-selection'
        selection.symlink_to(f'versions/{version}')
        selection.replace(current)
        stage.rename(source)
        selection.symlink_to('versions/9.9.8')
        selection.replace(current)
        self.write(routing, '{"version":1,"owner_version":"9.9.8"}\n')
        routing.chmod(0o600)

        cached = self.local_archive_cache() / version
        archive = cached / self.archive.name
        manifest = cached / self.checksums.name
        original_archive, original_manifest = archive.read_bytes(), manifest.read_bytes()
        repacked = gzip.compress(gzip.decompress(original_archive), compresslevel=1, mtime=1)
        self.assertNotEqual(repacked, original_archive)
        archive.write_bytes(repacked)
        manifest.write_text(f'{hashlib.sha256(repacked).hexdigest()}  {archive.name}\n')
        rejected = run('--stage-only')
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('staged archive differs', rejected.stderr)
        archive.write_bytes(original_archive)
        manifest.write_bytes(original_manifest)

        extra = candidate / 'unexpected'
        extra.write_text('keep this file\n')
        rejected = run('--stage-only')
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('the prepared candidate contains unexpected entries', rejected.stderr)
        self.assertEqual(extra.read_text(), 'keep this file\n')
        extra.unlink()

        source.chmod(0o644)
        rejected = run('--stage-only')
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('the prepared candidate contains unexpected entries', rejected.stderr)
        source.chmod(0o600)

        self.environment['FIXTURE_PENDING_RECOVERY'] = '1'
        rejected = run('--stage-only')
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('retained recovery requires the explicit command', rejected.stderr)
        del self.environment['FIXTURE_PENDING_RECOVERY']
        self.assertFalse(stage.exists())
        self.assertEqual(source.read_text(), '9.9.8\n')
        self.assertTrue(routing.is_file())
        self.assertEqual(public.resolve(), previous / 'cagents')

        retried = run('--stage-only')
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        self.assertIn('Your current installation is still serving', retried.stdout)
        self.assertEqual(stage.read_text(), '9.9.8\n')
        self.assertFalse(source.exists())
        self.assertFalse(routing.exists())
        self.assertEqual(receipt.read_bytes(), digest)
        self.assertTrue(os.path.samestat(original_cli, cli.stat()))
        self.assertTrue(os.path.samestat(original_daemon, daemon.stat()))
        self.assertEqual(public.resolve(), previous / 'cagents')
        self.assertEqual(builds.read_text().splitlines(), [version])
        self.assertFalse(any(event['event'] in ('daemon-start-fixture', 'daemon-stop', 'upgrade')
                             for event in self.events()))

    def test_standalone_retry_can_resume_a_verified_prepared_candidate(self):
        candidate = self.prepare_candidate()
        inode = (candidate / 'bin/cagents').stat().st_ino
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        result = self.install('--restart-daemon')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((candidate / 'bin/cagents').stat().st_ino, inode)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')

    def test_pending_recovery_precedes_repacked_archive_marker_mismatch(self):
        self.failed_update(FIXTURE_DOWNGRADE_FAILS='1')
        # Repack identical bytes with different tar metadata, as install-local
        # may do. The existing executable tree still matches the new archive.
        item = self.payload / 'bin/cagents'
        os.utime(item, (item.stat().st_atime, item.stat().st_mtime + 5))
        self.package()
        self.calls.unlink()
        self.environment.update(CAGENTS_UI_UPDATE_GUARD_FD='fixture-only', FIXTURE_PENDING_RECOVERY='1')
        retry = self.install('--restart-daemon')
        self.assertNotEqual(retry.returncode, 0)
        self.assertIn('daemon recover-update --checkpoint', retry.stderr)
        self.assertNotIn('archive differs', retry.stderr)
        self.assertEqual([e['event'] for e in self.events()], ['verify', 'pending-inspect'])

    def test_pending_recovery_precedes_existing_tree_errors_without_executing_that_tree(self):
        candidate = self.prepare_candidate()
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        extra = candidate / '.older-retained-layout'
        extra.write_text('retained older-layout evidence\n')
        forbidden_execution = self.directory / 'untrusted-candidate-executed'
        self.environment.update(FIXTURE_FORBIDDEN_CLI=str(candidate / 'bin/cagents'),
                                FIXTURE_FORBIDDEN_EXECUTION=str(forbidden_execution),
                                FIXTURE_PENDING_RECOVERY='1')
        before = {str(p.relative_to(candidate)): (p.read_bytes(), p.stat().st_mode & 0o777)
                  for p in candidate.rglob('*') if p.is_file()}
        for selected in ('versions/old', f'versions/{VERSION}'):
            with self.subTest(current=selected):
                (self.prefix / 'current').unlink()
                (self.prefix / 'current').symlink_to(selected)
                pending = self.install('--restart-daemon')
                self.assertNotEqual(pending.returncode, 0)
                self.assertIn(f"'{candidate / 'bin/cagents'}' --no-start daemon recover-update", pending.stderr)
                self.assertNotIn('unexpected entries', pending.stderr)
                self.assertFalse(forbidden_execution.exists(), 'inspection must execute only the authenticated archive CLI')
                events = self.events()
                self.assertEqual([e['event'] for e in events], ['verify', 'pending-inspect'])
                inspector = Path(events[1]['executable'])
                self.assertTrue(inspector.is_relative_to(self.downloads), inspector)
                self.assertEqual(events[1]['candidate'], str(candidate / 'bin/cagents'))
                self.assertEqual(os.readlink(self.prefix / 'current'), selected)
                after = {str(p.relative_to(candidate)): (p.read_bytes(), p.stat().st_mode & 0o777)
                         for p in candidate.rglob('*') if p.is_file()}
                self.assertEqual(after, before, 'pending inspection may not modify or replace retained evidence')
                self.calls.unlink()
        self.environment.pop('FIXTURE_PENDING_RECOVERY')
        rejected = self.install('--restart-daemon')
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn('unexpected entries', rejected.stderr, 'no-pending retries still require complete tree validation')
        self.assertEqual([e['event'] for e in self.events()], ['verify', 'pending-inspect'])
        self.assertFalse(forbidden_execution.exists())
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')

    def prepare_candidate(self, *, serving=False):
        self.installed_cli(guarded=True)
        self.environment['CAGENTS_UI_UPDATE_GUARD_FD'] = 'fixture-only'
        self.environment['FIXTURE_WINDOWS_PREPARED'] = '1'
        source_state = Path(self.environment['FIXTURE_DAEMON_STATE'])
        if serving:
            source_state.write_text('original service remains available\n')
        result = self.install('--prepare-candidate', JOB)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('Prepared cagents', result.stdout)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertEqual([e['event'] for e in self.events()], ['verify'])
        self.assertTrue(self.events()[0]['stage_only'], 'preparation must allow prepared live windows')
        self.assertFalse((self.home / '.local/bin/cagents').exists())
        self.assertFalse((self.home / 'config/autostart').exists())
        if serving:
            self.assertEqual(source_state.read_text(), 'original service remains available\n')
        else:
            self.assertFalse(source_state.exists())
        self.assertEqual(list(self.downloads.iterdir()), [])
        self.assertEqual(Path(self.environment['FIXTURE_SYNC_CALL']).read_text(),
                         f'-f {self.prefix / "versions"}\n')
        candidate = self.prefix / 'versions' / VERSION
        marker = candidate / '.cagents-prepared-candidate-v1.json'
        self.assertEqual(marker.stat().st_mode & 0o777, 0o600)
        self.assertEqual(json.loads(marker.read_text()), {
            'version': 1, 'job': JOB,
            'archive_sha256': hashlib.sha256(self.archive.read_bytes()).hexdigest(),
        })
        self.calls.unlink()
        return candidate

    def test_candidate_capability_probe_has_no_installation_side_effects(self):
        result = subprocess.run(
            ['/bin/sh', str(ROOT / 'install.sh'), '--supports-prepared-candidate'],
            env=self.environment, capture_output=True, text=True, timeout=INSTALL_TIMEOUT_SECONDS,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(self.prefix.exists())
        self.assertFalse(self.calls.exists())
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_prepared_candidate_is_reused_only_by_its_explicit_job(self):
        candidate = self.prepare_candidate()
        original_inode = (candidate / 'bin/cagents').stat().st_ino
        refused = self.install('--prepared-candidate', JOB)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('application windows have not finished closing', refused.stderr)
        self.assertFalse(self.events()[0]['stage_only'], 'final commit still requires closed windows')
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertTrue(candidate.exists())
        self.calls.unlink()
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        result = self.install('--prepared-candidate', JOB)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertEqual((candidate / 'bin/cagents').stat().st_ino, original_inode)
        self.assertEqual(sum(e['event'] == 'daemon-start-fixture' for e in self.events()), 1)
        self.assertFalse(
            (candidate / '.cagents-prepared-candidate-v1.json').exists(),
            'a published candidate is an ordinary installed tree',
        )

    def test_prepared_candidate_rejects_wrong_job_and_tree_tampering_before_source_calls(self):
        candidate = self.prepare_candidate()
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        marker = candidate / '.cagents-prepared-candidate-v1.json'
        original_marker = marker.read_bytes()
        executable = candidate / 'bin/cagents'
        original = executable.read_bytes()
        for mutation in ('job', 'contents', 'permissions', 'extra', 'newline-extra', 'marker-mode', 'archive-marker'):
            with self.subTest(mutation=mutation):
                job = '00000000-0000-4000-8000-000000000002' if mutation == 'job' else JOB
                if mutation == 'contents':
                    executable.write_bytes(original + b'\n# changed\n')
                elif mutation == 'permissions':
                    executable.chmod(0o700)
                elif mutation == 'extra':
                    (candidate / 'unexpected').write_text('extra\n')
                elif mutation == 'newline-extra':
                    (candidate / 'bin\nshare').write_text('extra\n')
                elif mutation == 'marker-mode':
                    marker.chmod(0o644)
                elif mutation == 'archive-marker':
                    marker.write_text(json.dumps({'version': 1, 'job': JOB, 'archive_sha256': '0' * 64},
                                                 separators=(',', ':')) + '\n')
                result = self.install('--prepared-candidate', job)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
                self.assertTrue(candidate.exists(), 'a prepared target must survive failure')
                self.assertEqual([e['event'] for e in self.events()], ['verify', 'pending-inspect'])
                self.calls.unlink()
                executable.write_bytes(original)
                executable.chmod(0o755)
                marker.write_bytes(original_marker)
                marker.chmod(0o600)
                (candidate / 'unexpected').unlink(missing_ok=True)
                (candidate / 'bin\nshare').unlink(missing_ok=True)

    def test_a_prepared_candidate_can_finish_the_update_in_place_of_the_older_updater(self):
        for outcomes, runs, updated in (('updated', 1, True), ('updated-then-killed went-on', 2, True),
                                        ('went-back', 1, False), ('failed', 1, False), ('killed killed', 2, False)):
            with self.subTest(outcomes=outcomes):
                self.environment['FIXTURE_TAKE_OVER'] = outcomes
                self.environment['CAGENTS_UI_UPDATE_GUARD_FD'] = 'fixture-only'
                self.environment['FIXTURE_WINDOWS_PREPARED'] = '1'
                self.installed_cli(guarded=True)
                candidate = self.prefix / 'versions' / VERSION
                result = self.install('--prepare-candidate', JOB)
                failed = outcomes.split()[-1] in ('failed', 'killed')
                self.assertEqual(result.returncode != 0, failed, result.stdout + result.stderr)
                self.assertEqual([(e['event'], e.get('job')) for e in self.events()],
                                 [('verify', None)] + [('take-over', JOB)] * runs)
                self.assertEqual(os.readlink(self.prefix / 'current'),
                                 f'versions/{VERSION}' if updated else 'versions/old')
                for name in ('.cagents-prepared-candidate-v1.json', '.cagents-prepared-manifest-v1'):
                    self.assertEqual((candidate / name).exists(), not updated,
                                     'only a version in use is an ordinary installed tree')
                self.assertTrue((self.prefix / 'versions/old').is_dir(), 'the previous version stays')
                self.calls.unlink()
                shutil.rmtree(self.prefix)

    @contextlib.contextmanager
    def worker_with_launch_fence(self):
        """An update's worker that holds the launch fence, and a tar that notes whether it is held."""
        fence, unpacked = self.directory / 'launch-fence', self.directory / 'fence-while-unpacking'
        self.executable(self.tools / 'tar',
                        f'#!/bin/sh\nif /usr/bin/flock -n -s {fence} true; then echo free; else echo held; fi >> {unpacked}\n'
                        'exec /usr/bin/tar "$@"\n')
        with fence.open('w') as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.environment.update(CAGENTS_UI_UPDATE_GUARD_FD=str(held.fileno()),
                                    FIXTURE_LAUNCH_FENCE=str(fence), FIXTURE_WINDOWS_PREPARED='1',
                                    FIXTURE_PREFIX=str(self.prefix))
            yield held, lambda: set(unpacked.read_text().split())

    def test_messages_are_taken_while_the_new_version_is_unpacked(self):
        self.environment['FIXTURE_TAKE_OVER'] = 'updated'
        self.installed_cli(guarded=True)
        fence, synced = self.directory / 'launch-fence', self.directory / 'synced'
        self.executable(self.tools / 'sync',
                        f'#!/bin/sh\nif /usr/bin/flock -n -s {fence} true; then echo "free $*"; else echo "held $*"; fi >> {synced}\n'
                        'exec /usr/bin/sync "$@"\n')
        with self.worker_with_launch_fence() as (held, while_unpacking):
            result = self.install('--prepare-candidate', JOB, pass_fds=(held.fileno(),))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(while_unpacking(), {'free'})
            versions = self.prefix / 'versions'
            whole, moved = synced.read_text().splitlines()
            self.assertRegex(whole, r'^free -f ')
            self.assertEqual(moved, f'held {versions / VERSION} {versions}')
            self.assertEqual([(e['event'], e.get('versions')) for e in self.events()],
                             [('verify', ['old']), ('take-over', None)],
                             'the fence is held again before the new version is put in place')
            with (self.directory / 'launch-fence').open() as other, self.assertRaises(BlockingIOError):
                fcntl.flock(other, fcntl.LOCK_SH | fcntl.LOCK_NB)

    def test_a_flock_that_cannot_wait_leaves_the_launch_fence_held(self):
        self.executable(self.tools / 'flock', '#!/bin/sh\nexit 64\n')
        self.installed_cli(guarded=True)
        with self.worker_with_launch_fence() as (held, while_unpacking):
            result = self.install('--prepare-candidate', JOB, pass_fds=(held.fileno(),))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(while_unpacking(), {'held'})

    def test_a_version_installed_while_it_is_unpacked_is_left_alone(self):
        self.installed_cli(guarded=True)
        candidate = self.prefix / 'versions' / VERSION
        self.executable(self.tools / 'sync', f'#!/bin/sh\nmkdir -p "{candidate}"\necho theirs > "{candidate}/mark"\n')
        with self.worker_with_launch_fence() as (held, _):
            result = self.install('--prepare-candidate', JOB, pass_fds=(held.fileno(),))
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('was installed in the meantime', result.stderr)
        self.assertEqual((candidate / 'mark').read_text(), 'theirs\n')
        self.assertEqual([path.name for path in self.prefix.iterdir() if path.name.startswith('.staging')], [])

    def test_what_an_earlier_update_left_is_checked_with_the_launch_fence_held(self):
        candidate = self.prepare_candidate()
        (candidate / '.cagents-prepared-manifest-v1').unlink()
        with self.worker_with_launch_fence() as (held, while_unpacking):
            result = self.install('--prepare-candidate', JOB, pass_fds=(held.fileno(),))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(while_unpacking(), {'held'})

    def test_an_older_version_that_runs_is_updated_by_the_new_ones_command(self):
        self.installed_cli(guarded=True, version='9.9.8')
        Path(self.environment['FIXTURE_DAEMON_STATE']).write_text('original\n')
        candidate = self.prefix / 'versions' / VERSION
        for outcome in ('went-back', 'updated'):
            with self.subTest(outcome=outcome):
                self.environment['FIXTURE_UPDATE'] = outcome
                result = self.install()
                events = self.events()
                self.calls.unlink()
                self.assertEqual([e for e in events if e['event'] == 'update'],
                                 [dict(event='update', executable=str(candidate / 'bin/cagents'),
                                       current='versions/9.9.8', staged_beside='9.9.8')],
                                 result.stdout + result.stderr)
                self.assertEqual({e['stage_only'] for e in events if e['event'] == 'verify'}, {True},
                                 'no window closes before the update itself')
                self.assertNotIn('daemon-start-fixture', [e['event'] for e in events])
                self.assertEqual(list(self.downloads.iterdir()), [])
                if outcome == 'updated':
                    self.assertEqual((result.returncode, result.stdout, result.stderr),
                                     (0, f'Installing cagents {VERSION}\nUpdated to cagents {VERSION}\n', ''))
                    self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
                else:
                    self.assertEqual((result.returncode, result.stdout), (3, f'Installing cagents {VERSION}\n'))
                    self.assertIn('so the old one is back', result.stderr)
                    self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/9.9.8')

    def running_older_version(self):
        self.installed_cli(guarded=True, version='9.9.8')
        Path(self.environment['FIXTURE_DAEMON_STATE']).write_text('original\n')
        self.environment['FIXTURE_UPDATE'] = 'updated'

    def test_a_running_version_takes_messages_while_an_installation_unpacks(self):
        self.running_older_version()
        with self.worker_with_launch_fence() as (held, while_unpacking):
            result = self.install('--stage-for-upgrade', pass_fds=(held.fileno(),))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(while_unpacking(), {'free'})
            self.assertEqual([(e['event'], e['versions']) for e in self.events() if e['event'] == 'verify'],
                             [('verify', ['9.9.8'])])
            with (self.directory / 'launch-fence').open() as other, self.assertRaises(BlockingIOError):
                fcntl.flock(other, fcntl.LOCK_SH | fcntl.LOCK_NB)

    def test_the_version_that_was_installed_by_its_own_command_is_left_alone(self):
        self.running_older_version()
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        candidate = self.prefix / 'versions' / VERSION
        (candidate / '.cagents-local-candidate-v1').unlink()
        self.assertTrue((candidate / '.cagents-local-stage-archive-v1').exists())
        self.calls.unlink()
        again = self.install()
        self.assertEqual((again.returncode, again.stderr),
                         (1, f'cagents-install: cagents {VERSION} is already installed at {self.prefix}\n'))
        self.assertFalse(self.calls.exists(), 'no window closes for it')

    def test_an_installation_leaves_an_update_that_runs_alone(self):
        self.running_older_version()
        (self.prefix / '.update').mkdir(mode=0o700)
        with (self.prefix / '.update/lock').open('w') as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.install()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn('cagents is already being updated', result.stderr)
            self.assertNotIn('verify', [e['event'] for e in self.events()])
            self.assertFalse((self.prefix / 'versions' / VERSION).exists())
        result = self.install()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('update', [e['event'] for e in self.events()])

    def test_an_installation_that_is_cancelled_as_it_finishes_updates_nothing(self):
        self.running_older_version()
        self.environment['FIXTURE_CANCELLED_AS_IT_FINISHES'] = '1'
        result = self.install()
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertTrue((self.prefix / 'versions' / VERSION / '.cagents-local-candidate-v1').exists())
        self.assertNotIn('update', [e['event'] for e in self.events()])
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/9.9.8')

    def test_only_an_older_version_that_runs_is_updated_by_the_new_ones_command(self):
        running = Path(self.environment['FIXTURE_DAEMON_STATE'])
        for installed, runs, command in (('9.9.8', False, 'updated'), ('9.9.10', True, 'updated'),
                                         ('9.9.9+local.1', True, 'updated'), ('9.9.8', True, '')):
            with self.subTest(installed=installed, runs=runs, command=command):
                self.environment['FIXTURE_UPDATE'] = command
                self.installed_cli(guarded=True, version=installed)
                if runs:
                    running.write_text('original\n')
                self.install()
                events = self.events()
                self.assertNotIn('update', [e['event'] for e in events])
                self.assertEqual([e['stage_only'] for e in events if e['event'] == 'verify'], [False],
                                 'an ordinary installation')
                self.calls.unlink()
                running.unlink(missing_ok=True)
                shutil.rmtree(self.prefix)

    def test_unmarked_existing_candidate_cannot_be_claimed_by_an_ordinary_install(self):
        candidate = self.prepare_candidate()
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        (candidate / '.cagents-prepared-candidate-v1.json').unlink()
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('already installed', result.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertTrue(candidate.exists())
        unmarked = self.install('--prepare-candidate', JOB)
        self.assertNotEqual(unmarked.returncode, 0)
        self.assertIn('does not match this private job', unmarked.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertTrue(candidate.exists(), 'an unmarked existing tree is never claimed or deleted')

    def test_candidate_preparation_requires_the_worker_guard_before_installation(self):
        result = self.install('--prepare-candidate', JOB)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('requires the worker application update fence', result.stderr)
        self.assertFalse(self.prefix.exists())
        self.assertFalse(self.calls.exists())

    def test_candidate_preparation_keeps_a_serving_source_and_prepared_windows_untouched(self):
        self.prepare_candidate(serving=True)

    def test_candidate_publication_flush_failure_does_not_prepare_or_stop_the_source(self):
        self.installed_cli(guarded=True)
        self.environment.update(CAGENTS_UI_UPDATE_GUARD_FD='fixture-only',
                                FIXTURE_WINDOWS_PREPARED='1', FIXTURE_SYNC_FAIL='1')
        state = Path(self.environment['FIXTURE_DAEMON_STATE'])
        state.write_text('original remains available\n')
        result = self.install('--prepare-candidate', JOB)
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('could not durably publish', result.stderr)
        self.assertEqual(state.read_text(), 'original remains available\n')
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertFalse((self.prefix / 'versions' / VERSION).exists())
        self.assertEqual([e['event'] for e in self.events()], ['verify'])

    def test_cancelled_preparation_can_be_adopted_by_a_new_guarded_job_for_the_same_release(self):
        candidate = self.prepare_candidate()
        original_inode = (candidate / 'bin/cagents').stat().st_ino
        next_job = '00000000-0000-4000-8000-000000000002'
        retried = self.install('--prepare-candidate', next_job)
        self.assertEqual(retried.returncode, 0, retried.stdout + retried.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertEqual((candidate / 'bin/cagents').stat().st_ino, original_inode)
        self.assertEqual([e['event'] for e in self.events()], ['verify'])
        self.assertTrue(self.events()[0]['stage_only'])
        self.assertEqual(json.loads((candidate / '.cagents-prepared-candidate-v1.json').read_text())['job'], next_job)
        self.calls.unlink()
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        refused = self.install('--prepared-candidate', JOB)
        self.assertNotEqual(refused.returncode, 0, 'the previous job cannot claim the rebound marker')
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.calls.unlink()
        finished = self.install('--prepared-candidate', next_job)
        self.assertEqual(finished.returncode, 0, finished.stdout + finished.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertEqual((candidate / 'bin/cagents').stat().st_ino, original_inode)

    def test_prepared_candidate_commits_via_manifest_without_reextracting_tarball(self):
        candidate = self.prepare_candidate()
        self.assertTrue((candidate / '.cagents-prepared-manifest-v1').is_file())
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        tar_wrapper = self.tools / 'tar'
        self.executable(tar_wrapper, '#!/bin/sh\nprintf "unexpected tar call: %s\\n" "$*" >&2\nexit 99\n')
        try:
            finished = self.install('--prepared-candidate', JOB)
        finally:
            tar_wrapper.unlink(missing_ok=True)
        self.assertEqual(finished.returncode, 0, finished.stdout + finished.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertFalse((candidate / '.cagents-prepared-candidate-v1.json').exists())
        self.assertFalse((candidate / '.cagents-prepared-manifest-v1').exists())

    def test_the_release_settles_an_interrupted_update_before_the_installed_coordinator_starts(self):
        self.installed_cli(guarded=True)
        self.environment['FIXTURE_INTERRUPTED_UPDATE'] = 'set-aside'
        result = self.install()
        self.assert_installed(result, 'installed')
        self.assertNotIn('stays set aside', result.stderr)
        events = self.events()
        self.assertEqual([e['event'] for e in events][:2], ['settle', 'inspect'])
        # Not the installed one, which can predate the command.
        self.assertEqual(events[0]['executable'], 'cagents-install-coordinator')
        self.assertEqual(events[0]['prefix'], str(self.prefix))
        self.assertEqual(events[0]['answers'], [])
        self.assertEqual(sum(e['event'] == 'settle' for e in events), 1)

    def test_a_failed_installation_with_nothing_set_aside_does_not_claim_otherwise(self):
        self.installed_cli(guarded=True)
        self.environment.update(FIXTURE_INTERRUPTED_UPDATE='nothing', FIXTURE_STORED_SCHEMA_FAILS='1')
        result = self.install('--restart-daemon')
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn('stays set aside', result.stderr)

    def test_an_interrupted_update_that_stays_ends_the_installation_unchanged(self):
        self.installed_cli(guarded=True)
        self.environment['FIXTURE_INTERRUPTED_UPDATE'] = 'refused'
        result = self.install()
        self.assertEqual(result.returncode, 1)
        self.assertIn('cagents: Nothing was changed.\n', result.stderr)
        self.assertEqual([e['event'] for e in self.events()], ['settle'])
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertFalse((self.prefix / 'versions' / VERSION).exists())
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_the_options_answer_yes_to_an_interrupted_update(self):
        self.installed_cli(guarded=True)
        self.environment['FIXTURE_INTERRUPTED_UPDATE'] = 'refused'
        for options in (['--set-aside-interrupted-update'],
                        ['--set-aside-interrupted-update', '--ignore-running-agents']):
            with self.subTest(options=options):
                self.install(*options)
                self.assertEqual(self.events()[0]['answers'], ['--yes', *options[1:]])
                self.calls.unlink()
        # It answers another question than the one that is asked.
        result = self.install('--ignore-running-agents')
        self.assertIn('requires --set-aside-interrupted-update', result.stderr)
        self.assertFalse(self.calls.exists())

    def test_a_failed_installation_says_that_the_interrupted_update_stays_set_aside(self):
        self.installed_cli(guarded=True)
        self.environment.update(FIXTURE_INTERRUPTED_UPDATE='set-aside', FIXTURE_STORED_SCHEMA_FAILS='1')
        result = self.install('--restart-daemon')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('stays set aside; your chats are kept', result.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')

    def test_an_application_updater_and_staging_never_settle_an_interrupted_update(self):
        self.installed_cli(guarded=True)
        self.environment['FIXTURE_INTERRUPTED_UPDATE'] = 'refused'
        result = self.install('--stage-only')
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.environment['CAGENTS_UI_UPDATE_GUARD_FD'] = 'fixture-only'
        self.install()
        self.assertNotIn('settle', [e['event'] for e in self.events()])
        del self.environment['CAGENTS_UI_UPDATE_GUARD_FD']
        result = self.install('--stage-only', '--set-aside-interrupted-update')
        self.assertIn('cannot be combined with staging or removal', result.stderr)

    def refused_stage(self):
        """Stage beside a stopped service whose Ready checkpoint fails the final check."""
        self.installed_cli(guarded=True)
        self.environment['FIXTURE_CHECKPOINT_BEFORE'] = 'a' * 64
        refused = self.install('--stage-only')
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertIn('the installation did not prove', refused.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        candidate = self.prefix / 'versions' / VERSION
        routing = candidate / '.deferred-owner.json'
        self.assertTrue(routing.is_file())
        self.assertTrue((candidate / '.cagents-retained-candidate-v1.json').is_file())
        del self.environment['FIXTURE_CHECKPOINT_BEFORE']
        return candidate, routing, (candidate / 'bin/cagents').stat()

    def test_an_installation_takes_over_the_tree_of_a_refused_stage(self):
        candidate, routing, original = self.refused_stage()
        installed = self.install()
        self.assertEqual(installed.returncode, 0, installed.stdout + installed.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertTrue(os.path.samestat(original, (candidate / 'bin/cagents').stat()))
        self.assertFalse(routing.exists(), 'the selected version must not route to the owner of the refused stage')
        self.assertFalse((candidate / '.cagents-retained-candidate-v1.json').exists())

    def test_staging_again_records_its_own_owner_over_a_refused_stage(self):
        candidate, routing, original = self.refused_stage()
        routing.write_text('{"version":1,"owner_version":"9.9.7"}\n')
        staged = self.install('--stage-only')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertTrue(os.path.samestat(original, (candidate / 'bin/cagents').stat()))
        self.assertEqual(json.loads(routing.read_text()), {'version': 1, 'owner_version': None})

    def test_an_application_update_prepares_the_tree_of_a_refused_stage(self):
        candidate, routing, original = self.refused_stage()
        self.environment.update(CAGENTS_UI_UPDATE_GUARD_FD='fixture-only', FIXTURE_WINDOWS_PREPARED='1')
        prepared = self.install('--prepare-candidate', JOB)
        self.assertEqual(prepared.returncode, 0, prepared.stdout + prepared.stderr)
        self.assertFalse(routing.exists())
        self.assertTrue((candidate / '.cagents-prepared-candidate-v1.json').is_file())
        self.assertTrue(os.path.samestat(original, (candidate / 'bin/cagents').stat()))
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')

    def test_a_refused_stage_is_not_taken_over_when_selected_or_changed(self):
        candidate, routing, _ = self.refused_stage()
        recorded = routing.read_bytes()

        def assert_refused():
            for options in ((), ('--stage-only',)):
                refused = self.install(*options)
                self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
                self.assertIn('the prepared candidate contains unexpected entries', refused.stderr)
                self.assertEqual(routing.read_bytes(), recorded)

        extra = candidate / 'unexpected'
        extra.write_text('keep this file\n')
        assert_refused()
        self.assertEqual(extra.read_text(), 'keep this file\n')
        extra.unlink()

        current = self.prefix / 'current'
        current.unlink()
        current.symlink_to(f'versions/{VERSION}')
        assert_refused()

    def killed_stage(self):
        """Stop a stage dead, as a power loss does, once it has recorded its owner."""
        self.environment['FIXTURE_INTERRUPT_AFTER_ROUTING'] = '1'
        killed = self.install('--stage-only')
        self.assertNotEqual(killed.returncode, 0, killed.stdout + killed.stderr)
        del self.environment['FIXTURE_INTERRUPT_AFTER_ROUTING']
        candidate = self.prefix / 'versions' / VERSION
        self.assertTrue((candidate / '.deferred-owner.json').is_file())
        return candidate

    def assert_took_over(self, candidate, original, result):
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertTrue(os.path.samestat(original, (candidate / 'bin/cagents').stat()))
        self.assertEqual([path.name for path in candidate.glob('.cagents-*')], [])

    def test_an_installation_takes_over_a_stage_cut_short_after_its_record(self):
        self.installed_cli(guarded=True)
        candidate = self.killed_stage()
        self.assertEqual(Path(self.environment['FIXTURE_SYNC_CALL']).read_text().split(' ', 1)[0], '-f')
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        original = (candidate / 'bin/cagents').stat()
        self.assert_took_over(candidate, original, self.install())
        self.assertFalse((candidate / '.deferred-owner.json').exists())
        again = self.install()
        self.assertNotEqual(again.returncode, 0)
        self.assertIn(f'version {VERSION} is already installed', again.stderr)

    def test_a_stage_cut_short_after_its_record_can_be_staged_again(self):
        self.installed_cli(guarded=True)
        candidate = self.killed_stage()
        original = (candidate / 'bin/cagents').stat()
        self.assert_took_over(candidate, original, self.install('--stage-only'))
        self.assertTrue((candidate / '.deferred-owner.json').is_file())

    def test_a_stage_cut_short_over_a_prepared_update_is_taken_over(self):
        candidate = self.prepare_candidate()
        original = (candidate / 'bin/cagents').stat()
        self.killed_stage()
        self.assertTrue((candidate / '.cagents-prepared-candidate-v1.json').is_file())
        self.assertFalse((candidate / '.cagents-retained-candidate-v1.json').exists())
        self.environment.pop('FIXTURE_WINDOWS_PREPARED')
        self.assert_took_over(candidate, original, self.install())
        self.assertFalse((candidate / '.deferred-owner.json').exists())

    def assert_takes_over_without_a_selected_version(self, target):
        self.installed_cli(guarded=True)
        candidate = self.killed_stage()
        original = (candidate / 'bin/cagents').stat()
        current = self.prefix / 'current'
        current.unlink()
        if target:
            current.symlink_to(target)
        self.assert_took_over(candidate, original, self.install())
        self.assertFalse((candidate / '.deferred-owner.json').exists())

    def test_a_stage_cut_short_is_taken_over_when_nothing_is_selected(self):
        self.assert_takes_over_without_a_selected_version(None)

    def test_a_stage_cut_short_is_taken_over_when_the_selected_version_is_gone(self):
        self.assert_takes_over_without_a_selected_version('versions/gone')

    def test_a_stage_cut_short_once_selected_keeps_its_record(self):
        self.installed_cli(guarded=True)
        move = self.tools / 'mv'
        self.executable(move, '''#!/bin/sh
/usr/bin/mv "$@" || exit
for destination do :; done
case $destination in
    */current) kill -KILL $(ps -o ppid= -p "$PPID") "$PPID" ;;
esac
''')
        killed = self.install('--stage-only')
        self.assertNotEqual(killed.returncode, 0, killed.stdout + killed.stderr)
        move.unlink()
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        routing = self.prefix / 'versions' / VERSION / '.deferred-owner.json'
        recorded = routing.read_bytes()
        for options in ((), ('--stage-only',)):
            refused = self.install(*options)
            self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
            self.assertIn('the prepared candidate contains unexpected entries', refused.stderr)
            self.assertEqual(routing.read_bytes(), recorded)

    def assert_stage_needs_the_disk(self):
        failed = self.install('--stage-only')
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertIn('could not durably prepare the staged update', failed.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assertEqual([path.name for path in (self.prefix / 'versions').iterdir()], ['old'])
        self.assertEqual(list(self.prefix.glob('.staging.*')), [])
        self.assertNotIn('census-capture', [event['event'] for event in self.events()])

    def assert_stages(self):
        staged = self.install('--stage-only')
        self.assertEqual(staged.returncode, 0, staged.stdout + staged.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), f'versions/{VERSION}')
        self.assertTrue((self.prefix / 'versions' / VERSION / '.deferred-owner.json').is_file())

    def test_a_stage_that_cannot_reach_the_disk_publishes_nothing(self):
        self.installed_cli(guarded=True)
        self.environment['FIXTURE_SYNC_FAIL'] = '1'
        self.assert_stage_needs_the_disk()
        del self.environment['FIXTURE_SYNC_FAIL']
        self.assert_stages()

    def test_a_stage_without_sync_publishes_nothing(self):
        self.installed_cli(guarded=True)
        # Every other program stays, so only sync is missing.
        programs = self.directory / 'programs'
        programs.mkdir()
        for directory in os.defpath.split(os.pathsep):
            for program in Path(directory or '.').iterdir():
                link = programs / program.name
                if program.name != 'sync' and not link.is_symlink():
                    link.symlink_to(program)
        path = self.environment['PATH']
        self.environment['PATH'] = f'{self.tools}{os.pathsep}{programs}'
        sync = self.tools / 'sync'
        saved = sync.rename(self.directory / 'saved-sync')
        self.assertIsNone(shutil.which('sync', path=self.environment['PATH']))
        self.assert_stage_needs_the_disk()
        saved.rename(sync)
        self.environment['PATH'] = path
        self.assert_stages()

    def test_staging_from_another_archive_leaves_a_refused_stage_as_it_was(self):
        candidate, routing, _ = self.refused_stage()
        # The same files, packed again: only the archive's hash differs.
        item = self.payload / 'bin/cagents'
        os.utime(item, (item.stat().st_atime, item.stat().st_mtime + 5))
        self.package()

        def tree():
            return {str(path.relative_to(candidate)): (
                        path.lstat().st_ino, path.lstat().st_mode, path.lstat().st_mtime_ns,
                        path.read_bytes() if path.is_file() else None)
                    for path in candidate.rglob('*')}

        before = tree()
        self.assertIn(routing.name, before)
        refused = self.install('--stage-only')
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertIn('the retained candidate archive differs; the existing tree was preserved', refused.stderr)
        self.assertEqual(tree(), before)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')

    def test_a_release_without_the_command_installs_unless_told_to_set_an_update_aside(self):
        self.installed_cli(guarded=True)
        result = self.install('--set-aside-interrupted-update')
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('this release cannot set an interrupted update aside', result.stderr)
        self.assertEqual(os.readlink(self.prefix / 'current'), 'versions/old')
        self.assert_installed(self.install(), 'installed')

    def test_an_ordinary_install_syncs_versions_and_prefix_around_selecting_current(self):
        self.installed_cli(guarded=True)
        sync_log = self.directory / 'sync-log'
        self.executable(
            self.tools / 'sync',
            f'#!/bin/sh\nprintf "%s\\n" "$*" >> "{sync_log}"\nexec /usr/bin/sync "$@"\n',
        )
        self.assert_installed(self.install(), 'installed')
        lines = sync_log.read_text().splitlines()
        self.assertIn(f'-f {self.prefix / "versions"}', lines)
        self.assertIn(str(self.prefix), lines)
        self.assertLess(
            lines.index(f'-f {self.prefix / "versions"}'),
            lines.index(str(self.prefix)),
        )

    def test_stale_local_stage_candidate_is_reclaimed_when_unused_and_not_current(self):
        self.installed_cli(guarded=True)
        stale = self.prefix / 'versions' / VERSION
        # Seed a leftover private local stage directory (exact desktop bricking scenario)
        # while current still points to versions/old and no process uses versions/VERSION.
        self.environment['CAGENTS_UI_UPDATE_GUARD_FD'] = 'fixture-only'
        self.environment['FIXTURE_WINDOWS_PREPARED'] = '1'
        result = self.install('--prepare-candidate', JOB)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        (stale / '.cagents-prepared-candidate-v1.json').unlink()
        (stale / '.cagents-prepared-manifest-v1').unlink()
        self.write(stale / '.cagents-local-candidate-v1', 'old\n')
        (stale / '.cagents-local-candidate-v1').chmod(0o600)
        self.write(stale / '.cagents-local-stage-archive-v1', '0' * 64 + '\n')
        (stale / '.cagents-local-stage-archive-v1').chmod(0o600)
        self.calls.unlink()

        # Re-preparing for a new release job cleanly reclaims and re-stages the stale dir.
        next_job = '00000000-0000-4000-8000-000000000002'
        reclaimed = self.install('--prepare-candidate', next_job)
        self.assertEqual(reclaimed.returncode, 0, reclaimed.stdout + reclaimed.stderr)
        self.assertFalse((stale / '.cagents-local-candidate-v1').exists())
        self.assertFalse((stale / '.cagents-local-stage-archive-v1').exists())
        self.assertEqual(
            json.loads((stale / '.cagents-prepared-candidate-v1.json').read_text())['job'],
            next_job,
        )
        self.assertTrue((stale / '.cagents-prepared-manifest-v1').is_file())
        self.calls.unlink()

        # Unexpected files inside a stale dir still refuse reclamation (fail closed).
        (stale / '.cagents-prepared-candidate-v1.json').unlink()
        (stale / '.cagents-prepared-manifest-v1').unlink()
        self.write(stale / '.cagents-local-candidate-v1', 'old\n')
        (stale / '.cagents-local-candidate-v1').chmod(0o600)
        self.write(stale / 'unexpected-user-file', 'keep\n')
        refused = self.install('--prepare-candidate', next_job)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn('the private stage requires the local installer', refused.stderr)
        self.assertTrue((stale / 'unexpected-user-file').is_file())
        (stale / 'unexpected-user-file').unlink()

        # If current points to versions/VERSION, never reclaim it.
        (self.prefix / 'current').unlink()
        (self.prefix / 'current').symlink_to(f'versions/{VERSION}')
        refused_current = self.install('--prepare-candidate', next_job)
        self.assertNotEqual(refused_current.returncode, 0)
        self.assertTrue(stale.is_dir())

    # Uninstall --------------------------------------------------------------
    # Both entry points run here: the packaged helper from the installation it
    # removes, as the documentation tells people to run it, and install.sh.
    UNINSTALLERS = ("packaged helper", "install.sh")
    # The status producer's reply for a daemon process that holds the runtime
    # lock without serving yet, or any longer, in both envelope key orders.
    TRANSITIONING_STATUS = (
        '{"command":"daemon.status","data":{"cli_version":"9.9.9","daemon_present":true,'
        '"daemon_version":null,"inherited_lease":false,"instance":"production","running":false,'
        '"socket":"/run/user/1000/cagents/cagentsd.sock"},"ok":true}',
        '{"ok":true,"command":"daemon.status","data":{"instance":"production","running":false,'
        '"daemon_present":true,"socket":"/run/user/1000/cagents/cagentsd.sock","daemon_version":null}}',
    )

    def uninstall_command(self, uninstaller, *options, prefix=None):
        prefix = prefix or self.prefix
        if uninstaller == "packaged helper":
            command = ["/bin/sh", str(self.prefix / "current/bin/cagents-uninstall"), "--prefix", str(prefix)]
        else:
            command = ["/bin/sh", str(ROOT / "install.sh"), "--prefix", str(prefix),
                       *(() if "--purge" in options else ("--uninstall",))]
        return [*command, *options]

    def uninstall(self, uninstaller, *options, environment=None, prefix=None):
        # A typical login umask, which would expose files the uninstaller creates.
        return subprocess.run(self.uninstall_command(uninstaller, *options, prefix=prefix),
                              env=environment or self.environment, cwd=self.directory,
                              capture_output=True, text=True, timeout=INSTALL_TIMEOUT_SECONDS, umask=0o022)

    def install_serving(self):
        self.assert_installed(self.install(), 'candidate')
        self.assertTrue(Path(self.environment["FIXTURE_DAEMON_STATE"]).exists())
        self.calls.unlink()

    def record_update(self):
        """Leave the updater state an in-app update job leaves in its prefix."""
        state = self.prefix / ".update"
        state.mkdir(mode=0o700, exist_ok=True)
        for name, text in (("lock", ""), ("status.json", '{"phase":"Succeeded"}\n'), (f"{JOB}.log", "updated\n")):
            (state / name).write_text(text)
            (state / name).chmod(0o600)
        return state

    def assert_still_installed(self):
        self.assertEqual(os.readlink(self.prefix / "current"), f"versions/{VERSION}")
        self.assertTrue((self.prefix / "current/bin/cagents").is_file())
        self.assertTrue((self.prefix / ".cagents-install-root").is_file())
        self.assertTrue(self.managed_link("bin/cagents").is_symlink())

    def test_uninstall_entry_points_share_one_removal_procedure(self):
        def shared(path):
            text = path.read_text()
            begin, end = "# BEGIN shared uninstall\n", "# END shared uninstall\n"
            self.assertEqual((text.count(begin), text.count(end)), (1, 1), path)
            return text[text.index(begin):text.index(end) + len(end)]
        self.assertEqual(shared(ROOT / "install.sh"), shared(ROOT / "packaging/cagents-uninstall"))

    def test_uninstall_keeps_an_installation_whose_daemon_is_starting_or_draining(self):
        self.install_serving()
        for uninstaller in self.UNINSTALLERS:
            for reply in self.TRANSITIONING_STATUS:
                with self.subTest(uninstaller=uninstaller, reply=reply):
                    result = self.uninstall(uninstaller, environment=dict(self.environment, FIXTURE_STATUS_REPLY=reply))
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn("the background service is starting or stopping; retry once it has settled", result.stderr)
                    self.assert_still_installed()
                    self.assertNotIn("daemon-stop", [e["event"] for e in self.events()])

    def move_entries(self):
        """Leave what the background service keeps beside the versions."""
        entries = self.prefix / "entries"
        entries.mkdir(exist_ok=True)
        moved = {}
        for member in ("share/applications/dev.cagents.Cagents.desktop",
                       "share/autostart/dev.cagents.Cagents.Daemon.desktop",
                       "share/applications/io.github.cagents.ceditor.desktop"):
            link = self.managed_link(member)
            if not link.is_symlink():
                continue
            entry = entries / link.name
            self.write(entry, "[Desktop Entry]\n")
            link.unlink()
            link.symlink_to(entry)
            moved[link] = str(entry)
        self.assertGreaterEqual(len(moved), 2)
        return moved

    def test_an_update_leaves_the_entries_where_the_service_keeps_them(self):
        self.assert_installed(self.install(), 'candidate')
        moved = self.move_entries()
        shutil.rmtree(self.prefix / "versions" / VERSION)
        (self.prefix / "current").unlink()
        self.calls.unlink()
        self.assert_installed(self.install(), 'candidate')
        for link, entry in moved.items():
            self.assertEqual(os.readlink(link), entry)

    def test_uninstall_removes_what_the_service_keeps_beside_the_versions(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                moved = self.move_entries()
                for link in ("previous", "next"):
                    (self.prefix / link).symlink_to(f"versions/{VERSION}")
                (self.prefix / "incoming/trash").mkdir(parents=True)
                for name in ("start", "state.json", ".stage.lock", ".state.json.new"):
                    (self.prefix / name).write_text("")
                result = self.uninstall(uninstaller)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(self.prefix.exists(), result.stderr)
                for link in moved:
                    self.assertFalse(link.is_symlink(), link)
                self.calls.unlink()

    def test_uninstall_leaves_a_folder_that_only_has_a_name_of_the_services_files(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                for name in ("next", ".next.new"):
                    (self.prefix / name).mkdir()
                (self.prefix / ".mine.new").write_text("")
                result = self.uninstall(uninstaller)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse((self.prefix / "versions").exists(), result.stderr)
                self.assertEqual({path.name for path in self.prefix.iterdir()},
                                 {".cagents-install-root", "next", ".next.new", ".mine.new"})
                shutil.rmtree(self.prefix)
                self.calls.unlink()

    def test_uninstall_removes_a_version_cagents_prepared_itself(self):
        state = Path(self.environment["XDG_DATA_HOME"]) / "cagents"
        for uninstaller in self.UNINSTALLERS:
            for options in ((), ("--purge",)):
                with self.subTest(uninstaller=uninstaller, options=options):
                    self.install_serving()
                    self.write(state / "workspace", "chats\n")
                    self.select(current=self.prepared_by_the_service("9.9.10"),
                                previous=self.prepared_by_the_service("9.9.8"))
                    result = self.uninstall(uninstaller, *options)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertFalse(self.prefix.exists(), result.stderr)
                    self.assertFalse(self.managed_link("bin/cagents").is_symlink())
                    self.assertEqual(state.exists(), not options)
                    self.calls.unlink()

    def test_uninstall_after_an_update_lets_the_same_prefix_be_reinstalled(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                self.record_update()
                result = self.uninstall(uninstaller)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual([e["event"] for e in self.events()].count("daemon-stop"), 1)
                self.assertFalse(self.prefix.exists(), result.stderr)
                self.assertFalse(self.managed_link("bin/cagents").is_symlink())
                self.calls.unlink()
        self.assert_installed(self.install(), 'candidate')

    def test_uninstall_refuses_while_an_update_holds_the_updater_lock(self):
        self.install_serving()
        state = self.record_update()
        with (state / "lock").open("r+") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            for uninstaller in self.UNINSTALLERS:
                with self.subTest(uninstaller=uninstaller):
                    result = self.uninstall(uninstaller)
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn("an application update is in progress", result.stderr)
                    self.assert_still_installed()
                    self.assertEqual(sorted(p.name for p in state.iterdir()), sorted(["lock", "status.json", f"{JOB}.log"]))
                    # The daemon is checked only after the update is excluded.
                    self.assertFalse(self.calls.exists())

    def test_an_update_cannot_start_while_an_installation_without_updater_state_is_removed(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                self.assertFalse((self.prefix / ".update").exists())
                result = self.uninstall(uninstaller, environment=dict(
                    self.environment, FIXTURE_UPDATE_DURING_STOP=str(self.prefix)))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                events = [e["event"] for e in self.events()]
                self.assertIn("update-busy", events)
                self.assertNotIn("update-started", events)
                self.assertFalse(self.prefix.exists(), result.stderr)
                self.calls.unlink()

    def test_a_refused_uninstall_leaves_updater_state_the_updater_accepts(self):
        self.install_serving()
        self.environment["FIXTURE_STATUS_REPLY"] = self.TRANSITIONING_STATUS[0]
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                result = self.uninstall(uninstaller)
                self.assertNotEqual(result.returncode, 0)
                # update.rs refuses state that others can read or write.
                self.assertEqual((self.prefix / ".update").stat().st_mode & 0o777, 0o700)
                self.assertEqual((self.prefix / ".update/lock").stat().st_mode & 0o777, 0o600)
                self.assert_still_installed()

    BOOT_UNIT = "dev.cagents.Cagents.Daemon.service"
    BOOT_UNIT_HEADER = "# Installed by `cagents daemon boot enable`; `cagents daemon boot disable` removes it.\n"

    def boot_unit(self, header):
        units = self.home / "config/systemd/user"
        self.write(units / self.BOOT_UNIT, header + "[Service]\nType=oneshot\n"
                   "ExecStart=/bin/true\n[Install]\nWantedBy=default.target\n")
        (units / "default.target.wants").mkdir(exist_ok=True)
        wants = units / "default.target.wants" / self.BOOT_UNIT
        wants.symlink_to(units / self.BOOT_UNIT)
        return units / self.BOOT_UNIT, wants

    @staticmethod
    def bus_string_array(*paths):
        # Match busctl's terse output, including quoting and octal C escapes.
        def escape(path):
            return '"' + ''.join(
                "\\" + chr(byte) if byte in b'"\'\\' else
                chr(byte) if 32 <= byte < 127 else f"\\{byte:03o}"
                for byte in os.fsencode(path)
            ) + '"'
        return " ".join(("as", str(len(paths)), *(escape(path) for path in paths)))

    def test_uninstall_removes_an_owned_enablement_from_the_managers_config_root(self):
        systemctl = shutil.which("systemctl", path=os.defpath)
        if not systemctl:
            self.skipTest("offline systemctl enable requires systemd")
        manager_config = self.directory / "manager's \"config\" \\ with café\n"
        extra_root = self.directory / "foreign config/systemd/user"
        foreign = extra_root / self.BOOT_UNIT
        self.write(foreign, "# Foreign\n")
        foreign_link = extra_root / "default.target.wants" / self.BOOT_UNIT
        foreign_link.parent.mkdir()
        foreign_link.symlink_to(foreign)
        manager_root = manager_config / "systemd/user"
        manager_link = manager_root / "default.target.wants" / self.BOOT_UNIT
        runtime_fd = os.open(self.runtime, os.O_DIRECTORY)
        try:
            with socket.socket(socket.AF_UNIX) as bus:
                bus.bind(f"/proc/self/fd/{runtime_fd}/bus")
        finally:
            os.close(runtime_fd)
        for uninstaller in self.UNINSTALLERS:
            for discovery in ("unit paths", "reported links", "legacy environment"):
                with self.subTest(uninstaller=uninstaller, discovery=discovery):
                    self.install_serving()
                    unit, local_link = self.boot_unit(self.BOOT_UNIT_HEADER)
                    local_link.unlink()
                    unit_path = str(unit.parent) + (":" if discovery == "unit paths" else "")
                    enabled = subprocess.run(
                        [systemctl, "--user", "--no-reload", "enable", self.BOOT_UNIT],
                        env=dict(self.environment, SYSTEMD_OFFLINE="1", SYSTEMD_UNIT_PATH=unit_path,
                                 XDG_CONFIG_HOME=str(manager_config)),
                        capture_output=True, text=True, timeout=INSTALL_TIMEOUT_SECONDS,
                    )
                    self.assertEqual(enabled.returncode, 0, enabled.stderr)
                    self.assertEqual(manager_link.resolve(strict=True), unit.resolve(strict=True))
                    paths = [unit.parent, extra_root]
                    if discovery == "unit paths":
                        paths.append(manager_root)
                    result = self.uninstall(uninstaller, environment=dict(
                        self.environment, FIXTURE_SYSTEMD_FRAGMENT=str(unit),
                        DBUS_SESSION_BUS_ADDRESS=("unix:path=/fixture/session-bus"
                                                  if discovery == "legacy environment"
                                                  else "unix:path=/stale/session-bus"),
                        FIXTURE_BUS_RUNTIME_UNAVAILABLE=str(int(discovery == "legacy environment")),
                        FIXTURE_SYSTEMD_PATHS=self.bus_string_array(*paths),
                        FIXTURE_SYSTEMD_LINKS=self.bus_string_array(
                            *((manager_link,) if discovery == "reported links" else ())),
                        FIXTURE_SYSTEMD_ENVIRONMENT=self.bus_string_array(
                            *((f"XDG_CONFIG_HOME={manager_config}",)
                              if discovery == "legacy environment" else ())),
                    ))
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertFalse(unit.exists())
                    self.assertFalse(manager_link.is_symlink())
                    self.assertEqual(foreign_link.readlink(), foreign)
                    self.assertTrue(foreign.is_file())
                    self.systemctl_calls.unlink()
                    self.calls.unlink()

    def test_uninstall_disables_and_removes_the_boot_unit_cagents_installed(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                unit, wants = self.boot_unit(self.BOOT_UNIT_HEADER)
                result = self.uninstall(uninstaller, environment=dict(
                    self.environment, FIXTURE_SYSTEMD_FRAGMENT=str(unit)))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(unit.exists())
                self.assertFalse(wants.is_symlink())
                self.assertEqual(self.systemctl_calls.read_text().splitlines(),
                                 [f"--user show --property=FragmentPath --value {self.BOOT_UNIT}",
                                  "--user daemon-reload"])
                self.systemctl_calls.unlink()
                self.calls.unlink()

    def test_uninstall_keeps_a_managers_unit_from_a_different_config_root(self):
        foreign = self.directory / "manager config/systemd/user" / self.BOOT_UNIT
        self.write(foreign, "# Foreign\n[Service]\nType=oneshot\n")
        for uninstaller in self.UNINSTALLERS:
            for link_kind in ("owned", "foreign", "trailing newline"):
                with self.subTest(uninstaller=uninstaller, link_kind=link_kind):
                    self.install_serving()
                    unit, wants = self.boot_unit(self.BOOT_UNIT_HEADER)
                    wants.unlink()
                    if link_kind == "owned":
                        target = Path("..") / self.BOOT_UNIT
                    elif link_kind == "trailing newline":
                        target = unit.with_name(unit.name + "\n")
                        self.write(target, "# Other unit\n")
                    else:
                        target = foreign
                    wants.symlink_to(target)
                    result = self.uninstall(uninstaller, environment=dict(
                        self.environment, FIXTURE_SYSTEMD_FRAGMENT=str(foreign)))
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertTrue(foreign.is_file())
                    self.assertFalse(unit.exists())
                    if link_kind == "owned":
                        self.assertFalse(wants.is_symlink())
                    else:
                        self.assertEqual(wants.readlink(), target)
                        wants.unlink()
                    self.assertEqual(self.systemctl_calls.read_text().splitlines(),
                                     [f"--user show --property=FragmentPath --value {self.BOOT_UNIT}"])
                    self.systemctl_calls.unlink()
                    self.calls.unlink()

    def test_uninstall_keeps_a_boot_unit_someone_else_wrote(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                unit, wants = self.boot_unit("# Mine.\n")
                result = self.uninstall(uninstaller)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertTrue(unit.is_file())
                self.assertTrue(wants.is_symlink())
                self.assertFalse(self.systemctl_calls.exists())
                unit.unlink()
                wants.unlink()
                self.calls.unlink()

    def test_uninstall_keeps_the_marker_while_unrecognized_files_remain(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                self.record_update()
                self.write(self.prefix / "notes.txt", "kept\n")
                result = self.uninstall(uninstaller)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"kept {self.prefix} and its installation marker because it also contains:\n"
                              f"{self.prefix / 'notes.txt'}\n", result.stderr)
                self.assertEqual(sorted(p.name for p in self.prefix.iterdir()), [".cagents-install-root", "notes.txt"])
                self.calls.unlink()
        self.assert_installed(self.install(), 'candidate')

    def test_uninstall_refuses_a_symlinked_prefix(self):
        self.install_serving()
        link = self.directory / "linked prefix"
        link.symlink_to(self.prefix)
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                result = self.uninstall(uninstaller, prefix=link)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"refusing to uninstall through symlink {link}", result.stderr)
                self.assert_still_installed()
                self.assertFalse(self.calls.exists())

    def waiting_uninstall(self, uninstaller, state):
        """Start an uninstall that waits on the updater lock this test holds."""
        process = subprocess.Popen(self.uninstall_command(uninstaller), env=self.environment, cwd=self.directory,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(process.kill)
        deadline = time.monotonic() + 5
        # The waiter holds its own descriptor of the lock once it reaches flock.
        while not any(os.path.realpath(f"/proc/{pid}/fd/9") == str(state / "lock")
                      for pid in [process.pid, *self.children(process.pid)]):
            if process.poll() is not None:
                self.fail(f"the uninstall exited before waiting: {process.communicate()}")
            self.assertLess(time.monotonic(), deadline, "the uninstall never waited on the updater lock")
            time.sleep(0.02)
        return process

    @staticmethod
    def children(pid):
        try:
            return [int(child) for child in Path(f"/proc/{pid}/task/{pid}/children").read_text().split()]
        except OSError:
            return []

    def test_an_uninstall_waiting_on_another_finds_the_installation_gone(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                state = self.record_update()
                with (state / "lock").open("r+") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    process = self.waiting_uninstall(uninstaller, state)
                    # The first uninstall removes everything, then exits.
                    shutil.rmtree(self.prefix)
                stdout, stderr = process.communicate(timeout=INSTALL_TIMEOUT_SECONDS)
                self.assertEqual(process.returncode, 0, stdout + stderr)
                self.assertIn(f"no install.sh installation found at {self.prefix}", stderr)
                self.assertNotIn("No such file", stderr)
                self.assertFalse(self.prefix.exists())
                self.calls.unlink(missing_ok=True)

    def test_an_uninstall_whose_updater_state_was_replaced_while_waiting_refuses(self):
        self.install_serving()
        state = self.record_update()
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                with (state / "lock").open("r+") as lock:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    process = self.waiting_uninstall(uninstaller, state)
                    shutil.rmtree(state)
                stdout, stderr = process.communicate(timeout=INSTALL_TIMEOUT_SECONDS)
                self.assertNotEqual(process.returncode, 0, stdout + stderr)
                self.assertIn("the installation changed while waiting for the updater lock; retry", stderr)
                self.assert_still_installed()
                state = self.record_update()

    def test_uninstall_refuses_an_updater_lock_that_is_not_a_regular_file(self):
        self.install_serving()
        state = self.prefix / ".update"
        state.mkdir(mode=0o700)
        os.mkfifo(state / "lock", 0o600)
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                result = self.uninstall(uninstaller)
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"unsafe updater state at {state}", result.stderr)
                self.assert_still_installed()

    def purge_environment(self):
        environment = dict(self.environment, XDG_CACHE_HOME=str(self.home / "custom cache"),
                           XDG_STATE_HOME=str(self.home / "custom state"))
        for variable in ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
            for name in ("cagents", "cagents-development", "unrelated"):
                self.write(Path(environment[variable]) / name / "saved", "private fixture\n")
        return environment

    def test_purge_removes_production_state_under_a_custom_xdg_state_home(self):
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                self.install_serving()
                environment = self.purge_environment()
                result = self.uninstall(uninstaller, "--purge", environment=environment)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(self.prefix.exists())
                for variable in ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"):
                    base = Path(environment[variable])
                    self.assertFalse((base / "cagents").exists(), variable)
                    for name in ("cagents-development", "unrelated"):
                        self.assertEqual((base / name / "saved").read_text(), "private fixture\n")
                self.calls.unlink()

    def test_purge_with_a_relative_xdg_state_home_changes_nothing(self):
        self.install_serving()
        environment = dict(self.purge_environment(), XDG_STATE_HOME="relative state")
        for uninstaller in self.UNINSTALLERS:
            with self.subTest(uninstaller=uninstaller):
                result = self.uninstall(uninstaller, "--purge", environment=environment)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("XDG_STATE_HOME must be an absolute path", result.stderr)
                self.assert_still_installed()
                self.assertEqual((self.home / "data/cagents/saved").read_text(), "private fixture\n")
                self.assertFalse(self.calls.exists())

if __name__ == "__main__":
    unittest.main()
