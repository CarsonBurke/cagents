#!/usr/bin/python3 -I
"""Retry one workspace compiler invocation after an undefined-symbol link error,
or after the compiler crashes: on one thread when the parallel frontend may be
the cause, and with fresh incremental state when the cache may be."""

from collections import Counter
import contextlib
import ctypes
import fcntl
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import time


BUILD_DIR = "CAGENTS_BUILD_OFFLOAD_BUILD_DIR"
WORKSPACE_DIRS = "CAGENTS_BUILD_OFFLOAD_WORKSPACE_DIRS"
FRONTEND_THREADS = "CAGENTS_FRONTEND_THREADS"
DEFAULT_FRONTEND_THREADS = 8
UNDEFINED = re.compile(rb"\bundefined (?:hidden symbol|symbol|reference to)\b", re.I)
COLOR = re.compile(rb"\x1b\[[0-9;]*m")
HUMAN_DIAGNOSTIC = re.compile(rb"^(?:error|warning|note|help)(?:\[[^]]+\])?:")
# Rustc exits with 101 only when it panics, never for an error in the code it
# compiles. A deadlock its query system cannot break aborts the process from a
# helper thread instead, and a race can also end in a memory fault.
COMPILER_PANIC = 101
COMPILER_CRASHES = (-signal.SIGABRT, -signal.SIGSEGV, -signal.SIGBUS)
# Any of rustc's threads may panic: its workers, or the query cycle handler
# that reports a deadlock. Newer toolchains print the thread's ID after its name.
PANIC = re.compile(rb"thread '[^']*'(?: \(\d+\))? panicked at |internal compiler error"
                   rb"|the compiler unexpectedly panicked|query stack during panic")
# Rustc's own advice when it fails to load or verify a crate's incremental
# state, such as a corrupt dep graph or unstable fingerprints.
CORRUPT_STATE_MARKERS = (b"A clean build may also work around the issue", b"rustc_incremental::persist::load",
                         b"Run `cargo clean")
ONE_THREAD = "one thread"
FRESH_STATE = "fresh incremental state"
CRASH_JOURNAL = "frontend-crashes.jsonl"
CRASH_JOURNAL_BYTES = 1024 * 1024
SHADOW_CRATE = "cagents_git_watch"
SHADOW_JOURNAL = "metadata-shadow.jsonl"
SHADOW_JOURNAL_BYTES = 1024 * 1024
SHADOW_READ_BYTES = 128 * 1024 * 1024
SHADOW_DEP_INFO_BYTES = 64 * 1024
LEASE_PHASES = os.environ.get("CAGENTS_BUILD_LEASE_PHASES")
lease_timing = None
if LEASE_PHASES:
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    with contextlib.suppress(ImportError):
        import cargo_lease_timing as lease_timing


def flag(arguments, name):
    value = ""
    for index, word in enumerate(arguments):
        if word == name and index + 1 < len(arguments):
            value = arguments[index + 1]
        elif word.startswith(name + "="):
            value = word[len(name) + 1:]
    return value


def codegen(arguments, name):
    value = ""
    for index, word in enumerate(arguments):
        if word == "-C" and index + 1 < len(arguments):
            word += arguments[index + 1]
        if word.startswith("-C" + name + "="):
            value = word[len(name) + 3:]
    return value


def workspace_member():
    manifest = os.environ.get("CARGO_MANIFEST_DIR")
    workspace = os.environ.get(WORKSPACE_DIRS)
    return bool(manifest and workspace and str(Path(manifest).resolve()) in json.loads(workspace))


