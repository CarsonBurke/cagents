"""Count the tests a `cargo test` ran from what its test programs print, and
find the names given to it that match none.

libtest passes when a name matches nothing, so a mistyped one, or a test that
the chosen features leave out, looks like a pass. Cargo itself refuses a target,
such as `--test NAME`, that doesn't exist, but not one without tests.

This module uses only the standard library.
"""

import re

RESULT = re.compile(rb"^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; (\d+) filtered out")
TEST = re.compile(rb"^test (\S.*?)(?: - should panic)? \.\.\. (ignored\b)?")
COLOUR = re.compile(rb"\x1b\[[0-9;]*m")
# The options that take the next word, of `cargo test` and of a test program.
CARGO_VALUED = {"-p", "--package", "--exclude", "-F", "--features", "--test", "--bin", "--example", "--bench",
                "--target", "--target-dir", "--manifest-path", "--lockfile-path", "--profile", "-j", "--jobs",
                "--color", "--config", "-Z", "-C", "--message-format"}
HARNESS_VALUED = {"--test-threads", "--skip", "--logfile", "--format", "--color", "--shuffle-seed", "-Z"}


def positional(words, valued):
    found, words = [], iter(words)
    for word in words:
        if word in valued:
            next(words, None)
        elif not word.startswith("-"):
            found.append(word)
    return found


def names_in(arguments):
    """The test names that ARGUMENTS, those after `cargo test`, select, and
    whether they must match whole."""
    split = arguments.index("--") if "--" in arguments else len(arguments)
    harness = arguments[split + 1:]
    return positional(arguments[:split], CARGO_VALUED) + positional(harness, HARNESS_VALUED), "--exact" in harness


class Count:
    def __init__(self):
        self.programs = self.passed = self.failed = self.ignored = self.filtered = 0
        self.seen = {}  # Each test's name: whether it was only ignored.

    def read(self, line):
        """Take in LINE, bytes that a program printed."""
        line = COLOUR.sub(b"", line)
        if match := TEST.match(line):
            name = match[1].decode(errors="replace")
            self.seen[name] = bool(match[2]) and self.seen.get(name, True)
        elif match := RESULT.match(line):
            passed, failed, ignored, filtered = map(int, match.groups())
            self.programs += 1
            self.passed += passed
            self.failed += failed
            self.ignored += ignored
            self.filtered += filtered

    @property
    def ran(self):
        return self.passed + self.failed

    def summary(self):
        return (f"{self.ran} test{'s' * (self.ran != 1)} ran: {self.passed} passed, {self.failed} failed "
                f"({self.ignored} ignored, {self.filtered} filtered out)")

    def missing(self, names, exact):
        """Why this run is no pass though nothing failed, or None. NAMES are
        those given, which match whole if EXACT."""
        if not self.programs:
            return None  # Only built or listed, or a program with its own way of reporting.
        if not self.ran:
            chosen = ", ".join(names)
            if self.ignored:
                return (f"no test ran: {chosen or 'the selection'} matches only ignored tests, "
                        "which `-- --ignored` runs")
            return f"no test ran: {chosen} matches none" if names else "no test ran: what was chosen has no tests"
        # One name matched what ran. Of several, quiet programs, and tests printing
        # over their own lines, name too few to tell.
        if len(names) < 2 or len(self.seen) < self.ran + self.ignored:
            return None
        idle = [name for name in names
                if all(ignored for test, ignored in self.seen.items() if (test == name if exact else name in test))]
        return f"no test ran for {', '.join(idle)}" if idle else None
