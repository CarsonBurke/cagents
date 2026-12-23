#!/usr/bin/python3
"""Summarizes what busy-workspace-scene.sh measured on one side.

usage: summary.py LOGS SIDE

For each part of the scene: the times the UI trace logged, by what they time,
and the longest single steps. Then what the daemon did at rest, a minute, and
the memory samples.
"""

import collections
from pathlib import Path
import re
import statistics
import sys

STARTUP = re.compile(r"ui-trace startup (.+) ([\d.]+) ms")
LATENCY = re.compile(r"ui-trace latency (.+) ([\d.]+) ms")
SLOW = re.compile(r"ui-trace slow (.+) ([\d.]+) ms")
IDLE = re.compile(r"^\d+ +[\d:.]+ (\w+)\((.*)")


def times(values):
    return (f"median {statistics.median(values):6.0f}  longest {max(values):6.0f} ms  n={len(values)}")


def trace(log):
    # Each launch gives its own times: the first and last of each kind.
    parts = collections.defaultdict(lambda: collections.defaultdict(list))
    slow = collections.defaultdict(lambda: collections.defaultdict(list))
    launch = {}
    part = "before"

    def launched():
        for label, seen in launch.items():
            parts["launch"][label].append(seen[0])
            if len(seen) > 1:
                parts["launch"][f"{label}, the last of {len(seen)}"].append(seen[-1])
        launch.clear()

    for line in log.open(errors="replace"):
        if line.startswith("== mark "):
            launched()
            part = line.split()[2]
        elif found := STARTUP.search(line):
            if part == "launch":
                launch.setdefault(found[1], []).append(float(found[2]))
        elif found := LATENCY.search(line):
            parts[part][found[1]].append(float(found[2]))
        elif found := SLOW.search(line):
            slow[part][found[1]].append(float(found[2]))
    launched()
    for part in (name for name in parts if name not in ("before", "end")):
        print(f"{part}:")
        for label, values in sorted(parts[part].items(), key=lambda item: statistics.median(item[1])):
            print(f"    {label:<44} {times(values)}")
        for label, values in sorted(slow[part].items(), key=lambda item: -sum(item[1]))[:10]:
            print(f"    slow {label[:90]:<92} {times(values)}")


def idle(logs, side):
    wakeups = logs / f"idle-{side}-wakeups.txt"
    calls = logs / f"idle-{side}-calls.txt"
    if wakeups.exists():
        print("daemon at rest:")
        print("".join(f"    {line}" for line in wakeups.read_text().splitlines(True)[:30]))
    if not calls.exists():
        return
    counts = collections.Counter()
    what = collections.defaultdict(collections.Counter)
    first = last = None
    for line in calls.open(errors="replace"):
        found = IDLE.match(line)
        if not found:
            continue
        clock = [float(value) for value in line.split()[1].split(":")]
        last = clock[0] * 3600 + clock[1] * 60 + clock[2]
        first = last if first is None else first
        call, rest = found.groups()
        counts[call] += 1
        if call == "execve":
            name = " ".join(re.findall(r'"([^"]*)"', rest)[1:6])
        elif named := re.search(r'<([^>]*)>|"([^"]*)"', rest):
            name = named[1] or named[2]
        else:
            continue
        what[call][re.sub(r"\d{2,}|[0-9a-f]{8,}[-0-9a-f]*", "N", name)] += 1
    minutes = max((last or 0) - (first or 0), 1) / 60
    for call, count in counts.most_common():
        print(f"    {call:<12} {count / minutes:8.0f} a minute")
        for name, times_ in what[call].most_common(8):
            print(f"        {times_ / minutes:7.0f}  {name[:120]}")


def memory(path):
    samples = collections.defaultdict(list)
    for line in path.read_text().splitlines():
        minute, program, *values = line.split("\t")
        samples[program].append((int(minute), *(int(value) / 1024 for value in values)))
    for program, rows in samples.items():
        print(f"{program}: minute, resident, proportional, anonymous, swapped, MiB")
        for row in rows[:: max(len(rows) // 8, 1)]:
            print("    {:4d}  {:7.0f} {:7.0f} {:7.0f} {:7.0f}".format(*row))


def main():
    logs, side = Path(sys.argv[1]), sys.argv[2]
    trace(logs / f"ui-{side}.log")
    idle(logs, side)
    if (path := logs / f"memory-{side}.tsv").exists():
        memory(path)


if __name__ == "__main__":
    main()