def parallel_frontend(arguments):
    """Run a workspace crate's type checking and borrow checking on threads.

    Our largest crates spend most of a check in the single-threaded frontend.
    Rustc's parallel frontend shares Cargo's jobserver tokens, so it uses
    cores that would otherwise idle while one large crate compiles. It is an
    unstable flag on our stable toolchain, so allow no language features
    alongside it: code must still build on stable without this wrapper.
    Its known races can crash the compiler; `main` then compiles the crate
    again on one thread, so a crash costs time rather than the build.
    Leave invocations that already choose unstable options, or keep their
    options in an argument file, alone.
    """
    setting = os.environ.get(FRONTEND_THREADS) or str(DEFAULT_FRONTEND_THREADS)
    threads = int(setting) if setting.isdecimal() else 0
    crate = flag(arguments, "--crate-name")
    if (threads <= 1 or "RUSTC_BOOTSTRAP" in os.environ or not re.fullmatch(r"\w+", crate)
            or not workspace_member() or any(word.startswith(("-Z", "@")) for word in arguments[1:])):
        return arguments
    # Naming the crate keeps the bootstrap to this compile, should anything
    # it runs start another compiler.
    os.environ["RUSTC_BOOTSTRAP"] = crate
    return [*arguments, f"-Zthreads={threads}", "-Zallow-features="]


def serial_frontend(arguments):
    """The same compile on one thread.

    Rustc doesn't track the thread count, so this reuses the crashed run's
    incremental state and produces the crate hash dependents may already
    have read. Dropping `-Zallow-features=` instead would change both.
    """
    return [word if not word.startswith("-Zthreads=") else "-Zthreads=1" for word in arguments]


def panicked(record):
    plain = COLOR.sub(b"", record)
    return PANIC.search(plain) is not None


def corrupt_state(records):
    plain = COLOR.sub(b"", b"".join(records))
    return any(marker in plain for marker in CORRUPT_STATE_MARKERS)


def record_crash(crate, threads, held, retry, status):
    """Note each crash and the retry that followed it, if any, so their rates
    stay visible."""
    slot = os.environ.get("CAGENTS_OFFLOAD_SLOT")
    if not slot:
        return
    journal = Path(slot).parent / CRASH_JOURNAL
    panic = next((COLOR.sub(b"", line).decode(errors="replace").strip()
                  for record in held for line in record.splitlines()
                  if PANIC.search(COLOR.sub(b"", line))), "")
    entry = json.dumps({"time": int(time.time()), "slot": Path(slot).name, "crate": crate,
                        "threads": threads, "retry": retry, "retry_status": status, "panic": panic[:400]})
    with contextlib.suppress(OSError):
        if journal.exists() and journal.stat().st_size > CRASH_JOURNAL_BYTES:
            return
        with journal.open("a") as output:
            output.write(entry + "\n")


def invocation(arguments):
    if not workspace_member():
        return None
    crate = flag(arguments, "--crate-name")
    incremental = codegen(arguments, "incremental")
    if not re.fullmatch(r"\w+", crate) or not incremental:
        return None
    # An explicit rustc flag can override Cargo's incremental location. Only
    # touch a cache under the slot's build directory.
    path = Path(incremental).resolve()
    build_dir = os.environ.get(BUILD_DIR)
    if not build_dir or path.name != "incremental" or not path.is_relative_to(build_dir):
        return None
    return crate, path


def inode(path):
    status = path.stat(follow_symlinks=False)
    return status.st_dev, status.st_ino


def crashed_session(cache, started):
    """Whether a compiler that started at `started` and has exited left a
    session in this cache.

    Rustc locks a new `-working` session before it loads the cache and
    renames it once it finishes, so a crash leaves it unfinished. A unit of
    the same name still compiling holds its lock.
    """
    for lock in cache.glob("s-*.lock"):
        try:
            working = lock.with_name(lock.stem + "-working")
            if (lock.is_symlink() or lock.stat().st_mtime_ns < started
                    or not working.is_dir() or working.is_symlink()):
                continue
            with lock.open("rb") as held:
                fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return True
        except OSError:
            continue
    return False


