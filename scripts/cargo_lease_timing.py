"""Best-effort measurements of a lease's Cargo commands and of each compile."""

import contextlib
import fcntl
import json
import math
import os
from pathlib import Path
import re
import stat
import threading
import time


ENV = "CAGENTS_BUILD_LEASE_PHASES"
GENERATION = re.compile(r"[0-9a-f]{32}")
JOURNAL = re.compile(r"lease-phases-[0-9a-f]{32}\.jsonl")
JOURNAL_BYTES = 256 * 1024
COMPILER_BYTES = JOURNAL_BYTES - 4096  # Leave room for the remaining phase markers.
RECORD_BYTES = 512
SUMMARY_BYTES = 8 * 1024
MAX_DURATION_MS = 7 * 24 * 60 * 60 * 1000
DURATIONS = {"sync_ms", "prepare_ms", "build_ms", "probe_ms", "share_wait_ms", "combined_ms"}
# A hold runs several commands, whose times add up.
REPEATED = {"sync_ms", "prepare_ms", "build_ms", "combined_ms", "probe_ms", "share_wait_ms",
            "conditional_shares"}
CONDITIONAL_BLOCKERS = {"host_memory", "slice_memory", "pressure", "settling", "swap_unknown",
                        "memory_unavailable", "reservation"}
# A build's memory forecast and the peak it reached; a hold reports its largest.
BYTES = {"forecast_bytes", "peak_bytes"}
RUN_MARKERS = {"run_started_ns", "run_finished_ns"}
PACKAGE = re.compile(r"[a-zA-Z0-9_][a-zA-Z0-9_-]{0,63}")
VERSION = re.compile(r"[0-9][a-zA-Z0-9.+-]{0,47}")
STORE_OUTCOMES = {"hit", "miss", "kept", "refused"}
# The compiles of every slot, one line each: see `record_compile`.
COMPILES = "compiles.jsonl"
COMPILES_BYTES = 16 * 1024 * 1024
LANE = "CAGENTS_BUILD_LANE"
LANES = ("cli", "host", "ui", "cef")
MODES = {"test", "lib", "bin", "build-script", "proc-macro"}
POLL_SECONDS = 0.2
POLL_NS = int(POLL_SECONDS * 1_000_000_000)
PROC = Path("/proc")
LINKERS = {"ld", "ld.bfd", "ld.gold", "ld.lld", "ld64.lld", "rust-lld", "lld", "mold", "wasm-ld"}


def path_for(slot, generation):
    if not isinstance(generation, str) or not GENERATION.fullmatch(generation):
        raise ValueError("invalid lease timing generation")
    return Path(slot) / f"lease-phases-{generation}.jsonl"


def open_lease(slot, generation):
    """Create the journal while the owning lease holds the slot lock."""
    try:
        path = path_for(slot, generation)
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        os.close(fd)
    except (OSError, TypeError, ValueError):
        return None
    # An older gate or abrupt shutdown can leave the preceding journal behind.
    with contextlib.suppress(OSError):
        for old in path.parent.glob("lease-phases-*.jsonl"):
            if old != path and JOURNAL.fullmatch(old.name):
                with contextlib.suppress(OSError):
                    old.unlink()
    return path


def open_journal(path, flags):
    if not JOURNAL.fullmatch(Path(path).name):
        raise ValueError("invalid lease timing journal")
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid()
                or info.st_nlink != 1 or info.st_mode & 0o077):
            raise ValueError("lease timing journal is not private")
    except (OSError, ValueError):
        os.close(fd)
        raise
    return fd


def number(value):
    return type(value) in (int, float) and 0 <= value <= MAX_DURATION_MS and math.isfinite(value)


