#!/usr/bin/python3
"""Summarizes a `--ui-trace` log by the `== mark NAME` lines a scene wrote.

usage: summary.py LOG

For each mark: the UI thread's CPU, where the mark recorded it, and the share
the trace accounts for, which leaves out presentation; the frames presented a
second, the longest single step, the key latencies, and the phases that took
the most. The trace reports every five seconds, so a report counts toward the
mark it was printed under, and a mark needs to last longer than that.
"""

import re
import sys

REPORT = re.compile(r"ui-trace ([\d.]+)s: busy (\d+) ms")
PHASE = re.compile(r"\| (\w+) ([\d.]+) ms n=(\d+) max ([\d.]+) ms")
FRAMES = re.compile(r"ui-trace   Frames n=(\d+) work p50 [\d.]+ p95 ([\d.]+)")
SLOW = re.compile(r"ui-trace slow (.+) ([\d.]+) ms")
KEY = re.compile(r"ui-trace latency key press queued ([\d.]+) ms")


class Mark:
    def __init__(self, name, *clocks):
        self.name = name
        self.at, self.cpu = (int(clock) for clock in clocks) if len(clocks) == 2 else (None, None)
        self.share = None
        self.seconds = self.busy = 0.0
        self.frames = 0
        self.work = []
        self.phases = {}
        self.slow = []
        self.keys = []

    def read(self, line):
        if found := REPORT.search(line):
            self.seconds += float(found[1])
            self.busy += float(found[2])
            for phase, total, count, longest in PHASE.findall(line):
                known = self.phases.setdefault(phase, [0.0, 0, 0.0])
                known[0] += float(total)
                known[1] += int(count)
                known[2] = max(known[2], float(longest))
        elif found := FRAMES.search(line):
            self.frames += int(found[1])
            self.work.append(float(found[2]))
        elif found := SLOW.search(line):
            self.slow.append((float(found[2]), found[1]))
        elif found := KEY.search(line):
            self.keys.append(float(found[1]))

    def report(self):
        if not self.seconds:
            return f"{self.name}: no report; the UI drew nothing or the mark was too short"
        cpu = "" if self.share is None else f"UI thread {self.share:.0%} CPU, "
        lines = [f"{self.name}: {cpu}traced {self.busy / self.seconds / 10:.0f}% of {self.seconds:.0f} s, "
                 f"{self.frames / self.seconds:.1f} frames/s, worst window's p95 frame work "
                 f"{max(self.work, default=0):.0f} ms"]
        for phase, (total, count, longest) in sorted(self.phases.items(), key=lambda item: -item[1][0])[:6]:
            lines.append(f"    {phase:<13}{total / self.seconds:7.1f} ms/s  {count / self.seconds:6.1f}/s  longest {longest:.1f} ms")
        lines += [f"    slow {ms:.1f} ms  {label}" for ms, label in sorted(self.slow, reverse=True)[:5]]
        if self.keys:
            keys = sorted(self.keys)
            lines.append(f"    key to frame p50 {keys[len(keys) // 2]:.0f} ms, "
                         f"p95 {keys[int(len(keys) * 0.95)]:.0f} ms, longest {keys[-1]:.0f} ms, n={len(keys)}")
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
    print("\n".join(mark.report() for mark in marks))


if __name__ == "__main__":
    main()