def crate_cache(arguments, crate, incremental, started):
    """Find the failed rustc unit's cache inside its incremental root.

    Rustc appends its stable crate ID inside the root Cargo named. When the
    profile contains multiple units with that name, Rustc's hard-linked
    CGU outputs identify which unit failed a link, without guessing from
    mtimes. A crash before code generation leaves no outputs; the session
    it left identifies it instead.
    """
    candidates = [path for path in incremental.glob(f"{crate}-*")
                  if path.is_dir() and not path.is_symlink()]
    if len(candidates) <= 1:
        return next(iter(candidates), None)
    crashed = [cache for cache in candidates if crashed_session(cache, started)]
    if len(crashed) == 1:
        return crashed[0]
    out = flag(arguments, "--out-dir")
    extra = codegen(arguments, "extra-filename")
    if not out or not Path(out).resolve().is_relative_to(os.environ[BUILD_DIR]):
        return None
    if not re.fullmatch(r"-[0-9a-f]+", extra):
        return None
    products = {inode(path) for path in Path(out).glob(crate + extra + ".*.rcgu.o")}
    if not products:
        return None

    def matches(cache):
        return any(inode(obj) in products for session in cache.glob("s-*")
                   if not session.is_symlink() and session.is_dir()
                   for obj in session.glob("*.o"))

    found = [cache for cache in candidates if matches(cache)]
    return found[0] if len(found) == 1 else None


def evict(cache):
    with contextlib.ExitStack() as locks:
        # Cargo serializes its builds, but leave a unit a rustc still holds.
        for path in cache.glob("s-*.lock"):
            lock = locks.enter_context(path.open("rb"))
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        evicted = Path(os.environ["CAGENTS_OFFLOAD_SLOT"], "evicted")
        evicted.mkdir(exist_ok=True)
        cache.rename(evicted / f"{time.time_ns()}-{os.getpid()}-{cache.name}")


def diagnostic(line):
    """Whether this rustc JSON diagnostic reports an undefined-symbol link."""
    if not line.startswith(b"{") or b"linking with " not in line or not UNDEFINED.search(line):
        return False
    try:
        found = json.loads(line)
    except ValueError:
        return False
    return found.get("level") == "error" and str(found.get("message", "")).startswith("linking with ")


def diagnostics(stderr):
    """Rustc separates human diagnostics with blank lines and JSON with newlines."""
    human = []
    for line in stderr:
        plain = COLOR.sub(b"", line)
        if not human and not HUMAN_DIAGNOSTIC.match(plain):
            yield line
            continue
        human.append(line)
        if not plain.strip():
            yield b"".join(human)
            human.clear()
    if human:
        yield b"".join(human)


def forward(line):
    sys.stderr.buffer.write(line)
    sys.stderr.buffer.flush()


def follow_parent(parent):
    # Cargo or the build host may cancel this process while rustc is active.
    ctypes.CDLL(None).prctl(1, signal.SIGTERM)  # PR_SET_PDEATHSIG
    if os.getppid() != parent:
        os.kill(os.getpid(), signal.SIGTERM)


@contextlib.contextmanager
def compiler(arguments):
    parent = os.getpid()
    started = time.monotonic_ns() if lease_timing is not None else None
    with subprocess.Popen(arguments, stderr=subprocess.PIPE, close_fds=False,
                          preexec_fn=lambda: follow_parent(parent)) as rustc:
        if lease_timing is None:
            yield rustc
        else:
            with lease_timing.compiler_unit(LEASE_PHASES, rustc, arguments, started):
                yield rustc


def metadata_shadow(arguments, target):
    return (os.environ.get("CAGENTS_METADATA_SHADOW") == "1"
            and target[0] == SHADOW_CRATE
            and Path(arguments[0]).is_absolute()
            and Path(arguments[0]).name == "rustc"
            and flag(arguments, "--crate-type") == "lib"
            and flag(arguments, "--emit") in ("dep-info,metadata", "metadata,dep-info")
            and not any(word == "--test" or word.startswith(("@", "--test="))
                        for word in arguments[1:]))


def artifact_notification(record):
    # Cargo still receives these JSON records. Compare diagnostics separately
    # because the compiler reports each artifact's slot-specific path here.
    if record.startswith(b"{") and b'"artifact"' in record:
        with contextlib.suppress(ValueError, RecursionError):
            data = json.loads(record)
            return isinstance(data, dict) and data.get("$message_type") == "artifact"
    return False


