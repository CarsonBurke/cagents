#!/usr/bin/python3
"""Summarizes a `--ui-trace` log by the `== mark NAME` lines a scene wrote.

usage: summary.py LOG

For each mark: the UI thread's CPU, where the mark recorded it, and the share
the trace accounts for, which leaves out presentation; the frames presented a
second, the longest single step, the key latencies, and the phases that took
the most. The trace reports every five seconds, on the seconds before it, so
the first report under a mark is mostly the step before and is left out: a mark
needs to last well over ten seconds. Slow calls, key latencies and the CPU are
the mark's own from its start.
"""

import math
import re
import sys

REPORT = re.compile(r"ui-trace ([\d.]+)s: busy (\d+) ms")
PHASE = re.compile(r"\| (\w+) ([\d.]+) ms n=(\d+) max ([\d.]+) ms")
FRAMES = re.compile(r"ui-trace   Frames n=(\d+) work p50 [\d.]+ p95 ([\d.]+)")
SLOW = re.compile(r"ui-trace slow (.+) ([\d.]+) ms")
MISSED = re.compile(r"ui-trace keys missed a frame (\d+)")
KEY = re.compile(r"ui-trace latency key press queued ([\d.]+) ms")


def percentile(values, share):
    """The nearest-rank percentile of sorted values, as the trace takes its own."""
    return values[max(math.ceil(len(values) * share), 1) - 1]


class Mark:
    def __init__(self, name, *clocks):
        self.name = name
        self.at, self.cpu = (int(clock) for clock in clocks) if len(clocks) == 2 else (None, None)
        self.share = None
        # Reports begun so far; the first belongs to the mark before.
        self.reports = 0 if clocks else 1
        self.seconds = self.busy = 0.0
        self.frames = 0
        self.work = []
        self.phases = {}
        self.slow = []
        self.keys = []
        self.missed = 0

    def read(self, line):
        if found := REPORT.search(line):
            self.reports += 1
            if self.reports == 1:
                return
            self.seconds += float(found[1])
            self.busy += float(found[2])
            for phase, total, count, longest in PHASE.findall(line):
                known = self.phases.setdefault(phase, [0.0, 0, 0.0])
                known[0] += float(total)
                known[1] += int(count)
                known[2] = max(known[2], float(longest))
        elif (found := FRAMES.search(line)) and self.reports > 1:
            self.frames += int(found[1])
            self.work.append(float(found[2]))
        elif found := SLOW.search(line):
            self.slow.append((float(found[2]), found[1]))
        elif found := KEY.search(line):
            self.keys.append(float(found[1]))
        elif found := MISSED.search(line):
            self.missed += int(found[1])

    def report(self):
        cpu = "" if self.share is None else f"UI thread {self.share:.0%} CPU, "
        if self.seconds:
            lines = [f"{self.name}: {cpu}traced {self.busy / self.seconds / 10:.0f}% of {self.seconds:.0f} s, "
                     f"{self.frames / self.seconds:.1f} frames/s, worst window's p95 frame work "
                     f"{max(self.work, default=0):.0f} ms"]
        else:
            lines = [f"{self.name}: {cpu}no trace report of its own; the UI drew nothing or the mark was too short"]
        for phase, (total, count, longest) in sorted(self.phases.items(), key=lambda item: -item[1][0])[:6]:
            lines.append(f"    {phase:<13}{total / self.seconds:7.1f} ms/s  {count / self.seconds:6.1f}/s  longest {longest:.1f} ms")
        lines += [f"    slow {ms:.1f} ms  {label}" for ms, label in sorted(self.slow, reverse=True)[:5]]
        if self.keys:
            keys = sorted(self.keys)
            lines.append(f"    key to frame p50 {percentile(keys, 0.5):.0f} ms, "
                         f"p95 {percentile(keys, 0.95):.0f} ms, longest {keys[-1]:.0f} ms, n={len(keys)}, "
                         f"{self.missed} arrived with a frame that didn't show them")
        return "\n".join(lines)


def main():
    marks = [Mark("startup")]
    with open(sys.argv[1], errors="replace") as log:
        for line in log:
            if line.startswith("== mark "):
                marks.append(Mark(*line.split()[2:]))
            else:
                marks[-1].read(line)
    for mark, after in zip(marks, marks[1:]):
        if mark.cpu is not None and after.cpu is not None:
            mark.share = (after.cpu - mark.cpu) / (after.at - mark.at)
    # A mark that only ends the one before it saw nothing.
    print("\n".join(mark.report() for mark in marks
                    if mark.share is not None or mark.seconds or mark.slow or mark.keys))


if __name__ == "__main__":
    main()
