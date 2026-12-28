#!/usr/bin/python3
"""Contract tests for scripts/native_slots.py: arrival order, release and cancellation."""
import contextlib
import fcntl
import os
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time
import unittest
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parent.parent
SCRIPT = REPOSITORY / "scripts" / "native_slots.py"
# Bounds only a hang: a passing wait returns as soon as its event happens.
HANG_GUARD = 60

# Takes a slot on descriptors this shell owns, as native-evidence does, then
# reports which one and keeps it until its stdin closes.
TAKER = r"""
import os, subprocess, sys
lock, wait = sys.argv[1], sys.argv[2]
count = int(subprocess.run([sys.executable, "-I", sys.argv[3], "count"], capture_output=True,
                           text=True, check=True).stdout)
queue = os.open(lock + ".queue", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
slots = [os.open(lock if index == 0 else f"{lock}.{index}", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
         for index in range(count)]
arguments = ["--queue-fd", str(queue)]
for descriptor in slots:
    arguments += ["--slot-fd", str(descriptor)]
if wait != "forever":
    arguments += ["--wait", wait]
taken = subprocess.run([sys.executable, "-I", sys.argv[3], "acquire", *arguments, "--parent-pid", str(os.getpid())],
                       pass_fds=(queue, *slots), capture_output=True, text=True)
os.close(queue)
if taken.returncode:
    print(f"status {taken.returncode}", flush=True)
    sys.exit(0)
index = int(taken.stdout)
for position, descriptor in enumerate(slots):
    if position != index:
        os.close(descriptor)
print(f"slot {index}", flush=True)
sys.stdin.read()
"""