def shadow_dep_info(data, targets):
    """Accept Rustc's simple dep-info records. Decline Make escaping and extensions."""
    if re.search(rb"[\x00-\x08\x0b-\x1f\x7f\\]", data):
        raise ValueError("unsupported dep-info escape")
    inputs = None
    rules, phony, environment = set(), set(), {}
    for line in data.decode("utf-8").split("\n"):
        if not line:
            continue
        if line.startswith("# env-dep:"):
            name, equal, value = line.removeprefix("# env-dep:").partition("=")
            value = value if equal else None
            if not re.fullmatch(r"[A-Za-z_]\w*", name, re.ASCII) or name in environment:
                raise ValueError("invalid dep-info environment name")
            if os.environ.get(name) != value:
                raise ValueError("dep-info environment disagrees with the compiler's")
            environment[name] = value
            continue
        target, colon, dependencies = line.partition(":")
        if not colon or not target or re.search(r"[\s#$:]", target):
            raise ValueError("invalid dep-info target")
        dependencies = dependencies.strip(" \t")
        files = set(re.split(r"[ \t]+", dependencies)) if dependencies else set()
        if any(re.search(r"[\s#$:]", name) for name in files):
            raise ValueError("invalid dep-info dependency")
        if not files:
            phony.add(target)
            continue
        path = Path(target).resolve()
        if path not in targets or path in rules or (inputs is not None and inputs != files):
            raise ValueError("unexpected dep-info rule")
        rules.add(path)
        inputs = files
    if rules != targets or not inputs or len(inputs) > 128 or not phony <= inputs:
        raise ValueError("incomplete or oversized dep-info")
    return inputs, environment


def shadow_journal_has_room(info):
    # Leave enough room for a record before spending time reading artifacts.
    return (stat.S_ISREG(info.st_mode) and info.st_uid == os.geteuid()
            and not info.st_mode & 0o077 and info.st_nlink == 1
            and info.st_size <= SHADOW_JOURNAL_BYTES - 2048)


def append_shadow(path, entry):
    line = json.dumps(entry, separators=(",", ":")).encode() + b"\n"
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT
                 | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        info = os.fstat(fd)
        if shadow_journal_has_room(info) and info.st_size + len(line) <= SHADOW_JOURNAL_BYTES:
            if os.write(fd, line) != len(line):
                os.ftruncate(fd, info.st_size)
    finally:
        os.close(fd)


