"""Require a positively marked fixture root before accessing fixture state.

A fixture creator places ``.cagents-fixture-root`` at its root. Provider
stand-ins and seeders call ``require_fixture_home`` before any state writes.
No account-home fallback is allowed when a variable is missing or empty.
"""

from contextlib import contextmanager
import os
from pathlib import Path
import stat
import sys
import tempfile

FIXTURE_ROOT_MARKER = ".cagents-fixture-root"


def require_fixture_home(variable, value=None):
    """Return the real config path only when it has a marked ancestor.

    ``value`` is for config paths explicitly supplied by the fixture itself;
    otherwise only the named environment variable supplies the path.
    """
    raw = os.environ.get(variable) if value is None else os.fspath(value)
    resolved = None
    if raw:
        try:
            resolved = Path(os.path.realpath(raw))
            for ancestor in (resolved, *resolved.parents):
                marker = ancestor / FIXTURE_ROOT_MARKER
                if not marker.is_symlink() and marker.is_file():
                    return resolved
        except (OSError, ValueError):
            pass
    path = resolved if resolved is not None else (raw or "<unset>")
    _refuse(variable, path, "not inside a marked fixture home")


def _refuse(variable, path, reason):
    # Paths may contain newlines; a refusal is always one stderr line.
    path = str(path).replace("\r", "\\r").replace("\n", "\\n")
    print(f"fixture-home: refusing {variable}={path}: {reason}", file=sys.stderr)
    raise SystemExit(1)


def _require_private_file(variable, path, info):
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        _refuse(variable, path, "expected a regular file with one link")


def require_fixture_write_target(variable, path):
    """Preflight an in-place write, including all destinations in a batch."""
    path = require_fixture_home(variable, path)
    try:
        info = path.lstat()
    except FileNotFoundError:
        return path
    _require_private_file(variable, path, info)
    return path


def open_fixture_write(variable, path, mode, *, permissions=0o666):
    """Open fixture state and verify the inode before writing or truncating."""
    path = require_fixture_write_target(variable, path)
    path.parent.mkdir(parents=True, exist_ok=True)

    def checked_open(name, flags):
        fd = os.open(name, (flags & ~os.O_TRUNC) | os.O_NOFOLLOW | os.O_NONBLOCK, permissions)
        try:
            _require_private_file(variable, path, os.fstat(fd))
            if flags & os.O_TRUNC:
                os.ftruncate(fd, 0)
        except BaseException:
            os.close(fd)
            raise
        return fd

    return open(path, mode, opener=checked_open)


def _checked_entry(variable, path):
    path = Path(path)
    path = require_fixture_home(variable, path.parent) / path.name
    # Validate a final symlink's target while keeping the requested entry.
    require_fixture_home(variable, path)
    return path


def unlink_fixture_file(variable, path):
    _checked_entry(variable, path).unlink(missing_ok=True)


@contextmanager
def atomic_fixture_write(variable, path, mode="w"):
    """Stage beside a checked destination, then atomically replace its entry.
    ``mode`` is ``"w"`` for text or ``"wb"`` for bytes."""
    path = _checked_entry(variable, path)
    path.parent.mkdir(parents=True, exist_ok=True)
    pending = None
    try:
        with tempfile.NamedTemporaryFile(mode=mode, dir=path.parent, prefix=f".{path.name}-",
                                         delete=False) as stream:
            pending = Path(stream.name)
            yield stream
        pending.replace(path)
    finally:
        if pending is not None:
            pending.unlink(missing_ok=True)