def valid(event, values):
    if event == "compiler":
        if len(values) != 5:
            return False
        crate, version, mode, elapsed, link = values
        return (isinstance(crate, str) and bool(PACKAGE.fullmatch(crate))
                and (version is None or isinstance(version, str) and bool(VERSION.fullmatch(version)))
                and isinstance(mode, str) and mode in MODES and number(elapsed)
                and (link is None or number(link) and 0 < link <= elapsed))
    if event == "unit_store":
        return (len(values) == 2 and isinstance(values[0], str) and values[0] in STORE_OUTCOMES
                and number(values[1]))
    if len(values) != 1:
        return False
    value = values[0]
    if event in DURATIONS:
        return number(value)
    if event == "conditional_shares":
        return type(value) is int and 0 <= value <= 1024
    if event == "conditional_blocker":
        return isinstance(value, str) and value in CONDITIONAL_BLOCKERS
    if event in BYTES:
        return type(value) is int and 0 < value <= 2**50
    if event in RUN_MARKERS:
        return type(value) is int and 0 <= value < 2**63
    if event == "status":
        return type(value) is int and -255 <= value <= 255
    if event == "probe_fresh":
        return value is True
    if event == "lane":
        return value in LANES
    return False


def record(path, event, *values):
    """Append one private record, skipping contention and I/O errors."""
    if not path or not isinstance(event, str) or not valid(event, values):
        return
    line = json.dumps((event, *values), separators=(",", ":")).encode() + b"\n"
    if len(line) > RECORD_BYTES:
        return
    with contextlib.suppress(OSError, TypeError, ValueError):
        fd = open_journal(path, os.O_WRONLY | os.O_APPEND)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            size = os.fstat(fd).st_size
            if size + len(line) > JOURNAL_BYTES or event in ("compiler", "unit_store") and size >= COMPILER_BYTES:
                return
            if os.write(fd, line) != len(line):
                os.ftruncate(fd, size)
        finally:
            os.close(fd)


def summarize(path):
    """Read a bounded journal into the optional fields of one holds.log row."""
    try:
        with os.fdopen(open_journal(path, os.O_RDONLY), "rb") as file:
            data = file.read(JOURNAL_BYTES + 1)
    except (OSError, TypeError, ValueError):
        return None
    if not data or len(data) > JOURNAL_BYTES:
        return None
    summary = {"version": 1}
    run = {}
    groups = {}
    blockers = set()
    lanes = set()
    for line in data.splitlines():
        if not line or len(line) > RECORD_BYTES:
            continue
        try:
            event, *values = json.loads(line)
        except (ValueError, TypeError, RecursionError):
            continue
        if not isinstance(event, str) or not valid(event, values):
            continue
        if event == "compiler":
            crate, version, mode, elapsed, link = values
            group = groups.setdefault((crate, version, mode), {
                "crate": crate, "version": version, "mode": mode, "units": 0, "rustc_ms": 0,
            })
            group["units"] += 1
            group["rustc_ms"] += elapsed
            if link is not None:
                group["link_sample_lower_bound_ms"] = group.get("link_sample_lower_bound_ms", 0) + link
                group["link_sampled_units"] = group.get("link_sampled_units", 0) + 1
        elif event == "unit_store":
            outcome, elapsed = values
            store = summary.setdefault("unit_store", {})
            store[outcome] = store.get(outcome, 0) + 1
            store["ms"] = store.get("ms", 0) + elapsed
        elif event in RUN_MARKERS:
            run[event] = values[0]
            start, finish = run.get("run_started_ns"), run.get("run_finished_ns")
            if start is not None and finish is not None and start <= finish:
                run.clear()
                duration = summary.get("run_ms", 0) + (finish - start) // 1_000_000
                if number(duration):
                    summary["run_ms"] = duration
        elif event == "conditional_blocker":
            blockers.add(values[0])
        elif event == "lane":
            lanes.add(values[0])
            run.clear()  # Another command, whether or not the last one's tests ended.
        elif event in REPEATED:
            summary[event] = summary.get(event, 0) + values[0]
        elif event in BYTES:
            summary[event] = max(summary.get(event, 0), values[0])
        else:
            summary[event] = values[0]
    if blockers:
        summary["conditional_blockers"] = sorted(blockers)
    if lanes:
        summary["lanes"] = sorted(lanes)
    if len(data) >= COMPILER_BYTES:
        summary["journal_full"] = True
    if groups:
        total_units = sum(group["units"] for group in groups.values())
        compiler = {"groups": [], "units": total_units,
                    "rustc_ms": sum(group["rustc_ms"] for group in groups.values()),
                    "omitted_groups": len(groups), "omitted_units": total_units}
        summary["compiler"] = compiler
        for group in sorted(groups.values(), key=lambda group: -group["rustc_ms"]):
            compiler["groups"].append(group)
            compiler["omitted_groups"] -= 1
            compiler["omitted_units"] -= group["units"]
            if len(json.dumps(summary)) > SUMMARY_BYTES:
                compiler["groups"].pop()
                compiler["omitted_groups"] += 1
                compiler["omitted_units"] += group["units"]
                break
    return summary if len(summary) > 1 else None


