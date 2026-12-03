#!/usr/bin/python3
"""Inject startup faults only into an exact private rehearsal."""
import sys

sys.dont_write_bytecode = True

import argparse
from contextlib import closing, contextmanager, ExitStack
import hashlib
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import sqlite3
import stat
import tarfile
import tempfile
import threading
import time

from fixture_home import require_fixture_home
from rehearse_update_records import private_evidence, trace_process_identity, trace_text


def private_root(root, version):
    root = Path(root).resolve()
    require_fixture_home('HOME', root)
    require_fixture_home('HOME', root / 'home')
    marker = root / '.rehearse-update'
    if marker.is_symlink() or marker.read_text().strip() != str(root):
        raise ValueError('fault injection requires a matching rehearsal root')
    if version in ('', '.', '..') or '/' in version:
        raise ValueError('fault injection requires a single version name')
    require_fixture_home('XDG_DATA_HOME', root / 'home/.local/share/cagents-install')
    for path in (root / 'logs', root / 'logs/daemon-start-failure.txt', root / 'logs/startup-fault.txt'):
        require_fixture_home('HOME', path)
    return root


def wrap_daemon(root, version, candidate, helper=None):
    root = private_root(root, version)
    require_fixture_home('HOME', candidate)
    daemon = candidate / 'bin/cagentsd'
    if daemon.is_symlink() or not daemon.is_file():
        raise ValueError('fault injection requires a regular candidate daemon')
    original = helper or daemon.with_name('cagentsd-rehearsal-real')
    require_fixture_home('HOME', original)
    marker = candidate / '.cagents-daemon-protocol'
    require_fixture_home('HOME', marker)
    shell_helper = root / 'bin/lib/fixture-home.sh'
    require_fixture_home('HOME', shell_helper)
    if helper:
        if original.is_symlink() or not original.is_file():
            raise ValueError('fault introspection requires the exact private daemon helper')
        delegate = shlex.quote(str(original))
    else:
        if original.exists():
            raise ValueError('candidate already has a startup fault')
        daemon.rename(original)
        delegate = '"${0%/*}/cagentsd-rehearsal-real"'
    shell_helper.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(Path(__file__).resolve().parents[1] / 'tests/fixtures/lib/fixture-home.sh', shell_helper)
    receipt = shlex.quote(str(root / 'logs/daemon-start-failure.txt'))
    daemon.write_text(f'''#!/bin/sh
. {shlex.quote(str(shell_helper))}
require_fixture_home HOME {shlex.quote(str(root))}
export HOME={shlex.quote(str(root / 'home'))}
export XDG_RUNTIME_DIR={shlex.quote(str(root / 'rt'))}
export XDG_DATA_HOME={shlex.quote(str(root / 'home/.local/share'))}
export XDG_CONFIG_HOME={shlex.quote(str(root / 'home/.config'))}
export XDG_CACHE_HOME={shlex.quote(str(root / 'home/.cache'))}
export XDG_STATE_HOME={shlex.quote(str(root / 'home/.local/state'))}
export CLAUDE_CONFIG_DIR={shlex.quote(str(root / 'home/.claude'))}
export CODEX_HOME={shlex.quote(str(root / 'home/.codex'))}
require_fixture_home HOME
require_fixture_home XDG_RUNTIME_DIR
require_fixture_home XDG_DATA_HOME
require_fixture_home XDG_CONFIG_HOME
require_fixture_home XDG_CACHE_HOME
require_fixture_home XDG_STATE_HOME
require_fixture_home CLAUDE_CONFIG_DIR
require_fixture_home CODEX_HOME
require_fixture_home HOME {receipt}
# Informational and authenticated source-inspection entrypoints never serve.
case ${{1-}} in
    --help|--version|--stored-schema)
        if [ "$#" -eq 1 ]; then exec {delegate} "$@"; fi ;;
    --downgrade-store|--inspect-upgrade-source|--capture-update-floor|--retain-update-floor)
        if [ "$#" -eq 2 ]; then exec {delegate} "$@"; fi ;;
esac
printf '%s %s\\n' {shlex.quote(version)} \"$$\" > {receipt} || exit 2
printf '%s\\n' 'forced rehearsal daemon startup failure' >&2
exit 1
''')
    daemon.chmod(0o755)
    if marker.exists():
        protocol, _ = marker.read_text().split()
        marker.write_text(f'{protocol} {hashlib.sha256(daemon.read_bytes()).hexdigest()}\n')
    with original.open('rb') as stream:
        original_hash = hashlib.file_digest(stream,'sha256').hexdigest()
    (root / 'logs/startup-fault.txt').write_text(f'candidate={candidate}\noriginal_sha256={original_hash}\nfault_sha256={hashlib.sha256(daemon.read_bytes()).hexdigest()}\n')