def record_metadata_shadow(arguments, started, elapsed_ms, diagnostic_digest):
    """Describe candidate input identities as observed after compilation."""
    from hashlib import sha256

    observed = time.monotonic_ns()
    slot = Path(os.environ["CAGENTS_OFFLOAD_SLOT"]).resolve(strict=True)
    source = (slot / "src").resolve(strict=True)
    build = Path(os.environ[BUILD_DIR]).resolve(strict=True)
    manifest = Path(os.environ["CARGO_MANIFEST_DIR"]).resolve(strict=True)
    out = Path(flag(arguments, "--out-dir")).resolve(strict=True)
    cwd = Path.cwd()
    extra = codegen(arguments, "extra-filename")
    rustc = Path(arguments[0]).resolve(strict=True)
    if (not source.is_relative_to(slot) or not build.is_relative_to(slot)
            or not cwd.is_relative_to(source) or manifest != source / "crates/cagents-git-watch"
            or not out.is_relative_to(build) or out.parent.name != "debug"
            or out.name != "deps" or rustc.name != "rustc"
            or not re.fullmatch(r"-[0-9a-f]+", extra)):
        return
    dep_info = out / f"{SHADOW_CRATE}{extra}.d"
    metadata = out / f"lib{SHADOW_CRATE}{extra}.rmeta"
    journal = slot / SHADOW_JOURNAL
    with contextlib.suppress(FileNotFoundError):
        if not shadow_journal_has_room(journal.lstat()):
            return
    remaining = SHADOW_READ_BYTES

    def digest(value):
        return sha256(json.dumps(value, ensure_ascii=True, separators=(",", ":")).encode()).hexdigest()

    def normalize(value):
        # Replace only absolute path boundaries in ordinary Cargo options.
        for root, marker in ((build, "$BUILD"), (source, "$SOURCE"), (slot, "$SLOT")):
            value = re.sub(r"(^|=)" + re.escape(str(root)) + r"(?=$|[/=])",
                           lambda match: match[1] + marker, value)
        return value

    def read(path, *, content=False, output=False):
        nonlocal remaining

        def identity(file):
            return file.st_dev, file.st_ino, file.st_size, file.st_mtime_ns, file.st_ctime_ns

        with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb", buffering=0) as file:
            info = os.fstat(file.fileno())
            size = info.st_size
            if (not stat.S_ISREG(info.st_mode) or size > remaining
                    or (content and size > SHADOW_DEP_INFO_BYTES)
                    or (output and info.st_ctime_ns < started)):
                raise ValueError("missing fresh bounded input")
            remaining -= size
            file_digest, data = sha256(), bytearray()
            while size:
                chunk = file.read(min(65536, size))
                if not chunk:
                    raise ValueError("file shrank during observation")
                size -= len(chunk)
                if content:
                    data.extend(chunk)
                else:
                    file_digest.update(chunk)
            if identity(os.stat(path, follow_symlinks=False)) != identity(info):
                raise ValueError("file changed during observation")
        return bytes(data) if content else file_digest.hexdigest()

    files, tracked = shadow_dep_info(read(dep_info, content=True, output=True), {dep_info, metadata})
    inputs = {name: Path(name).resolve(strict=True) for name in files}
    if manifest / "src/lib.rs" not in inputs.values() or any(
            not (path.is_relative_to(source) or path.is_relative_to(build)) for path in inputs.values()):
        return
    rmeta_digest = read(metadata, output=True)
    values = (word.removeprefix("--extern=") if word.startswith("--extern=")
              else arguments[index + 1] for index, word in enumerate(arguments)
              if word == "--extern" or word.startswith("--extern="))
    externs = []
    for value in values:
        name, equal, filename = value.partition("=")
        if len(externs) >= 32 or not equal or not re.fullmatch(r"\w+", name, re.ASCII):
            return
        path = Path(filename).resolve(strict=True)
        if not path.is_relative_to(build) or path.suffix not in (".rmeta", ".rlib"):
            return  # Proc macros can read inputs not recorded in dep-info.
        externs.append((name, normalize(str(path)), read(path)))
    compiler_id = [str(rustc), read(rustc)]
    source_inputs = sorted((normalize(name), read(path)) for name, path in inputs.items())
    candidate = [compiler_id, normalize(str(cwd)), [normalize(arg) for arg in arguments[1:]],
                 source_inputs, externs,
                 sorted((key, None if value is None else normalize(value))
                        for key, value in tracked.items())]
    entry = {
        "version": 2, "crate": SHADOW_CRATE, "kind": "metadata",
        "started_ns": started, "elapsed_ms": elapsed_ms,
        "unproven_candidate": digest(candidate),
        "compiler": digest(compiler_id),
        "ordered_flags": digest(arguments[1:]),
        "tracked_environment": digest(sorted(tracked.items())),
        "full_environment": digest(sorted(os.environ.items())),
        "dep_info_inputs": digest(source_inputs),
        "externs": digest(externs),
        "rmeta": rmeta_digest, "diagnostics": diagnostic_digest,
    }
    entry["observation_ms"] = (time.monotonic_ns() - observed) // 1_000_000
    append_shadow(journal, entry)


def crashed(status):
    return status == COMPILER_PANIC or status in COMPILER_CRASHES


def rerun(arguments, forwarded):
    """Run the compiler again, forwarding only what Cargo hasn't seen yet.

    Returns the status, the held records of a crash or failed link, whether
    the link failed on an undefined symbol, and when the run started.
    """
    held = []
    undefined = human_link = failed = False
    seen = forwarded.copy()
    launched = launch_time()
    with compiler(arguments) as rustc:
        for record in diagnostics(rustc.stderr):
            plain = COLOR.sub(b"", record)
            human_link = human_link or plain.startswith(b"error: linking with ")
            undefined = undefined or diagnostic(record) or (human_link and bool(UNDEFINED.search(plain)))
            failed = failed or panicked(record)
            if seen[record]:
                seen[record] -= 1
            elif human_link or undefined or failed:
                held.append(record)
            else:
                forward(record)
                forwarded[record] += 1
        status = rustc.wait()
    return status, held, undefined, launched