def lane(arguments):
    """The lane a Cargo command builds, as scripts/cargo-gate tells it, and
    apart from those the browser host, which the gate counts as `cli`."""
    found, selecting = "cli", False
    for argument in arguments:
        if argument == "--":
            break
        name, equal, value = argument.partition("=")
        if selecting:
            names = argument
        elif argument == "--all-features":
            names = "ui"
        elif equal and name in ("--features", "--bin", "--package"):
            names = value
        elif argument[:2] in ("-F", "-p") and len(argument) > 2:
            names = argument[2:]
        else:
            names = ""
        selecting = not selecting and argument in ("--features", "-F", "--bin", "--package", "-p")
        for name in re.split(r"[,\s]+", names):
            if name == "cagents-browser":
                return "cef"
            if name.rpartition("/")[2] == "ui" or name.startswith("cagents-ui"):
                return "ui"
            if name.rpartition("/")[2] == "host" or name in (
                    "cagentsd", "cagents-host", "cagents-daemon-process", "cagents-chat-host", "cagents-terminal-host"):
                found = "host"
    return found


def record_compile(slot, row):
    """Adds one compile to the record all slots share. Once it is full, it
    takes the place of the one before it."""
    path = Path(slot).parent / COMPILES
    line = json.dumps(row, separators=(",", ":")).encode() + b"\n"
    with contextlib.suppress(OSError):
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)
        try:
            os.write(fd, line)
        finally:
            os.close(fd)
        if os.stat(path).st_size >= COMPILES_BYTES:
            with open(path.with_name(COMPILES + ".lock"), "a") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                # Another slot may just have done it.
                if os.stat(path).st_size >= COMPILES_BYTES:
                    os.replace(path, path.with_name(COMPILES + ".old"))


def option(arguments, name):
    for index, argument in enumerate(arguments):
        if argument.startswith(name + "="):
            return argument[len(name) + 1:]
        if argument == name and len(arguments) > index + 1:
            return arguments[index + 1]
    return ""


def unit_for(arguments):
    crate_name = option(arguments, "--crate-name")
    if not PACKAGE.fullmatch(crate_name) or "--print" in arguments or any(
            argument.startswith("--print=") for argument in arguments):
        return None
    package = os.getenv("CARGO_PKG_NAME", crate_name)
    if not PACKAGE.fullmatch(package):
        return None
    version = os.getenv("CARGO_PKG_VERSION", "")
    version = version if VERSION.fullmatch(version) else None
    crate_types = set(option(arguments, "--crate-type").split(","))
    if "--test" in arguments:
        mode = "test"
    elif crate_name == "build_script_build":
        mode = "build-script"
    elif "bin" in crate_types:
        mode = "bin"
    elif "proc-macro" in crate_types:
        mode = "proc-macro"
    else:
        mode = "lib"
    emit = option(arguments, "--emit")
    can_link = (not emit or any(part.partition("=")[0] == "link" for part in emit.split(",")))
    native_link = can_link and (mode != "lib" or bool(crate_types & {"dylib", "cdylib"}))
    return package, version, mode, native_link


