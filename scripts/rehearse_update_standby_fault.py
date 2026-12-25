"""Inject faults only into a staged update's authenticated private standby."""

from contextlib import ExitStack, closing, contextmanager
import json
import os
from pathlib import Path
import select
import signal
import sqlite3
import stat
import threading
import time

from rehearse_update_fault import private_root
from rehearse_update_records import private_evidence, trace_process_identity, trace_text


class StandbyFault:
    """Pause this staged update's genuine standby without modifying its binaries."""

    # The worker can be an older build, whose words come second.
    _OVERDUE = (
        'Restoring chats and terminals is taking longer. Saved windows will reopen after terminal startup settles.',
        'Restoring sessions is taking longer. Saved windows will reopen after terminal startup settles.',
    )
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
                and status.get('message') in self._OVERDUE and status)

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