def launch_time():
    # File times come from a coarse clock that can trail this one.
    return time.time_ns() - 1_000_000_000


def fresh_state(arguments, target, started):
    """Move aside the incremental cache of the compile that began at `started`.

    Return whether it did.
    """
    try:
        cache = crate_cache(arguments, *target, started)
        if cache is not None:
            evict(cache)
            return True
    except OSError:
        pass
    return False


def main(arguments):
    chosen = parallel_frontend(arguments)
    parallel = chosen is not arguments
    arguments = chosen
    target = invocation(arguments)
    if target is None and not parallel:
        os.execvp(arguments[0], arguments)

    # Normally Cargo reads JSON diagnostics from rustc's stderr. Pass warnings
    # through promptly, holding only a possible failed link and its summary.
    held = []
    forwarded = Counter()
    undefined = False
    human_link = False
    # A compiler crash prints after everything else it reports. Hold its
    # report until a retry shows whether this code crashes it at all.
    failed = False
    shadow = target is not None and metadata_shadow(arguments, target)
    if shadow:
        from hashlib import sha256

        started, monotonic = time.time_ns(), time.monotonic_ns()
        diagnostic_records = []
    launched = launch_time()
    with compiler(arguments) as rustc:
        for record in diagnostics(rustc.stderr):
            if shadow and not artifact_notification(record):
                diagnostic_records.append(record)
            plain = COLOR.sub(b"", record)
            human_link = human_link or plain.startswith(b"error: linking with ")
            undefined = undefined or diagnostic(record) or (human_link and bool(UNDEFINED.search(plain)))
            failed = failed or panicked(record)
            if human_link or undefined or failed:
                held.append(record)
            else:
                forward(record)
                forwarded[record] += 1
        status = rustc.wait()
    if shadow:
        elapsed_ms = (time.monotonic_ns() - monotonic) // 1_000_000

    crate = flag(arguments, "--crate-name")
    evicted = False
    # A crash while rustc loads the crate's incremental state recurs on any
    # thread count, so it goes straight to a fresh cache. Any other crash
    # first gets one thread, then fresh state if it persists there.
    while crashed(status):
        threads = flag(arguments, "-Zthreads")
        stale = target is not None and not evicted
        if stale and corrupt_state(held) and fresh_state(arguments, target, launched):
            retry, evicted = FRESH_STATE, True
            note = f"the compiler crashed on {crate}; retrying it with fresh incremental state"
        elif parallel:
            retry, parallel = ONE_THREAD, False
            arguments = serial_frontend(arguments)
            note = f"the parallel frontend crashed the compiler on {crate}; retrying it on one thread"
        elif stale and fresh_state(arguments, target, launched):
            retry, evicted = FRESH_STATE, True
            note = f"the compiler crashed on {crate}; retrying it with fresh incremental state"
        else:
            record_crash(crate, threads, held, None, status)
            break
        print(f"cargo-gate: {note}", file=sys.stderr, flush=True)
        crash = held
        shadow = False
        status, held, undefined, launched = rerun(arguments, forwarded)
        record_crash(crate, threads, crash, retry, status)

    if (status == 1 and undefined and target is not None and not evicted
            and fresh_state(arguments, target, launched)):
        print(f"cargo-gate: retrying {target[0]} after an undefined-symbol link error "
              "with fresh incremental state", file=sys.stderr, flush=True)
        # Cargo still holds its build admission. Run the same command once,
        # preserving new diagnostics as well as the retry's result.
        status, held, undefined, _ = rerun(arguments, forwarded)

    for line in held:
        forward(line)
    if shadow and status == 0 and not undefined and not human_link:
        with contextlib.suppress(OSError, ValueError, KeyError, IndexError, RuntimeError):
            # The parallel frontend may report diagnostics in any order.
            diagnostic_digest = sha256(b"".join(sorted(diagnostic_records))).hexdigest()
            record_metadata_shadow(arguments, started, elapsed_ms, diagnostic_digest)
    if status < 0:
        ctypes.CDLL(None).prctl(4, 0)  # PR_SET_DUMPABLE
        number = -status
        if number not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(number, signal.SIG_DFL)
        os.kill(os.getpid(), number)
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
