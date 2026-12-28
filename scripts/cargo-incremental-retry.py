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
import resource
import signal
import subprocess
import sys
import time


BUILD_DIR = "CAGENTS_BUILD_OFFLOAD_BUILD_DIR"
WORKSPACE_DIRS = "CAGENTS_BUILD_OFFLOAD_WORKSPACE_DIRS"
FRONTEND_THREADS = "CAGENTS_FRONTEND_THREADS"
# How many threads each workspace crate's compiler may run beside its first,
# in place of what Cargo's jobserver would give it. scripts/rust-ci sets it.
COMPILER_TOKENS = "CAGENTS_COMPILER_TOKENS"
DEFAULT_FRONTEND_THREADS = 8
# Far more than our large crates have (the daemon has 2,370), so rustc merges none.
MODULE_UNITS = 8192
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
# Set by a probe, which may not compile: serve the unit from the store or fail.
STORE_ONLY = "CAGENTS_UNIT_STORE_ONLY"
NOT_STORED = 75
LEASE_PHASES = os.environ.get("CAGENTS_BUILD_LEASE_PHASES")
sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent))
# The slot this compiles in; its build tells which lane.
SLOT = os.environ.get("CAGENTS_OFFLOAD_SLOT")
# Shorter compiles are too many to record and add up to little.
RECORDED_MS = 1000
lease_timing = unit_store = None
if LEASE_PHASES or SLOT:
    with contextlib.suppress(ImportError):
        import cargo_lease_timing as lease_timing
with contextlib.suppress(ImportError):
    import cargo_unit_store as unit_store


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


def own_tokens():
    """Give this compiler a jobserver of its own, if the build asks for that.

    Cargo's has a token for each compiler it may start and no more, so a build
    held to few compilers, for their memory, is held to as few threads. More
    tokens there would start more compilers. The compilers can't share a second
    pool either: one that ends while a thread waits for a token can take it
    along, and the pool soon ran dry.
    """
    setting = os.environ.get(COMPILER_TOKENS, "")
    if not setting.isdecimal() or not int(setting):
        return
    reader, writer = os.pipe()
    for end in (reader, writer):
        os.set_inheritable(end, True)
    os.write(writer, b"+" * int(setting))
    # Rustc looks here before it looks in MAKEFLAGS.
    os.environ["CARGO_MAKEFLAGS"] = f"-j --jobserver-auth={reader},{writer}"


def module_units(arguments):
    """Let an incremental compile keep the code of every module it can.

    Rustc generates a module's code in units of its own and reuses a unit
    whose module hasn't changed. Above 256 units it merges the smallest by
    size, though, and names the result after all it holds. Our large crates
    have more, so an edit that changes their sizes, as a few merges' worth
    does, renames units whose code is the same and generates it again. Rustc
    doesn't track the count, so state made with another one stays valid, but
    the units it had merged are generated once more.
    Without incremental state fewer, larger units are faster, so leave rustc
    its default there, and a profile its own choice.
    """
    if (not codegen(arguments, "incremental") or codegen(arguments, "codegen-units")
            or "link" not in flag(arguments, "--emit").split(",") or not workspace_member()
            or any(word.startswith("@") for word in arguments[1:])):
        return arguments
    return [*arguments, f"-Ccodegen-units={MODULE_UNITS}"]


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