def held(path: Path) -> bool:
    with path.open("a") as probe:
        try:
            fcntl.flock(probe, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        fcntl.flock(probe, fcntl.LOCK_UN)
    return False


class NativeSlots(unittest.TestCase):
    def setUp(self) -> None:
        self.directory = tempfile.TemporaryDirectory(prefix="native-slots-", dir="/var/tmp")
        self.addCleanup(self.directory.cleanup)
        self.lock = Path(self.directory.name) / "native.lock"
        self.takers: list[subprocess.Popen] = []
        self.addCleanup(self.end_takers)

    def end_takers(self) -> None:
        for taker in self.takers:
            if taker.poll() is None:
                taker.kill()
            taker.wait()
            for stream in (taker.stdin, taker.stdout):
                stream.close()

    def take(self, slots: int, wait: str = "forever") -> subprocess.Popen:
        taker = subprocess.Popen(
            [sys.executable, "-I", "-c", TAKER, str(self.lock), wait, str(SCRIPT)],
            env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_SLOTS": str(slots)},
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.takers.append(taker)
        return taker

    def outcome(self, taker: subprocess.Popen) -> str:
        return taker.stdout.readline().strip()

    def release(self, taker: subprocess.Popen) -> None:
        taker.stdin.close()
        taker.wait(timeout=HANG_GUARD)

    def slot(self, index: int) -> Path:
        return self.lock if index == 0 else Path(f"{self.lock}.{index}")

    def queued(self, count: int) -> None:
        """Waits until `count` requests wait for this test's lock files."""
        deadline = time.monotonic() + HANG_GUARD
        while time.monotonic() < deadline:
            inodes = set()
            for path in (self.lock, Path(f"{self.lock}.queue"), Path(f"{self.lock}.1"), Path(f"{self.lock}.2")):
                try:
                    inodes.add(str(path.stat().st_ino))
                except FileNotFoundError:
                    pass
            waiting = [line for line in Path("/proc/locks").read_text().splitlines()
                       if "->" in line and "FLOCK" in line and line.split()[-3].rsplit(":", 1)[-1] in inodes]
            if len(waiting) >= count:
                return
            time.sleep(0.02)
        self.fail(f"{count} waiters never queued")

    def pending(self, taker: subprocess.Popen) -> bool:
        """Whether the taker is still waiting, without blocking on it."""
        return not select.select([taker.stdout], [], [], 0.5)[0]

    def test_sessions_fill_separate_slots_until_none_is_free(self) -> None:
        first, second = self.take(2), self.take(2)
        self.assertEqual({self.outcome(first), self.outcome(second)}, {"slot 0", "slot 1"})
        self.assertTrue(held(self.slot(0)) and held(self.slot(1)))
        self.assertFalse(held(Path(f"{self.lock}.queue")))
        busy = self.take(2, wait="0")
        self.assertEqual(self.outcome(busy), "status 69")
        self.release(first)
        self.assertEqual(self.outcome(self.take(2, wait="0"))[:5], "slot ")

    def test_waiters_take_freed_slots_in_the_order_they_arrived(self) -> None:
        holders = [self.take(2), self.take(2)]
        self.assertEqual(sorted(self.outcome(holder) for holder in holders), ["slot 0", "slot 1"])
        # The first waits at the head, for slot 0 and polling slot 1; the
        # second waits behind it in the queue.
        first = self.take(2)
        self.queued(1)
        second = self.take(2)
        self.queued(2)
        # Whichever slot frees, only the head may take it.
        self.release(holders[1])
        self.assertTrue(self.outcome(first).startswith("slot "))
        self.assertTrue(self.pending(second))
        self.release(holders[0])
        self.assertTrue(self.outcome(second).startswith("slot "))

    def test_an_older_tool_waiting_on_slot_zero_shares_its_line(self) -> None:
        holder = self.take(1)
        self.assertEqual(self.outcome(holder), "slot 0")
        older = subprocess.Popen(["flock", str(self.lock), "-c", "echo older; read line"],
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.takers.append(older)
        self.queued(1)
        newer = self.take(1)
        self.queued(2)
        self.release(holder)
        # Both wait in the kernel's line for slot 0 and take it in turn;
        # neither retries past the other. Whichever reports first holds it.
        ready, _, _ = select.select([older.stdout, newer.stdout], [], [], HANG_GUARD)
        self.assertTrue(ready, "neither waiter took the freed slot")
        if older.stdout not in ready:
            self.assertEqual(self.outcome(newer), "slot 0")
            self.assertTrue(self.pending(older))
            self.release(newer)
            self.assertEqual(older.stdout.readline().strip(), "older")
        else:
            self.assertEqual(older.stdout.readline().strip(), "older")
            self.assertTrue(self.pending(newer))
            older.stdin.close()
            older.wait(timeout=HANG_GUARD)
            self.assertEqual(self.outcome(newer), "slot 0")

    def test_checkouts_with_three_and_five_slots_share_one_line(self) -> None:
        # The first three fill the slots both know, whichever they are from.
        # One at a time: a newer one that met another in line would take slot 3.
        shared = []
        for index, slots in enumerate((3, 5, 3)):
            shared.append(self.take(slots))
            self.assertEqual(self.outcome(shared[-1]), f"slot {index}")
        # An older checkout at the head doesn't hide the newer slots.
        older = self.take(3)
        self.queued(1)
        newer = [self.take(5), self.take(5)]
        self.assertEqual({self.outcome(taker) for taker in newer}, {"slot 3", "slot 4"})
        self.assertTrue(self.pending(older))
        # With all five held, a newer slot goes to a waiter that knows it, and
        # a shared one to the head.
        behind = self.take(5)
        self.queued(2)
        self.release(newer[0])
        self.assertIn(self.outcome(behind), {"slot 3", "slot 4"})
        self.assertTrue(self.pending(older))
        last = self.take(5)
        self.queued(2)
        self.release(shared[0])
        self.assertIn(self.outcome(older), {"slot 0", "slot 1", "slot 2"})
        self.assertTrue(self.pending(last))
        self.assertEqual(self.outcome(self.take(5, wait="0")), "status 69")
        self.release(shared[1])
        self.assertIn(self.outcome(last), {"slot 0", "slot 1", "slot 2"})
        self.assertFalse(held(Path(f"{self.lock}.queue")))

    def test_a_wait_that_runs_out_leaves_no_slot_or_queue_held(self) -> None:
        holder = self.take(2)
        other = self.take(2)
        self.outcome(holder)
        self.outcome(other)
        late = self.take(2, wait="1")
        self.assertEqual(self.outcome(late), "status 69")
        self.release(holder)
        self.release(other)
        for path in (self.slot(0), self.slot(1), Path(f"{self.lock}.queue")):
            self.assertFalse(held(path), path)

    def test_a_cancelled_waiter_cannot_take_a_slot_later(self) -> None:
        holder = self.take(1)
        self.assertEqual(self.outcome(holder), "slot 0")
        queue = os.open(f"{self.lock}.queue", os.O_WRONLY | os.O_APPEND)
        slot = os.open(self.lock, os.O_WRONLY | os.O_APPEND)
        try:
            waiter = subprocess.Popen(
                [sys.executable, "-I", str(SCRIPT), "acquire", "--queue-fd", str(queue), "--slot-fd", str(slot),
                 "--parent-pid", str(os.getpid())],
                env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_SLOTS": "1"},
                pass_fds=(queue, slot), stdout=subprocess.PIPE, text=True)
            self.queued(1)
            waiter.send_signal(signal.SIGTERM)
            self.assertEqual(waiter.wait(timeout=HANG_GUARD), 128 + signal.SIGTERM)
            waiter.stdout.close()
            self.release(holder)
            time.sleep(0.5)
            # Neither this process's open files nor anything else took it.
            self.assertFalse(held(self.lock))
            self.assertFalse(held(Path(f"{self.lock}.queue")))
        finally:
            os.close(queue)
            os.close(slot)

    def test_a_waiter_whose_caller_is_gone_gives_up(self) -> None:
        queue = os.open(f"{self.lock}.queue", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        slot = os.open(self.lock, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        try:
            result = subprocess.run(
                [sys.executable, "-I", str(SCRIPT), "acquire", "--queue-fd", str(queue), "--slot-fd", str(slot),
                 "--parent-pid", str(os.getpid() + 10_000_000)],
                pass_fds=(queue, slot), capture_output=True, text=True, timeout=HANG_GUARD)
            self.assertEqual(result.returncode, 75, result.stderr)
            self.assertFalse(held(self.lock))
        finally:
            os.close(queue)
            os.close(slot)

    def test_a_waiter_that_is_stopped_or_killed_leaves_nobody_to_take_the_slot(self) -> None:
        for way, status in (("stop file", 75), ("killed", -signal.SIGKILL)):
            with self.subTest(way=way):
                holder = self.take(1)
                self.assertEqual(self.outcome(holder), "slot 0")
                stop = Path(self.directory.name) / "stop"
                stop.unlink(missing_ok=True)
                with self.waiting("--stop", str(stop)) as waiter:
                    self.queued(1)
                    [line_child] = self.children(waiter)
                    child = os.pidfd_open(line_child)
                    try:
                        if way == "killed":
                            waiter.kill()
                        else:
                            stop.touch()
                        self.assertEqual(waiter.wait(timeout=HANG_GUARD), status)
                        # It had this test's open file, so a slot it took would stay taken.
                        self.assertEqual(select.select([child], [], [], HANG_GUARD)[0], [child])
                    finally:
                        os.close(child)
                    self.release(holder)
                    self.assertFalse(held(self.lock))

    def test_a_waiter_killed_before_its_child_can_die_with_it_leaves_none_waiting(self) -> None:
        folder = Path(self.directory.name)
        ready, go_on = folder / "ready", folder / "go-on"
        shim = folder / "bin/setpriv"
        shim.parent.mkdir()
        setpriv = shutil.which("setpriv")
        shim.write_text(f"#!{sys.executable}\nimport os, sys, time\nfrom pathlib import Path\n"
                        f"Path({str(ready)!r}).touch()\nwhile not Path({str(go_on)!r}).exists(): time.sleep(.01)\n"
                        f"os.execv({setpriv!r}, [{setpriv!r}, *sys.argv[1:]])\n")
        shim.chmod(0o755)
        holder = self.take(1)
        self.assertEqual(self.outcome(holder), "slot 0")
        with self.waiting(path=f"{shim.parent}:{os.environ['PATH']}") as waiter:
            try:
                deadline = time.monotonic() + HANG_GUARD
                while not (ready.exists() and self.children(waiter)
                           and self.unread(self.children(waiter)[0]) == 1):  # it may go on once it reads that
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.02)
                child = os.pidfd_open(self.children(waiter)[0])
                try:
                    waiter.kill()
                    waiter.wait(timeout=HANG_GUARD)
                    go_on.touch()
                    self.assertEqual(select.select([child], [], [], HANG_GUARD)[0], [child])
                finally:
                    os.close(child)
                self.release(holder)
                self.assertFalse(held(self.lock))
            finally:
                go_on.touch()

    @contextlib.contextmanager
    def waiting(self, *arguments: str, path: str | None = None):
        """A process that waits for the only slot, on open files of this one."""
        queue = os.open(f"{self.lock}.queue", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        slot = os.open(self.lock, os.O_WRONLY | os.O_APPEND)
        waiter = subprocess.Popen(
            [sys.executable, "-I", str(SCRIPT), "acquire", "--queue-fd", str(queue), "--slot-fd", str(slot),
             "--parent-pid", str(os.getpid()), *arguments],
            env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_SLOTS": "1", "PATH": path or os.environ["PATH"]},
            pass_fds=(queue, slot), stdout=subprocess.DEVNULL)
        try:
            yield waiter
        finally:
            if waiter.poll() is None:
                waiter.kill()
            waiter.wait()
            os.close(queue)
            os.close(slot)

    def children(self, process: subprocess.Popen) -> list[int]:
        return [int(pid) for pid in
                Path(f"/proc/{process.pid}/task/{process.pid}/children").read_text().split()]

    def unread(self, pid: int) -> int:
        """How many bytes wait on its standard input."""
        descriptor = os.open(f"/proc/{pid}/fd/0", os.O_RDONLY | os.O_NONBLOCK)
        try:
            return struct.unpack("I", fcntl.ioctl(descriptor, termios.FIONREAD, struct.pack("I", 0)))[0]
        finally:
            os.close(descriptor)

    def tool(self, *arguments: str, slots: int = 1, **options) -> subprocess.CompletedProcess[str]:
        return subprocess.run([sys.executable, "-I", str(SCRIPT), *arguments], capture_output=True, text=True,
                              env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_SLOTS": str(slots)}, timeout=HANG_GUARD, **options)

    def test_a_command_keeps_one_slot_until_everything_it_started_ends(self) -> None:
        first = self.take(2)
        self.assertEqual(self.outcome(first), "slot 0")
        # What the command leaves behind has the descriptor, so the slot too.
        script = (f"{sys.executable} -I {SCRIPT} owns {self.lock} $CAGENTS_EVIDENCE_SLOT_FD; "
                  "sleep 600 >/dev/null 2>&1 & echo $!")
        done = self.tool("run", str(self.lock), "--", "sh", "-c", script, slots=2)
        self.assertEqual(done.returncode, 0, done.stderr)
        index, child = done.stdout.split()
        self.assertEqual(index, "1")
        self.assertTrue(held(self.slot(1)))
        os.kill(int(child), signal.SIGKILL)
        deadline = time.monotonic() + HANG_GUARD
        while held(self.slot(1)):
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)

    def test_a_commands_pipelines_end_as_they_would_without_it(self) -> None:
        done = self.tool("run", str(self.lock), "--", "sh", "-c", "yes | head -1")
        self.assertEqual((done.stdout, done.stderr), ("y\n", ""))

    def test_a_command_that_gets_no_slot_never_runs(self) -> None:
        self.assertEqual(self.outcome(self.take(1)), "slot 0")
        done = self.tool("run", "--wait", "0", str(self.lock), "--", "echo", "ran")
        self.assertEqual((done.returncode, done.stdout), (69, ""))
        self.assertIn("stayed busy", done.stderr)

    def test_only_the_open_file_that_holds_a_slot_owns_it(self) -> None:
        self.assertEqual(self.outcome(self.take(1)), "slot 0")
        with self.slot(0).open("a") as other, (self.lock.parent / "unrelated").open("a") as unrelated:
            for descriptor in (other.fileno(), unrelated.fileno()):
                done = self.tool("owns", str(self.lock), str(descriptor), pass_fds=(descriptor,))
                self.assertEqual((done.returncode, done.stdout), (1, ""))
        self.assertEqual(self.tool("owns", str(self.lock), "77").returncode, 1)

    def test_the_slot_count_is_bounded(self) -> None:
        for value, status in (("", 0), ("5", 0), ("1", 0), ("8", 0), ("0", 2), ("9", 2), ("03", 2), ("x", 2)):
            result = subprocess.run([sys.executable, "-I", str(SCRIPT), "count"], capture_output=True, text=True,
                                    env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_SLOTS": value})
            self.assertEqual(result.returncode, status, value)
        paths = subprocess.run([sys.executable, "-I", str(SCRIPT), "paths", "/var/tmp/x.lock"], capture_output=True,
                               text=True, check=True, env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_SLOTS": "3"})
        self.assertEqual(paths.stdout.split(), ["/var/tmp/x.lock", "/var/tmp/x.lock.1", "/var/tmp/x.lock.2"])


if __name__ == "__main__":
    unittest.main()
