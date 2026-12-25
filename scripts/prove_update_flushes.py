"""Count what a switch waits for: flushes to disk, and looks through every process of the computer."""

from __future__ import annotations

from collections import Counter
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import time

FLUSHES = ("fsync", "fdatasync", "syncfs")
# "PID<command> TIME call(...) = 0 <SECONDS>", and the two halves of a call another thread's came between.
LINE = re.compile(r"(\d+)(?:<[^>]*>)? +(\d+\.\d+) (.*)")
RESUMED = re.compile(r"<\.\.\. \w+ resumed>(.*)")
TOOK = re.compile(r"<(\d+\.\d+)>$")
PATH = re.compile(r"\(\d+<([^>]*)>")


def calls_of(lines):
    """(began at, seconds, name, path) of each flush in strace's lines, and of the last call for each folder read."""
    begun = {}
    for line in lines:
        if not (match := LINE.match(line)):
            continue
        thread, at, call = match[1], float(match[2]), match[3].rstrip()
        if call.endswith("<unfinished ...>"):
            begun[thread] = (at, call)
            continue
        if resumed := RESUMED.match(call):
            if thread not in begun:
                continue
            at, first = begun.pop(thread)
            call = first.removesuffix("<unfinished ...>") + resumed[1]
        took, path = TOOK.search(call), PATH.search(call)
        name = call.split("(")[0]
        # A folder is read in several calls, and the one that returns nothing ends it.
        if took and path and (name in FLUSHES or " = 0 <" in call):
            yield at, float(took[1]), name, path[1]


def short(path, root):
    """The path without what differs from chat to chat."""
    path = path.removeprefix(f"{root}/")
    path = re.sub(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "ID", path)
    path = re.sub(r"[0-9a-f]{16,}", "HASH", path)
    return re.sub(r"\.tmp[A-Za-z0-9]{6}\b|\d{2,}", "N", path)


def summary(calls, root, began, ended):
    """What happened between two times: how many flushes, how long they took, of what, and the looks at /proc."""
    flushes, seconds, looks = Counter(), 0.0, 0
    for at, took, name, path in calls:
        if not began <= at <= ended:
            continue
        if name in FLUSHES:
            flushes[short(path, root)] += 1
            seconds += took
        elif path == "/proc":
            looks += 1
    return {"count": sum(flushes.values()), "ms": round(seconds * 1000.0, 1), "of": dict(flushes.most_common(20)),
            "looks_through_processes": looks}


def cant_trace():
    """Why strace can't watch a process that this one didn't start, or None."""
    if sys.platform == "darwin":
        return "strace and /proc are Linux-only; --flushes is unsupported on macOS"
    if not shutil.which("strace"):
        return "strace isn't installed"
    try:
        scope = int(Path("/proc/sys/kernel/yama/ptrace_scope").read_text())
    except (OSError, ValueError):
        return None
    return f"strace may only watch what it started here (kernel.yama.ptrace_scope={scope})" if scope else None


class Trace:
    """strace on some processes and all they start, as long as it is entered. It slows them."""

    def __init__(self, path, pids):
        self.path = Path(path)
        self.pids = pids
        self.tracer = None

    def __enter__(self):
        complaints = self.path.with_name(f"{self.path.name}.err")
        with complaints.open("w") as said:
            self.tracer = self.attach(said)
        deadline = time.monotonic() + 20.0
        while not all(self.is_traced(pid) for pid in self.pids):
            if self.tracer.poll() is not None or time.monotonic() > deadline:
                self.__exit__()
                raise RuntimeError(f"strace didn't attach to the service: {complaints.read_text().strip()[-300:]}")
            time.sleep(0.02)
        return self

    def attach(self, complaints):
        return subprocess.Popen(
            ["strace", "-f", "-q", "-y", "-ttt", "-T", "-s", "0", "-e", f"trace={','.join(FLUSHES)},getdents64",
             "-o", str(self.path), "-p", ",".join(str(pid) for pid in self.pids)],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=complaints)

    def is_traced(self, pid):
        try:
            return f"\nTracerPid:\t{self.tracer.pid}\n" in Path(f"/proc/{pid}/status").read_text(encoding="utf-8")
        except OSError:
            return not os.path.exists(f"/proc/{pid}")

    def __exit__(self, *_):
        if self.tracer.poll() is None:
            self.tracer.send_signal(signal.SIGINT)  # lets go of all of them
        self.tracer.wait(timeout=30)

    def calls(self):
        with self.path.open(encoding="utf-8", errors="replace") as lines:
            return list(calls_of(lines))