def note_store(outcome, started):
    if lease_timing is not None:
        lease_timing.record(LEASE_PHASES, "unit_store", outcome, (time.monotonic_ns() - started) // 1_000_000)


def recorded(arguments):
    """Whether to note this command once it has run: a unit Cargo compiles in
    a slot, rather than a question it asks the compiler."""
    return (bool(SLOT) and lease_timing is not None and unit_store is not None
            and lease_timing.unit_for(arguments) is not None and bool(flag(arguments, "--out-dir")))


def note_compile(arguments, status, elapsed, store):
    """Record what this compile took and what it was of, so that the same
    work done by several slots shows, along with why the store didn't save it."""
    if elapsed < RECORDED_MS or not recorded(arguments):
        return
    package, _, mode, _ = lease_timing.unit_for(arguments)
    # Rustc and the linker it ran, with every retry.
    used = resource.getrusage(resource.RUSAGE_CHILDREN)
    crate = flag(arguments, "--crate-name")
    source = None
    with contextlib.suppress(OSError, ValueError, unit_store.Unsupported):
        source = unit_store.source_key(arguments, Path(SLOT).resolve(), Path(
            flag(arguments, "--out-dir"), f"{crate}{codegen(arguments, 'extra-filename')}.d"))
    lease_timing.record_compile(SLOT, {
        "time": int(time.time()), "slot": Path(SLOT).name, "lane": os.environ.get(lease_timing.LANE),
        "package": package, "crate": crate, "mode": mode,
        "tool": "clippy" if any(Path(word).name == "clippy-driver" for word in arguments[:2]) else "rustc",
        "emit": "link" if "link" in flag(arguments, "--emit").split(",") else "metadata",
        "ms": elapsed, "cpu_ms": round((used.ru_utime + used.ru_stime) * 1000), "status": status,
        "source": source, "store": store})


def crashed(status):
    return status == COMPILER_PANIC or status in COMPILER_CRASHES


def reports(rustc, unit):
    """What the compiler prints, as the store would replay it."""
    for record in diagnostics(rustc.stderr):
        yield record if unit is None else unit.reported(record)


def rerun(arguments, forwarded, unit):
    """Run the compiler again, forwarding only what Cargo hasn't seen yet.

    Returns the status, the held records of a crash or failed link, whether
    the link failed on an undefined symbol, and when the run started.
    """
    held = []
    undefined = human_link = failed = False
    seen = forwarded.copy()
    launched = launch_time()
    with compiler(arguments) as rustc:
        for record in reports(rustc, unit):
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
    looked = time.monotonic_ns()
    unit = unit_store.unit(arguments) if unit_store is not None else None
    if unit is not None:
        stored = unit.restore()
        if stored is not None:
            for record in stored:
                forward(record)
            note_store("hit", looked)
            return 0
    if os.environ.get(STORE_ONLY):
        return NOT_STORED
    if unit is not None:
        arguments = unit.arguments
        note_store("miss", looked)
    # After the store's look: its key doesn't say whether a unit was compiled
    # incrementally either.
    arguments = module_units(arguments)
    target = invocation(arguments)
    if target is None and not parallel and unit is None and not recorded(arguments):
        os.execvp(arguments[0], arguments)
    if parallel:
        own_tokens()

    # Normally Cargo reads JSON diagnostics from rustc's stderr. Pass warnings
    # through promptly, holding only a possible failed link and its summary.
    held = []
    forwarded = Counter()
    undefined = False
    human_link = False
    # A compiler crash prints after everything else it reports. Hold its
    # report until a retry shows whether this code crashes it at all.
    failed = False
    retried = False
    records = []
    began = time.monotonic_ns()
    launched = launch_time()
    with compiler(arguments) as rustc:
        for record in reports(rustc, unit):
            if unit is not None:
                records.append(record)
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
        retried = True
        status, held, undefined, launched = rerun(arguments, forwarded, unit)
        record_crash(crate, threads, crash, retry, status)

    if (status == 1 and undefined and target is not None and not evicted
            and fresh_state(arguments, target, launched)):
        print(f"cargo-gate: retrying {target[0]} after an undefined-symbol link error "
              "with fresh incremental state", file=sys.stderr, flush=True)
        # Cargo still holds its build admission. Run the same command once,
        # preserving new diagnostics as well as the retry's result.
        status, held, undefined, _ = rerun(arguments, forwarded, unit)
        retried = True

    elapsed = (time.monotonic_ns() - began) // 1_000_000
    for line in held:
        forward(line)
    ended = unit_store.unsupported if unit_store is not None else None
    if unit is not None:
        # Cargo reads the dep-info once this exits. Keep only a compile that
        # went right the first time: its records are what rustc said.
        kept = time.monotonic_ns()
        refused = unit.finish(status, records, keep=not retried)
        note_store("refused" if refused else "kept", kept)
        ended = refused or "kept"
    note_compile(arguments, status, elapsed, ended)
    if status < 0:
        ctypes.CDLL(None).prctl(4, 0)  # PR_SET_DUMPABLE
        number = -status
        if number not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(number, signal.SIG_DFL)
        os.kill(os.getpid(), number)
    return status


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