def process_state(pid):
    """Read Linux proc state, parent and start tick without persisting identity."""
    with contextlib.suppress(OSError, ValueError, IndexError):
        with (PROC / str(pid) / "stat").open("rb") as file:
            raw = file.read(1024)
        _, separator, name = raw.partition(b" (")
        if not separator:
            return None
        name, suffix = name.rsplit(b") ", 1)
        state, parent, *fields = suffix.split()
        if state not in (b"Z", b"X"):
            return name.decode("ascii", errors="replace"), int(parent), int(fields[17])
    return None


def linker_sample(pid, start_tick):
    """Scan a bounded part of this compiler's child tree from procfs."""
    root = process_state(pid)
    if root is None or root[2] != start_tick:
        return None
    found = set()
    seen = {pid}
    pending = [(pid, 0)]
    tasks_left = 96
    deadline = time.monotonic_ns() + 20_000_000
    while pending and tasks_left and time.monotonic_ns() < deadline:
        parent, depth = pending.pop()
        with contextlib.suppress(OSError):
            with os.scandir(PROC / str(parent) / "task") as tasks:
                for task in tasks:
                    if tasks_left == 0 or time.monotonic_ns() >= deadline:
                        break
                    tasks_left -= 1
                    try:
                        with open(os.path.join(task.path, "children"), "rb") as file:
                            data = file.read(1024)
                    except OSError:
                        continue
                    if not data:
                        continue
                    # If bounded read cut a PID short, keep only complete tokens.
                    if len(data) == 1024:
                        data = data[:data.rfind(b" ") + 1]
                    for child in data.split():
                        if not child.isdigit() or len(seen) >= 64:
                            break
                        child = int(child)
                        if child in seen:
                            continue
                        seen.add(child)
                        state = process_state(child)
                        if state is None or state[1] != parent:
                            continue
                        if state[0] in LINKERS:
                            found.add((child, state[2]))
                        elif depth < 3:
                            pending.append((child, depth + 1))
    return found


def observe_linkers(pid, stop, elapsed):
    root = process_state(pid)
    if root is None:
        return
    previous = set()
    previous_finished = 0
    while not stop.is_set():
        started = time.monotonic_ns()
        found = linker_sample(pid, root[2])
        finished = time.monotonic_ns()
        if found is None:
            return
        # Count only the gap between two scans that saw the same live linker.
        # Its observation can fall anywhere inside either scan.
        if found & previous:
            elapsed[0] += min(POLL_NS, started - previous_finished)
        previous, previous_finished = found, finished
        stop.wait(POLL_SECONDS)


@contextlib.contextmanager
def compiler_unit(path, process, arguments, started_ns):
    """Observe one rustc process without altering its command or diagnostics."""
    unit = unit_for(arguments) if path and type(started_ns) is int else None
    if unit is None:
        yield
        return
    package, version, mode, native_link = unit
    stop = threading.Event()
    sample = [0]
    sampler = None
    if native_link and hasattr(process, "pid"):
        try:
            sampler = threading.Thread(target=observe_linkers, args=(process.pid, stop, sample), daemon=True)
            sampler.start()
        except (RuntimeError, OSError):
            sampler = None
    try:
        yield
    finally:
        ended_ns = time.monotonic_ns()
        stop.set()
        if sampler is not None:
            # A retry can fork with preexec_fn. Finish the bounded procfs
            # scan before leaving any thread in the compiler wrapper.
            sampler.join()
        if process.returncode is not None:
            elapsed = (ended_ns - started_ns) // 1_000_000
            link = min(elapsed, sample[0] // 1_000_000) or None
            record(path, "compiler", package, version, mode, elapsed, link)