def fail_start(root, version):
    root = private_root(root, version)
    prefix = root / 'home/.local/share/cagents-install'
    candidate = prefix / 'versions' / version
    require_fixture_home('HOME', candidate)
    if candidate.parent != prefix / 'versions' or (prefix / 'current').resolve() != candidate:
        raise ValueError('fault injection requires the staged current candidate')
    wrap_daemon(root, version, candidate)


def failing_archive(root, version, archive_dir):
    root = private_root(root, version)
    archive_dir = Path(archive_dir).resolve()
    name = f'cagents-{version}-x86_64-unknown-linux-gnu.tar.gz'
    source = archive_dir / name
    with source.open('rb') as stream:
        source_hash = hashlib.file_digest(stream, 'sha256').hexdigest()
    expected = [line.split()[0] for line in (archive_dir/'SHA256SUMS').read_text().splitlines()
                if len(line.split()) == 2 and line.split()[1].lstrip('*') == name]
    if expected != [source_hash]:
        raise ValueError('startup fault requires the checksum-verified source archive')
    destination = root / 'startup-fault-archive'
    require_fixture_home('HOME', destination)
    destination.mkdir(mode=0o700)
    with tempfile.TemporaryDirectory(prefix='tree-',dir=destination) as temporary:
        tree = Path(temporary)
        top = f'cagents-{version}'
        with tarfile.open(source,'r:gz') as archive:
            members = archive.getmembers()
            if (len(members)>20000 or sum(member.size for member in members)>2*1024**3
                    or any(Path(member.name).parts[0] != top for member in members)):
                raise ValueError('unexpected or oversized candidate archive')
            archive.extractall(tree,filter='data')
        # The installer intentionally accepts an exact archive layout. Keep
        # real introspection companions in this private fault root, never add
        # an extra executable to the release tree or edit a staged candidate.
        helpers = destination/'introspection-bin'
        helpers.mkdir(mode=0o700)
        for product in ('cagents','cagentsd'):
            companion = tree/top/'bin'/product
            if companion.is_symlink() or not companion.is_file():
                raise ValueError('fault introspection requires regular matched companions')
            shutil.copy2(companion,helpers/product)
        wrap_daemon(root,version,tree/top,helper=helpers/'cagentsd')
        target = destination/name
        with tarfile.open(target,'w:gz') as archive:
            archive.add(tree/top,arcname=top)
    with target.open('rb') as stream:
        target_hash = hashlib.file_digest(stream,'sha256').hexdigest()
    (destination/'SHA256SUMS').write_text(f'{target_hash}  {name}\n')
    with (root/'logs/startup-fault.txt').open('a') as stream:
        stream.write(f'source_archive_sha256={source_hash}\nfault_archive_sha256={target_hash}\narchive={target}\n')
    return destination


class StandbyFault:
    """Pause this staged update's genuine standby without modifying its binaries."""

    _OVERDUE = 'Restoring sessions is taking longer. Saved windows will reopen after terminal startup settles.'
    _PARK_DEADLINE = 90
    _OVERDUE_DEADLINE = 180
    _SQLITE_DEADLINE = 180

    def __init__(self, root, source_version, version, mode):
        if mode not in ('sqlite', 'fence'):
            raise ValueError('standby fault must be sqlite or fence')
        self.root = private_root(root, version)
        private_root(self.root, source_version)
        if source_version == version:
            raise ValueError('standby fault requires distinct source and target versions')
        self.prefix = self.root / 'home/.local/share/cagents-install'
        marker = self.prefix / '.cagents-install-root'
        if marker.is_symlink() or marker.read_text() != 'cagents install root\n':
            raise ValueError('standby fault requires a marked private installation')
        self.source = self.prefix / 'versions' / source_version / 'bin/cagentsd'
        self.candidate = self.prefix / 'versions' / version / 'bin/cagentsd'
        self.version = version
        self.mode = mode
        self.fence = self.root / 'rt/cagents-ui.lock.update'
        self.status = self.prefix / '.update/status.json'
        self.lease = self.root / 'rt/cagents/cagentsd.lock'
        self.database = self.root / 'home/.local/share/cagents/workspace-model.sqlite3'
        self.checkpoint = self.database.parent / 'daemon-upgrade/daemon-upgrade.json'
        self.evidence = {'mode': mode}
        self._error = None
        self._cancel = threading.Event()
        self._locked = threading.Event()
        self._released = threading.Event()
        self._thread = None

    def start(self):
        if self._thread is not None:
            raise RuntimeError('a standby fault can only be started once')
        current = (self.prefix / 'current').resolve(strict=True)
        # A stage-only installer can select the target before the source exits.
        if current not in (self.source.parents[1], self.candidate.parents[1]):
            raise ValueError('standby fault requires the private source or staged target to be selected')
        self._private_file(self.source, executable=True)
        self._private_file(self.candidate, executable=True)
        source = self._json(self.lease)
        if (not source or not isinstance(source.get('pid'), int) or source['pid'] <= 1
                or not isinstance(source.get('proof'), dict)):
            raise ValueError('standby fault requires a live private source daemon')
        proc = Path('/proc') / str(source['pid'])
        source_identity = trace_process_identity(proc)
        if source_identity[1] != str(self.source) or not self._private_process(proc):
            raise ValueError('the source lease does not name the exact private daemon')
        source_fd = os.pidfd_open(source['pid'])
        try:
            if (trace_process_identity(proc) != source_identity or self._json(self.lease) != source
                    or not self._private_process(proc) or self._exited(source_fd)):
                raise ValueError('the source daemon changed while it was pinned')
            self._source_proof = source['proof']
            self._previous_checkpoint = self._json(self.checkpoint)
            self.evidence.update(source_pid=source['pid'], source_start_ticks=source_identity[0])
            thread = threading.Thread(target=self._run, args=(source_fd,), name='rehearsal-standby-fault')
            thread.start()
            self._thread = thread
        except BaseException:
            os.close(source_fd)
            raise
        return self

    def __enter__(self):
        return self.start()

    def __exit__(self, kind, _, __):
        self.close()
        if kind is None:
            self.check()

    def close(self):
        self._cancel.set()
        self._released.set()
        if self._thread is not None:
            self._thread.join()

    def check(self):
        if self._error is not None:
            raise RuntimeError(f'standby fault failed: {self._error}') from self._error

    def wait_for_sqlite_lock(self, timeout):
        if self.mode != 'sqlite':
            raise ValueError('this standby fault does not lock SQLite')
        if not self._locked.wait(timeout):
            raise RuntimeError('the standby fault did not acquire the SQLite writer lock')
        self.check()
        if 'sqlite_locked_at' not in self.evidence or 'sqlite_released_at' in self.evidence:
            raise RuntimeError('the private SQLite writer is not held')

    def release_sqlite_lock(self):
        self.wait_for_sqlite_lock(0)
        self._released.set()
        self._thread.join()
        self.check()

    @staticmethod
    def _exited(descriptor):
        return bool(select.select([descriptor], [], [], 0)[0])

    def _json(self, path):
        try:
            self._private_file(path)
            value = json.loads(private_evidence(path))
            return value if isinstance(value, dict) else None
        except (FileNotFoundError, json.JSONDecodeError):
            return None

    def _private_file(self, path, *, executable=False):
        if not path.is_relative_to(self.root) or path.resolve(strict=True) != path:
            raise ValueError(f'unsafe rehearsal fault path: {path.name}')
        info = path.lstat()
        permissions = 0o022 if executable else 0o077
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or info.st_mode & permissions or info.st_nlink != 1):
            raise ValueError(f'unsafe rehearsal fault file: {path.name}')
        return info

    def _private_process(self, proc):
        environment = (proc / 'environ').read_bytes().split(b'\0')
        return all(os.fsencode(f'{key}={path}') in environment for key, path in (
            ('HOME', self.root / 'home'), ('XDG_RUNTIME_DIR', self.root / 'rt'),
            ('XDG_DATA_HOME', self.root / 'home/.local/share'), ('CAGENTS_REHEARSAL_ROOT', self.root),
        ))

    def _inherited_fence(self, proc):
        fence = self._private_file(self.fence)
        descriptor = (proc / 'fd/197').stat()
        if (descriptor.st_dev, descriptor.st_ino) != (fence.st_dev, fence.st_ino):
            return False
        # The kernel may report the updater that first acquired this shared
        # file description. Assert the lock on the standby's own descriptor.
        for line in trace_text(proc / 'fdinfo/197', 8192).splitlines():
            fields = line.split()
            if (fields[:1] == ['lock:'] and fields[2:5] == ['FLOCK', 'ADVISORY', 'WRITE']
                    and fields[6].endswith(f':{fence.st_ino}') and fields[7:] == ['0', 'EOF']):
                return True
        return False

    def _parked(self, proc):
        if os.readlink(proc / 'exe') != str(self.candidate):
            return False
        if (proc / 'cmdline').read_bytes().split(b'\0') != [
                os.fsencode(self.candidate), b'--await-update-handoff', b'']:
            return False
        if not self._private_process(proc):
            return False
        parent = trace_text(proc / 'stat', 4096).rsplit(')', 1)[1].split()[1]
        parent = Path('/proc') / parent
        if (trace_process_identity(parent)[1] != str(self.candidate.with_name('cagents'))
                or not self._private_process(parent)):
            return False
        # The updater prepares the source only after the standby sent Parked.
        # A wait on its own during scope enrollment would be too early.
        checkpoint = self._json(self.checkpoint)
        if (not checkpoint or checkpoint == self._previous_checkpoint
                or checkpoint.get('phase') not in ('Prepared', 'Ready')
                or checkpoint.get('proof') != self._source_proof):
            return False
        return self._inherited_fence(proc)

    def _wait(self, timeout, predicate, failure):
        deadline = time.monotonic() + timeout
        while not self._cancel.is_set():
            result = predicate()
            if result:
                return result
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RuntimeError(failure)
            self._cancel.wait(min(.05, remaining))
        return None

    def _find(self):
        for proc in Path('/proc').glob('[0-9]*'):
            try:
                if not self._parked(proc):
                    continue
                identity = trace_process_identity(proc)
                descriptor = os.pidfd_open(int(proc.name))
                try:
                    if trace_process_identity(proc) == identity and self._parked(proc):
                        return proc, descriptor, identity
                except BaseException:
                    os.close(descriptor)
                    raise
                os.close(descriptor)
            except (FileNotFoundError, ProcessLookupError, PermissionError, IndexError):
                continue
        return None

    @contextmanager
    def _paused(self, descriptor):
        signal.pidfd_send_signal(descriptor, signal.SIGSTOP)
        try:
            yield
        finally:
            try:
                signal.pidfd_send_signal(descriptor, signal.SIGCONT)
            except ProcessLookupError:
                pass

    def _overdue(self, proc, descriptor):
        if self._exited(descriptor) or not self._inherited_fence(proc):
            raise RuntimeError('the paused standby lost its inherited launch fence before the startup wait expired')
        status = self._json(self.status)
        return (status and status.get('phase') == 'Installing' and status.get('version') == self.version
                and status.get('message') == self._OVERDUE and status)

    def _run(self, source_fd):
        descriptor = None
        try:
            standby = self._wait(self._PARK_DEADLINE, self._find,
                                 'the exact staged standby never reached its private Parked wait')
            if standby is None:
                return
            proc, descriptor, identity = standby
            self.evidence.update(successor_pid=int(proc.name), successor_start_ticks=identity[0])
            with ExitStack() as stack:
                database = None
                with self._paused(descriptor):
                    self.evidence['paused_at'] = time.monotonic()
                    if not self._wait(3, lambda: self._stopped(proc),
                                      'the private standby did not stop'):
                        return
                    if not self._inherited_fence(proc):
                        raise RuntimeError('the standby passed handoff admission before it could be paused')
                    if self.mode == 'fence':
                        status = self._wait(self._OVERDUE_DEADLINE, lambda: self._overdue(proc, descriptor),
                                            'the first real startup wait did not expire')
                        if status:
                            self.evidence.update(overdue_at=time.monotonic(), job_id=status['id'],
                                                 fence_held_at_overdue=True)
                    else:
                        if not self._wait(self._PARK_DEADLINE, lambda: self._exited(source_fd),
                                          'the source daemon did not exit while its standby was paused'):
                            return
                        self._private_file(self.database)
                        for suffix in ('-wal', '-shm'):
                            sidecar = self.database.with_name(self.database.name + suffix)
                            if sidecar.exists() or sidecar.is_symlink():
                                self._private_file(sidecar)
                        database = stack.enter_context(closing(sqlite3.connect(
                            self.database.as_uri() + '?mode=rw', uri=True, timeout=1, isolation_level=None)))
                        if database.execute('PRAGMA journal_mode').fetchone() != ('wal',):
                            raise RuntimeError('the private workspace is not in WAL mode')
                        database.execute('BEGIN IMMEDIATE')
                        self.evidence['sqlite_locked_at'] = time.monotonic()
                self.evidence['resumed_at'] = time.monotonic()
                if database is not None:
                    self._locked.set()
                    if not self._released.wait(self._SQLITE_DEADLINE):
                        raise RuntimeError('the private SQLite writer reached its release deadline')
                    database.execute('ROLLBACK')
                    self.evidence['sqlite_released_at'] = time.monotonic()
        except (OSError, ValueError, RuntimeError, KeyError, IndexError, sqlite3.Error) as error:
            self._error = error
        finally:
            if descriptor is not None:
                os.close(descriptor)
            os.close(source_fd)
            self._locked.set()

    @staticmethod
    def _stopped(proc):
        return trace_text(proc / 'stat', 4096).rsplit(')', 1)[1].split()[0] == 'T'


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root',type=Path)
    parser.add_argument('version')
    parser.add_argument('--archive-dir',type=Path)
    args = parser.parse_args()
    if args.archive_dir:
        print(failing_archive(args.root,args.version,args.archive_dir))
    else:
        fail_start(args.root,args.version)
