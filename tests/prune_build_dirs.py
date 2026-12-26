#!/usr/bin/env python3
"""Exercise scripts/prune-build-dirs on private directories only."""

import contextlib
import fcntl
import json
import os
import pwd
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
from script_loader import load_script

PRUNER = ROOT / "scripts/prune-build-dirs"
# A change time cannot be faked, so time passes for real. Most tests need
# build output only to count as idle, and prune with no idle time at all;
# those that tell an idle entry from a recent one call real_idle(), which
# makes output idle after IDLE seconds and has settle() wait SETTLE.
IDLE = 1.0
SETTLE = 2.0
# Bounds only a hang: every wait it guards returns as soon as what it waits for happens.
HANG_GUARD = 60


class PruneBuildDirs(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-prune-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.home = self.root / "home"
        self.roots = self.root / "roots"
        self.roots.mkdir(parents=True)
        self.home.mkdir()
        self.log = self.root / "removed.tsv"
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith("CAGENTS_BUILD_")}
        # Only private directories are ever searched.
        self.env |= {"HOME": str(self.home), "CAGENTS_BUILD_PRUNE_ROOTS": str(self.roots)}
        self.idle = self.settle_seconds = 0.0

    def real_idle(self):
        """Count only output unwritten for IDLE seconds as idle."""
        self.idle, self.settle_seconds = IDLE, SETTLE

    def prune(self, *arguments, apply=True, status=0, managed_log=False, limit_writes=False):
        log_option = "--managed-log" if managed_log else "--log"
        command = [str(PRUNER), "--lock", str(self.root / "lock"), log_option, str(self.log),
                   "--mirror", str(self.roots / "cargo-build"), "--verbose",
                   "--max-idle", str(self.idle / 86400), "--orphan-hours", str(self.idle / 3600)]
        if limit_writes:
            # Turn a file size limit into a write error instead of a signal.
            command = ["sh", "-c", 'trap "" XFSZ; ulimit -f 1; exec "$@"', "sh", *command]
        result = subprocess.run(command + (["--apply"] if apply else []) + list(arguments),
                                env=self.env, capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, status, result.stderr)
        return result.stdout

    def target(self, path, marker="rustc"):
        """A Cargo target directory, idle once settled. A separate build
        directory, marked by its fingerprints, is laid out as Cargo up to 1.99
        does with marker="fingerprint", and as 1.100 does with marker="unit"."""
        path.mkdir(parents=True)
        if marker == "rustc":
            (path / ".rustc_info.json").write_text("{}")
        else:
            # A separate build directory: Cargo tags it.
            (path / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        if marker == "unit":
            unit = path / "debug/build/crate/0123456789abcdef"
            (unit / "fingerprint").mkdir(parents=True)
            (unit / "out").mkdir()
            (unit / "out/libcrate-0123456789abcdef.rlib").write_bytes(b"x" * 8192)
            (path / "debug/.cargo-build-lock").write_text("")
            return path
        (path / "debug/.fingerprint/crate-0123").mkdir(parents=True)
        (path / "debug/.cargo-lock").write_text("")
        (path / "debug/deps").mkdir()
        (path / "debug/deps/libcrate.rlib").write_bytes(b"x" * 8192)
        return path

    def settle(self):
        time.sleep(self.settle_seconds)

    def test_removes_idle_build_output_wherever_it_is(self):
        worktree = self.target(self.roots / "repo/.worktrees/old/target")
        lane = self.target(self.roots / "lane/target-after")
        separate = self.target(self.roots / "build/target", marker="fingerprint")
        units = self.target(self.roots / "build-1.100/target", marker="unit")
        self.settle()
        output = self.prune()
        for path in (worktree, lane, separate, units):
            self.assertFalse(path.exists(), path)
            self.assertIn(f"removed {path}", output)
        # The worktree that held it stays.
        self.assertTrue((self.roots / "repo/.worktrees/old").is_dir())
        self.assertEqual(len(self.log.read_text().splitlines()), 4)

    def test_managed_removal_log_rotates_and_retains_recent_complete_rows(self):
        limit = 1 << 20
        oldest = b"old record\n"
        latest = b"most recent record\n"
        middle = b"intervening record\n"
        repetitions = (limit - len(oldest + latest)) // len(middle)
        self.log.write_bytes(oldest + middle * repetitions + latest)
        self.assertLessEqual(self.log.stat().st_size, limit)
        self.assertLess(limit - self.log.stat().st_size, 50)
        path = self.target(self.roots / "lane/target")
        self.settle()

        self.prune(managed_log=True)

        self.assertFalse(path.exists())
        rows = self.log.read_bytes().splitlines(keepends=True)
        self.assertLessEqual(self.log.stat().st_size, limit)
        self.assertEqual(rows[0], middle)
        self.assertEqual(rows[-2], latest)
        self.assertIn(os.fsencode(path), rows[-1])

    def test_oversized_legacy_log_is_bounded_even_without_a_removal(self):
        recent = b"recent record\n"
        self.log.write_bytes(b"older content\n" * (1 << 17) + recent)
        previous_size = self.log.stat().st_size
        with (self.root / "lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.prune(managed_log=True, status=75)
        self.assertEqual(self.log.stat().st_size, previous_size)
        self.prune(apply=False, managed_log=True)
        self.assertEqual(self.log.stat().st_size, previous_size)

        self.prune(managed_log=True)

        self.assertLessEqual(self.log.stat().st_size, 1 << 20)
        self.assertTrue(self.log.read_bytes().endswith(recent))

    def test_explicit_removal_log_remains_append_only(self):
        old_row = b"kept old record\n"
        self.log.write_bytes(old_row * (1 << 17))
        previous_size = self.log.stat().st_size
        path = self.target(self.roots / "lane/target")
        self.settle()

        self.prune()

        with self.log.open("rb") as log:
            self.assertEqual(log.readline(), old_row)
            log.seek(previous_size)
            self.assertIn(os.fsencode(path), log.read())

    def test_managed_log_write_failure_does_not_stop_pruning(self):
        legacy = b"existing log record\n" * (1 << 16)
        self.log.write_bytes(legacy)
        path = self.target(self.roots / "lane/target")
        self.settle()

        output = self.prune(managed_log=True, limit_writes=True)

        self.assertFalse(path.exists())
        self.assertEqual(self.log.read_bytes(), legacy)
        self.assertIn(f"removed {path}", output)

    def test_managed_log_short_append_preserves_complete_rows(self):
        # Leave less room than one removal row under the shell's 512-byte limit.
        existing = b"previous record\n" * 31
        self.log.write_bytes(existing)
        first = self.target(self.roots / "first/target")
        self.settle()

        self.prune(managed_log=True, limit_writes=True)

        self.assertFalse(first.exists())
        self.assertEqual(self.log.read_bytes(), existing)

        second = self.target(self.roots / "second/target")
        self.settle()
        self.prune(managed_log=True)
        row, = self.log.read_bytes()[len(existing):].splitlines()
        self.assertIn(os.fsencode(second), row)

    def test_managed_log_repairs_an_incomplete_tail_before_appending(self):
        existing = b"previous record\n"
        self.log.write_bytes(existing + b"interrupted record")
        target = self.target(self.roots / "lane/target")
        self.settle()

        self.prune(managed_log=True)

        prior, removed = self.log.read_bytes().splitlines(keepends=True)
        self.assertEqual(prior, existing)
        self.assertNotIn(b"interrupted record", removed)
        self.assertIn(os.fsencode(target), removed)

    def test_a_recent_write_anywhere_inside_keeps_it(self):
        path = self.target(self.roots / "lane/target")
        self.real_idle()
        self.settle()
        (path / "debug/deps/libcrate.rlib").touch()
        # Older entries are idle; the one just written is not.
        self.prune()
        self.assertTrue(path.exists())

    def test_a_copy_that_kept_its_sources_times_is_recent(self):
        path = self.target(self.roots / "lane/target")
        self.real_idle()
        self.settle()
        # As `cp -p` leaves it: an old modification time, a new change time.
        copied = path / "debug/deps/libcopied.rlib"
        copied.write_bytes(b"x")
        os.utime(copied, (time.time() - 30 * 86400,) * 2)
        # Older entries are idle; the copy is not.
        self.prune()
        self.assertTrue(path.exists())

    def test_idle_days_are_configurable(self):
        path = self.target(self.roots / "lane/target")
        self.settle()
        self.prune("--max-idle", str(60 / 86400))
        self.assertTrue(path.exists())
        self.prune()
        self.assertFalse(path.exists())

    def test_a_held_cargo_lock_keeps_it(self):
        path = self.target(self.roots / "lane/target")
        with open(path / "debug/.cargo-lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.settle()
            output = self.prune()
        self.assertTrue(path.exists())
        self.assertIn("a build holds its lock", output)

    def test_a_process_inside_keeps_it(self):
        path = self.target(self.roots / "lane/target")
        process = subprocess.Popen(["sleep", "infinity"], cwd=path / "debug")
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        self.settle()
        output = self.prune()
        self.assertTrue(path.exists())
        self.assertIn(f"process {process.pid} uses it", output)

    def test_an_open_file_inside_keeps_it(self):
        path = self.target(self.roots / "lane/target")
        process = subprocess.Popen(
            ["python3", "-c", "import signal, sys; f = open(sys.argv[1]); print(flush=True); "
             "signal.pause()", str(path / "debug/deps/libcrate.rlib")],
            stdout=subprocess.PIPE, text=True)
        self.addCleanup(process.stdout.close)
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        process.stdout.readline()
        self.settle()
        output = self.prune()
        self.assertTrue(path.exists())
        self.assertIn(f"process {process.pid} uses it", output)

    def test_other_caches_are_never_taken_for_build_output(self):
        venv = self.roots / "state/.venv"
        venv.mkdir(parents=True)
        (venv / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        (venv / "debug").mkdir()
        evidence = self.roots / "evidence"
        evidence.mkdir()
        (evidence / "handoff.md").write_text("notes")
        # Tagged, with a fingerprint where no Cargo unit's directory is.
        cache = self.roots / "state/cache"
        (cache / "data/build/package/not-a-unit-hash/fingerprint").mkdir(parents=True)
        (cache / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        self.settle()
        self.prune()
        self.assertTrue(venv.exists())
        self.assertTrue(evidence.exists())
        self.assertTrue(cache.exists())

    def test_a_tagged_cache_does_not_own_all_files_beside_a_nested_cargo_target(self):
        cache = self.roots / "state/generic-cache"
        self.target(cache / "saved-workspace", marker="fingerprint")
        (cache / "CACHEDIR.TAG").write_text("Signature: 8a477f597d28d172789f06886806bc55\n")
        unrelated = cache / "other-output"
        unrelated.write_text("different cache")
        self.settle()
        self.prune()
        self.assertFalse((cache / "saved-workspace").exists())
        self.assertEqual(unrelated.read_text(), "different cache")

    def evidence_task(self, path):
        """A native-evidence task whose after side was built in a shared slot:
        its target holds only the executables that came back."""
        (path / "shots").mkdir(parents=True)
        (path / ".native-evidence").write_text("")
        (path / "shots/after-board.webp").write_bytes(b"webp")
        (path / "fixture/home").mkdir(parents=True)
        target = path / "target-after"
        (target / "dev-runtime").mkdir(parents=True)
        for name in ("cagents", "cagentsd", "cagents-ui"):
            (target / "dev-runtime" / name).write_bytes(b"x" * 8192)
        (target / "evidence-source").write_text("checkout\n")
        return target

    def test_a_native_evidence_build_goes_after_its_hours_and_its_task_stays(self):
        task = self.roots / "cev/task"
        target = self.evidence_task(task)
        # One built in the task's own target, as older tools and
        # CAGENTS_BUILD_REMOTE=local leave it.
        private = self.target(task / "target-before")
        self.settle()
        # A week's grace for other build output, an hour for these.
        self.prune("--max-idle", "7", "--evidence-hours", "1")
        self.assertTrue(target.exists())
        output = self.prune("--max-idle", "7", "--evidence-hours", str(self.idle / 3600))
        for path in (target, private):
            self.assertFalse(path.exists(), path)
            self.assertIn(f"removed {path}", output)
        self.assertIn("native-evidence build", output)
        # Its screenshots, fixture and marker are not build output.
        self.assertTrue((task / "shots/after-board.webp").exists())
        self.assertTrue((task / "fixture/home").is_dir())
        self.assertTrue((task / ".native-evidence").exists())

    def test_a_native_evidence_build_waits_no_longer_than_other_build_output(self):
        target = self.evidence_task(self.roots / "cev/task")
        self.settle()
        self.prune("--evidence-hours", "24")
        self.assertFalse(target.exists())

    def test_only_a_marked_tasks_sides_are_native_evidence_builds(self):
        unmarked = self.evidence_task(self.roots / "cev/unmarked")
        (unmarked.parent / ".native-evidence").unlink()
        task = self.roots / "cev/task"
        other = self.evidence_task(task).with_name("target-other")
        (task / "target-after").rename(other)
        (task / ".native-evidence").unlink()
        (task / ".native-evidence").mkdir()
        checkout = self.evidence_task(self.roots / "cev/checkout")
        (checkout / ".git").mkdir()
        self.settle()
        self.prune("--evidence-hours", "0")
        for path in (unmarked, other, checkout):
            self.assertTrue(path.exists(), path)

    def test_a_session_holding_a_native_evidence_build_open_keeps_it(self):
        target = self.evidence_task(self.roots / "cev/task")
        # As the session's supervisor holds it while it waits for the native lock.
        descriptor = os.open(target, os.O_RDONLY | os.O_DIRECTORY)
        self.addCleanup(os.close, descriptor)
        self.settle()
        output = self.prune("--evidence-hours", "0")
        self.assertTrue(target.exists())
        self.assertIn(f"keep {target}: process", output)

    def test_running_a_native_evidence_build_keeps_it(self):
        target = self.evidence_task(self.roots / "cev/task")
        executable = target / "dev-runtime/cagents-ui"
        executable.write_bytes(Path("/bin/sleep").read_bytes())
        executable.chmod(0o755)
        self.settle()
        process = subprocess.Popen([str(executable), "infinity"])
        self.addCleanup(process.wait)
        self.addCleanup(process.kill)
        output = self.prune("--evidence-hours", "0")
        self.assertTrue(target.exists())
        self.assertIn(f"process {process.pid} uses it", output)

    def test_a_session_naming_its_task_keeps_both_its_builds(self):
        # A session started by an older native-evidence, which holds neither
        # target open, waiting for the native lock before its application runs.
        task = self.roots / "cev/task"
        after = self.evidence_task(task)
        before = self.target(task / "target-before")
        other = self.evidence_task(self.roots / "cev/other")
        script = self.root / "worktree/scripts/native-evidence"
        script.parent.mkdir(parents=True)
        script.write_text("sleep infinity\n")
        unrelated = self.root / "worktree/scripts/other-tool"
        unrelated.write_text("sleep infinity\n")
        def run(*command):
            # Its own group, so cleanup reaches the sleep that outlives a killed bash.
            process = subprocess.Popen(command, cwd=self.root, start_new_session=True)
            self.addCleanup(process.wait)
            self.addCleanup(self.end_group, process.pid)
            return process
        session = run("bash", str(script), "--task", str(task), "__session", "after")
        # As a task named from its own working directory.
        relative = run("bash", str(script), "--task", str(task.relative_to(self.root)), "start")
        # Another tool's --task, and another task's session, keep nothing.
        run("bash", str(unrelated), "--task", str(other.parent))
        run("bash", str(script), "--task", str(self.roots / "cev/elsewhere"), "__session")
        self.settle()
        output = self.prune("--evidence-hours", "0")
        for path in (after, before):
            self.assertTrue(path.exists(), path)
            self.assertIn(f"keep {path}: process {session.pid} uses it", output)
        self.assertFalse(other.exists())
        session.kill()
        session.wait()
        self.settle()
        output = self.prune("--evidence-hours", "0")
        self.assertIn(f"keep {after}: process {relative.pid} uses it", output)
        relative.kill()
        relative.wait()
        self.prune("--evidence-hours", "0")
        self.assertFalse(after.exists())
        self.assertFalse(before.exists())

    @staticmethod
    def end_group(group):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(group, signal.SIGKILL)

    def test_a_moved_home_still_searches_the_accounts_own(self):
        # A fixture's builds, and so the pruner they start, run under a
        # private HOME that holds none of the account's builds. Searching only
        # that would find nothing, yet stamp the schedule.
        account = Path(pwd.getpwuid(os.geteuid()).pw_dir)
        self.assertNotEqual(account, self.home)
        roots, never = self.homes()
        self.assertEqual(roots, [str(account / ".cache"), str(account / ".local/state"),
                                 str(self.home / ".cache"), str(self.home / ".local/state"),
                                 "/var/tmp"])
        # Both homes' installs and offload slots stay untouched.
        for home in (account, self.home):
            for place in (".local/share", ".cache/cagents-offload"):
                self.assertIn(str(home / place), never)

    def test_an_account_without_a_password_entry_searches_its_home(self):
        # As a container's arbitrary user is.
        roots, never = self.homes(registered=False)
        self.assertEqual(roots, [str(self.home / ".cache"), str(self.home / ".local/state"),
                                 "/var/tmp"])
        self.assertEqual(never, [str(self.home / ".local/share"),
                                 str(self.home / ".cache/cagents-offload")])

    def homes(self, registered=True):
        """The pruner's default roots and never-touched directories."""
        probe = """
import json, pwd, sys
from pathlib import Path
def unregistered(uid):
    raise KeyError(uid)
if sys.argv[2] == "unregistered":
    pwd.getpwuid = unregistered
sys.path.insert(0, str(Path(sys.argv[1]).resolve().parent))
from script_loader import load_script
pruner = load_script("pruner", sys.argv[1])
print(json.dumps([[str(path) for path in pruner.default_roots()],
                  [str(path) for path in pruner.never()]]))
"""
        result = subprocess.run(
            [sys.executable, "-c", probe, str(PRUNER), "registered" if registered else "unregistered"],
            env=self.env, capture_output=True, text=True, check=True, timeout=HANG_GUARD)
        return json.loads(result.stdout)

    def test_kept_and_protected_directories_stay(self):
        kept = self.target(self.roots / "repo/target")
        self.settle()
        self.prune("--keep", str(self.roots / "repo/target"))
        self.assertTrue(kept.exists())
        # The user's installs and the offload slots are never searched, even
        # when a root contains them.
        self.env["CAGENTS_BUILD_PRUNE_ROOTS"] = str(self.home)
        share = self.target(self.home / ".local/share/cagents/target")
        slot = self.target(self.home / ".cache/cagents-offload/cagents/slot-0/src/target")
        self.settle()
        self.prune()
        self.assertTrue(share.exists())
        self.assertTrue(slot.exists())

    def test_the_search_depth_is_bounded_except_in_the_mirror(self):
        deep = self.target(self.roots / "a/b/c/d/e/f/g/target")
        mirrored = self.target(self.roots / "cargo-build/a/b/c/d/e/f/g/target")
        self.settle()
        self.prune()
        self.assertTrue(deep.exists())
        self.assertFalse(mirrored.exists())
        self.prune("--max-depth", "8")
        self.assertFalse(deep.exists())

    def test_the_main_checkouts_build_stays_wherever_cargo_puts_it(self):
        checkout = self.root / "repo"
        in_tree = self.target(checkout / "target")
        mirrored = self.target(self.roots / "cargo-build" / str(checkout).lstrip("/") / "target")
        self.settle()
        self.prune("--root", str(checkout), "--keep-checkout", str(checkout))
        self.assertTrue(in_tree.exists())
        self.assertTrue(mirrored.exists())

    def test_another_main_checkouts_build_waits_longer_and_a_worktrees_goes(self):
        self.real_idle()
        main = self.roots / "other-repo"
        (main / ".git").mkdir(parents=True)
        kept = self.target(main / "target")
        worktree = self.roots / "other-repo/.worktrees/w"
        worktree.mkdir(parents=True)
        (worktree / ".git").write_text("gitdir: elsewhere\n")
        removed = self.target(worktree / "target")
        mirrored = self.target(self.roots / "cargo-build" / str(main).lstrip("/") / "target")
        self.settle()
        self.prune()
        self.assertTrue(kept.exists())
        self.assertTrue(mirrored.exists())
        self.assertFalse(removed.exists())
        # Four times the idle limit later, it goes too.
        output = self.prune("--max-idle", str(self.idle / 8 / 86400))
        self.assertFalse(kept.exists())
        self.assertFalse(mirrored.exists())
        self.assertIn("main checkout's", output)

    def test_a_budget_bounds_the_run(self):
        path = self.target(self.roots / "lane/target")
        self.settle()
        output = self.prune("--budget", "0", status=75)
        self.assertTrue(path.exists())
        self.assertIn("out of time", output)
        self.assertIn("removed 0 build directories", output)
        # A run that searched everything says so.
        self.prune("--budget", "60")
        self.assertFalse(path.exists())

    def test_it_leaves_the_search_to_another_run(self):
        path = self.target(self.roots / "lane/target")
        self.settle()
        with open(self.root / "lock", "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            # The lock stays held, so a run that waited for it would not
            # return within prune's hang guard.
            output = self.prune(status=75)
        self.assertIn("another run is pruning", output)
        self.assertTrue(path.exists())

    def test_the_checkout_and_the_mirror_are_searched_first(self):
        elsewhere = self.target(self.roots / "a/target")
        mirrored = self.target(self.roots / "cargo-build/gone/repo/target")
        checkout = self.root / "repo"
        worktree = self.target(checkout / ".worktrees/w/target")
        self.settle()
        output = self.prune("--root", str(checkout), apply=False)
        order = [line.split()[2] for line in output.splitlines() if line.startswith("would remove /")]
        self.assertEqual(order, [str(worktree), str(mirrored), str(elsewhere)])

    def test_a_checkouts_committed_sources_are_not_searched(self):
        repository = self.root / "repository"
        (repository / "crates/inner").mkdir(parents=True)
        (repository / "Cargo.toml").write_text("[workspace]\n")
        (repository / "crates/inner/lib.rs").write_text("")
        git = ["git", "-C", str(repository), "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(["git", "init", "-q", str(repository)], check=True)
        subprocess.run(git + ["add", "-A"], check=True)
        subprocess.run(git + ["commit", "-qm", "sources"], check=True)
        worktree = self.roots / "lane/checkout"
        subprocess.run(git + ["worktree", "add", "-q", "--detach", str(worktree)], check=True)
        hidden = self.target(worktree / "crates/inner/target")
        built = self.target(worktree / "target")
        self.settle()
        self.prune()
        self.assertTrue(hidden.exists())
        self.assertFalse(built.exists())

    def test_symlinks_are_not_followed(self):
        outside = self.target(self.root / "outside/target")
        (self.roots / "link").symlink_to(self.root / "outside")
        self.settle()
        self.prune()
        self.assertTrue(outside.exists())

    def test_an_unreadable_directory_is_skipped_not_fatal(self):
        private = self.roots / "private/target"
        (private / "debug").mkdir(parents=True)
        private.chmod(0)
        self.addCleanup(private.chmod, 0o755)
        path = self.target(self.roots / "lane/target")
        self.settle()
        self.prune()
        self.assertFalse(path.exists())

    def test_a_dry_run_removes_nothing(self):
        path = self.target(self.roots / "lane/target")
        self.settle()
        output = self.prune(apply=False)
        self.assertTrue(path.exists())
        self.assertIn(f"would remove {path}", output)

    def test_a_removed_workspaces_mirrored_build_directory_goes_sooner(self):
        mirror = self.roots / "cargo-build"
        workspace = self.root / "workspaces/live"
        workspace.mkdir(parents=True)
        live = self.target(mirror / str(workspace).lstrip("/") / "target")
        gone = self.target(mirror / str(self.root / "workspaces/gone").lstrip("/") / "target")
        self.settle()
        self.prune("--max-idle", str(60 / 86400))
        self.assertTrue(live.exists())
        self.assertFalse(gone.exists())
        self.assertIn("workspace removed", self.log.read_text())

    def test_an_interrupted_removal_is_finished(self):
        leftover = self.roots / "lane/.target.cagents-pruned-999999999"
        (leftover / "debug").mkdir(parents=True)
        (leftover / "debug/partial").write_text("")
        live = self.target(self.roots / "lane/target")
        self.settle()
        self.prune("--max-idle", str(60 / 86400))
        self.assertFalse(leftover.exists())
        self.assertTrue(live.exists())

    def incremental(self, target, crate, profile="debug", lock=True):
        """A crate's incremental directory as rustc leaves it: a finalized
        session beside its lock file."""
        session = target / profile / "incremental" / crate / "s-h0abc1def-1x2y3z-0123456789abcdef"
        session.mkdir(parents=True)
        (target / profile / ".fingerprint").mkdir(exist_ok=True)
        if lock:
            (target / profile / ".cargo-lock").write_text("")
        (session / "query-cache.bin").write_bytes(b"x" * 8192)
        (session.parent / "s-h0abc1def-1x2y3z.lock").write_text("")
        return session.parent

    def unit(self, target, name, days, source="/registry/src/lib.rs", profile="debug"):
        """A legacy unit's parts, last used `days` ago."""
        profile = target / profile
        package = name.rsplit("-", 1)[0]
        listed = profile / f"deps/{name}.d"
        parts = [profile / f".fingerprint/{name}/lib-{package}", profile / f"deps/lib{name}.rlib",
                 listed, profile / f"build/{name}/out/generated.rs"]
        for part in parts:
            part.parent.mkdir(parents=True, exist_ok=True)
            part.write_bytes(b"x" * 8192)
        listed.write_text(f"{listed}: {source}\n")
        for part in parts:
            os.utime(part, (time.time() - days * 86400,) * 2)
        return parts

    def in_use(self):
        """A build directory a build wrote to a moment ago, and arguments that
        keep it. On a file system that keeps access times, which the usual
        place for temporary files may not."""
        place = next((place for place in (tempfile.gettempdir(), "/tmp", "/dev/shm")
                      if os.path.isdir(place) and not os.statvfs(place).f_flag & os.ST_NOATIME), None)
        if place is None:
            self.skipTest("no file system here keeps access times")
        temporary = tempfile.TemporaryDirectory(prefix="cagents-prune-", dir=place)
        self.addCleanup(temporary.cleanup)
        self.roots = Path(temporary.name).resolve() / "roots"
        self.env["CAGENTS_BUILD_PRUNE_ROOTS"] = str(self.roots)
        target = self.roots / "repo/.worktrees/sentinel/target"
        (target / "debug/deps").mkdir(parents=True)
        (target / ".rustc_info.json").write_text("{}")
        (target / "debug/.cargo-lock").write_text("")
        return target, ("--max-idle", "1")

    def builds(self, target, days, profile="debug"):
        """A unit from a build every five hours over the last `days`, whose
        uses are what ages the others."""
        steps = int(days * 24 / 5) + 1
        return [self.unit(target, f"build{step}-{step:x}f", step * 5 / 24, profile=profile)
                for step in range(steps)]

    def test_units_no_build_used_for_days_go_from_a_build_directory_in_use(self):
        target, keep = self.in_use()
        used = self.unit(target, "used-0a", 10)
        # A build that finds a unit fresh reads its fingerprint.
        os.utime(used[0], (time.time(), used[0].stat().st_mtime))
        stale = self.unit(target, "stale-0b", 4)
        recent = self.unit(target, "recent-0c", 2.5)
        member = self.unit(target, "member-0d", 2.5, source="src/lib.rs")
        triple = self.unit(target / "aarch64-apple-darwin", "stale-0e", 4)
        (target / "aarch64-apple-darwin/debug/.cargo-lock").write_text("")
        self.builds(target, 3)
        # As stylo's build script writes, and nothing a unit owns.
        (target / "debug/doc/stylo").mkdir(parents=True)
        (target / "debug/doc/stylo/css-properties.html").write_text("")
        # Untouched unless asked.
        self.prune(*keep)
        self.assertTrue(all(path.exists() for path in (*stale, *triple)))
        output = self.prune(*keep, "--units", "remove")
        for path in (*used, *recent, target / "debug/doc/stylo/css-properties.html"):
            self.assertTrue(path.exists(), path)
        for path in (*stale, *member, *triple):
            self.assertFalse(path.exists(), path)
        self.assertIn("removed 2 of 19 units unused for 3 days, or 48 hours for the workspace's crates, "
                      f"in {target}/debug (", output)
        self.assertIn("3 compiled units", output)
        self.assertEqual(sorted(path.name for path in target.iterdir()),
                         [".rustc_info.json", "aarch64-apple-darwin", "debug"])
        self.assertEqual(len(self.log.read_text().splitlines()), 2)

    def test_units_stay_where_access_times_are_not_kept(self):
        if not os.statvfs(self.root).f_flag & os.ST_NOATIME:
            self.skipTest("this file system keeps access times")
        target = self.target(self.roots / "lane/target")
        self.builds(target, 3.5)
        stale = self.unit(target, "stale-0b", 4)
        output = self.prune("--max-idle", "1", "--units", "remove")
        self.assertTrue(all(path.exists() for path in stale))
        self.assertIn(f"keep the units in {target}: its file system doesn't record", output)

    def test_reported_units_stay_with_apply_too(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        stale = self.unit(target, "stale-0b", 4)
        for apply in (False, True):
            output = self.prune(*keep, "--units", "report", apply=apply)
            self.assertIn("would remove 3 of 18 units", output)
            self.assertTrue(all(path.exists() for path in stale))
        self.assertFalse(self.log.exists())
        self.assertIn("would remove 3 of 18 units",
                      self.prune(*keep, "--units", "remove", apply=False))
        self.assertTrue(all(path.exists() for path in stale))

    def test_a_week_without_builds_ages_no_unit(self):
        target, keep = self.in_use()
        # Two lanes last built eight days ago, and then every five hours back.
        lanes = [self.unit(target, f"lane-{lane}a", 8) for lane in range(2)]
        before = [self.unit(target, f"before{step}-{step:x}b", 8 + step * 5 / 24) for step in range(1, 24)]
        self.prune(*keep, "--units", "remove")
        self.assertTrue(all(path.exists() for lane in lanes for path in lane))
        self.assertFalse(any(path.exists() for path in before[-1]))
        # One of them builds again.
        for path in lanes[0]:
            os.utime(path)
        self.prune(*keep, "--units", "remove")
        self.assertTrue(all(path.exists() for lane in lanes for path in lane))

    def test_looking_at_a_units_symlinks_does_not_make_it_look_used(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        stale = self.unit(target, "stale-0b", 4)
        (stale[-1].parent / "link").symlink_to("generated.rs")
        (stale[-1].parent / "broken").symlink_to("absent")
        for _ in range(2):
            self.assertIn("would remove 3 of 18 units", self.prune(*keep, "--units", "report"))
        self.prune(*keep, "--units", "remove")
        self.assertFalse(any(path.exists() for path in stale))

    def test_units_go_in_batches(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        stale = [self.unit(target, f"stale{index}-{index:x}ab", 4) for index in range(450)]
        self.assertIn("removed 452 of 467 units", self.prune(*keep, "--units", "remove"))
        self.assertFalse(any(path.exists() for unit in stale for path in unit))

    def test_units_that_cannot_be_removed_are_reported_and_left_for_the_next_run(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        cross = target / "aarch64-apple-darwin"
        stale = [self.unit(target, "stale-0b", 4), self.unit(cross, "stale-0c", 4)]
        (cross / "debug/.cargo-lock").write_text("")
        for unit in stale:
            unit[-1].parent.chmod(0o500)
        # The next run says so again, and neither leaves part of a unit behind.
        for _ in range(2):
            self.prune(*keep, "--units", "remove", status=1)
            self.assertFalse(any(path.exists() for unit in stale for path in unit))
            left = list(target.glob(".units-*.cagents-pruned-*"))
            self.assertEqual(len(left), 2)
        for aside in left:
            next(aside.glob("*/out")).chmod(0o700)
        self.prune(*keep, "--units", "remove")
        self.assertFalse(any(aside.exists() for aside in left))

    def test_units_in_a_profile_without_a_build_lock_stay(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        stale = self.unit(target, "stale-0b", 4, profile="release")
        output = self.prune(*keep, "--units", "remove")
        self.assertTrue(all(path.exists() for path in stale))
        self.assertIn(f"keep the units in {target}/release: it has no build lock", output)

    def test_units_stay_while_a_build_holds_their_profile(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        stale = self.unit(target, "stale-0b", 4)
        with open(target / "debug/.cargo-lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            output = self.prune(*keep, "--units", "remove")
        self.assertTrue(all(path.exists() for path in stale))
        self.assertIn(f"keep the units in {target}/debug: a build holds its lock", output)

    def test_units_of_a_profile_it_cannot_read_stay(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        stale = self.unit(target, "stale-0b", 4)
        (target / "debug/unheard-of").mkdir()
        (target / "debug/unheard-of/file").write_text("")
        output = self.prune(*keep, "--units", "remove")
        self.assertTrue(all(path.exists() for path in stale))
        self.assertIn(f"keep the units in {target}/debug: it holds something this doesn't know", output)

    def test_an_interrupted_removal_of_units_is_finished(self):
        target, keep = self.in_use()
        self.builds(target, 3.5)
        ended = target / ".units-0.cagents-pruned-999999999"
        running = target / f".units-0.cagents-pruned-{os.getpid()}"
        for aside in (ended, running):
            aside.mkdir()
            (aside / "0").write_text("")
        self.prune(*keep, "--units", "report", apply=False)
        self.assertTrue(ended.exists())
        self.prune(*keep, "--units", "remove")
        self.assertFalse(ended.exists())
        self.assertTrue(running.exists())

    def test_stale_incremental_state_goes_from_a_build_directory_in_use(self):
        self.real_idle()
        target = self.target(self.roots / "repo/.worktrees/sentinel/target")
        stale = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa")
        triple = self.incremental(target / "x86_64-unknown-linux-gnu", "cagents-0bbbbbbbbbbbbbbb")
        self.settle()
        fresh = self.incremental(target, "cagents-0ccccccccccccccc")
        output = self.prune()
        self.assertTrue(target.exists())
        self.assertTrue(fresh.exists())
        self.assertTrue((target / "debug/deps/libcrate.rlib").exists())
        for crate in (stale, triple):
            self.assertFalse(crate.exists(), crate)
            self.assertIn(f"removed {crate}", output)
        self.assertEqual(len(self.log.read_text().splitlines()), 2)
        self.assertIn("and 2 crates' stale incremental state", output)

    def test_incremental_state_a_rustc_holds_stays(self):
        self.real_idle()
        target = self.target(self.roots / "lane/target")
        crate = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa")
        with open(crate / "s-h0abc1def-1x2y3z.lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.settle()
            (target / "debug/deps/fresh.rmeta").write_text("")
            output = self.prune()
        self.assertTrue(crate.exists())
        self.assertIn(f"keep {crate}: a rustc compiles it", output)

    def test_a_dry_run_keeps_stale_incremental_state(self):
        self.real_idle()
        target = self.target(self.roots / "lane/target")
        crate = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa")
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        output = self.prune(apply=False)
        self.assertTrue(crate.exists())
        self.assertIn(f"would remove {crate}", output)

    def test_a_main_checkouts_incremental_state_waits_longer(self):
        checkout = self.roots / "repo"
        (checkout / ".git").mkdir(parents=True)
        target = self.target(checkout / "target")
        crate = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa")
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        # Idle for twice IDLE, but not for MAIN_CHECKOUT_IDLE_FACTOR times it.
        self.prune("--max-idle", str(1.5 / 86400))
        self.assertTrue(crate.exists())

    def test_incremental_state_beyond_the_budget_goes_oldest_first(self):
        target = self.target(self.roots / "repo/.worktrees/sentinel/target")
        oldest = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa")
        time.sleep(1.1)
        older = self.incremental(target, "cagents-0bbbbbbbbbbbbbbb")
        time.sleep(1.1)
        newest = self.incremental(target, "cagents-0ccccccccccccccc")
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        # Nothing is idle for an hour; one crate's state fills a byte's budget.
        arguments = ("--max-idle", str(3600 / 86400), "--incremental-gib", str(1 / 2**30))
        output = self.prune(*arguments, "--incremental-grace-hours", str(1 / 3600))
        self.assertTrue(newest.exists())
        for crate in (oldest, older):
            self.assertFalse(crate.exists(), crate)
            self.assertIn(f"removed {crate}", output)
        self.assertIn("beyond the", output)

    def test_recent_incremental_state_stays_beyond_the_budget(self):
        target = self.target(self.roots / "lane/target")
        crates = [self.incremental(target, f"cagents-0{letter * 15}") for letter in "abc"]
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        self.prune("--max-idle", str(3600 / 86400), "--incremental-gib", str(1 / 2**30))
        for crate in crates:
            self.assertTrue(crate.exists(), crate)

    def test_incremental_state_stays_while_a_build_holds_its_profile(self):
        self.real_idle()
        target = self.target(self.roots / "lane/target")
        crate = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa")
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        with open(target / "debug/.cargo-lock") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            output = self.prune()
        self.assertTrue(crate.exists())
        self.assertIn(f"keep {crate}: a build holds its profile's lock", output)

    def test_incremental_state_through_a_symlink_or_outside_a_profile_stays(self):
        self.real_idle()
        target = self.target(self.roots / "lane/target")
        separate = self.target(self.roots / "lane/intermediates", marker="fingerprint")
        elsewhere = self.target(self.root / "elsewhere/target")
        linked = self.incremental(elsewhere, "cagents-0aaaaaaaaaaaaaaa", profile="release")
        (target / "release").symlink_to(elsewhere / "release")
        (separate / "release").symlink_to(elsewhere / "release")
        unrelated = self.roots / "cache"
        unrelated.mkdir()
        (unrelated / "CACHEDIR.TAG").write_bytes((separate / "CACHEDIR.TAG").read_bytes())
        (unrelated / "release").symlink_to(elsewhere / "release")
        stale = [self.incremental(build, "cagents-0bbbbbbbbbbbbbbb")
                 for build in (target, separate)]
        # Cargo 1.100 keeps a package named `incremental` in a profile's build/.
        package = target / "debug/build/incremental/0123456789abcdef"
        (package / "fingerprint").mkdir(parents=True)
        nested = target / "aarch64-unknown-linux-gnu/debug"
        (nested / ".fingerprint").mkdir(parents=True)
        (nested / ".cargo-lock").write_text("")
        (nested / "incremental").symlink_to(linked.parent)
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        (separate / "debug/deps/fresh.rmeta").write_text("")
        output = self.prune()
        self.assertTrue(unrelated.exists())
        self.assertTrue(linked.exists())
        self.assertTrue(package.exists())
        for crate in stale:
            self.assertFalse(crate.exists(), output)
            self.assertIn(f"removed {crate}", output)

    def test_incremental_state_in_a_profile_without_a_build_lock_stays(self):
        self.real_idle()
        target = self.target(self.roots / "lane/target")
        crate = self.incremental(target, "cagents-0aaaaaaaaaaaaaaa", profile="release", lock=False)
        self.settle()
        (target / "debug/deps/fresh.rmeta").write_text("")
        output = self.prune()
        self.assertTrue(crate.exists())
        self.assertIn(f"keep {crate}: its profile has no build lock", output)

    def test_an_interrupted_incremental_removal_is_finished(self):
        target = self.target(self.roots / "lane/target")
        leftover = self.incremental(target, ".cagents-0aaaaaaaaaaaaaaa.cagents-pruned-999999999")
        (target / "debug/deps/fresh.rmeta").write_text("")
        output = self.prune("--max-idle", str(60 / 86400))
        self.assertFalse(leftover.exists())
        self.assertIn(f"removed {leftover}", output)

    def test_a_checkout_is_never_taken_for_build_output(self):
        # As a target directory configured to be the checkout would leave it.
        checkout = self.target(self.roots / "lane/checkout")
        (checkout / "Cargo.toml").write_text("[workspace]\n")
        (checkout / "notes.md").write_text("unsaved work")
        self.settle()
        self.prune()
        self.assertTrue((checkout / "notes.md").exists())

    def test_a_running_removals_renamed_copy_stays(self):
        leftover = self.roots / f"lane/.target.cagents-pruned-{os.getpid()}"
        (leftover / "debug").mkdir(parents=True)
        self.settle()
        self.prune()
        self.assertTrue(leftover.exists())

    def test_a_complete_run_stamps_and_one_cut_short_does_not(self):
        stamp = self.root / "stamp"
        self.prune("--stamp", str(stamp), "--budget", "0", status=75)
        self.assertFalse(stamp.exists())
        self.prune("--stamp", str(stamp))
        self.assertTrue(stamp.exists())

    def test_its_output_goes_to_a_file_keeping_the_last_runs(self):
        output = self.root / "prune.log"
        output.write_text("the last run\n")
        self.assertEqual(self.prune("--output", str(output)), "")
        self.assertEqual(Path(f"{output}.1").read_text(), "the last run\n")
        self.assertIn("removed 0 build directories", output.read_text())

    def test_it_can_wait_for_another_run_and_then_search_nothing(self):
        path = self.target(self.roots / "lane/target")
        self.settle()
        lock = open(self.root / "lock", "a")
        self.addCleanup(lock.close)
        fcntl.flock(lock, fcntl.LOCK_EX)
        threading.Timer(2, lambda: fcntl.flock(lock, fcntl.LOCK_UN)).start()
        started = time.monotonic()
        output = self.prune("--wait", "--budget", "30", status=75)
        self.assertGreaterEqual(time.monotonic() - started, 1.5)
        self.assertIn("the other run has finished", output)
        self.assertTrue(path.exists())

    # Runs the pruner with in_use and survey replaced, to reach the moments
    # between its checks that a real build could only hit by chance.
    DRIVER = """
import os, sys
from pathlib import Path
sys.path.insert(0, str(Path(sys.argv[1]).resolve().parent))
from script_loader import load_script
pruner = load_script("pruner", sys.argv[1])
in_use, survey, recreate = pruner.in_use, pruner.survey, sys.argv[2]
def late_user(directory, task=None):
    if ".cagents-pruned-" not in directory.name:
        return in_use(directory, task)
    if recreate == "recreate":
        # As a build starting there would: a rename replaces only an empty one.
        (directory.parent / "target/debug").mkdir(parents=True)
    return 1
def late_writer(directory, cutoff):
    return None if ".cagents-pruned-" in directory.name else survey(directory, cutoff)
if sys.argv[3] == "user":
    pruner.in_use = late_user
else:
    pruner.survey = late_writer
sys.argv = [sys.argv[1]] + sys.argv[4:]
sys.exit(pruner.main())
"""

    def race(self, moment, recreate=""):
        path = self.target(self.roots / "lane/target")
        # A write in the race must read as later than the scan; a change time
        # from the kernel's coarse clock can trail it by a tick, so not by a
        # cutoff of now.
        self.real_idle()
        self.settle()
        command = [sys.executable, "-I", "-B", "-c", self.DRIVER, str(PRUNER), recreate, moment,
                   "--lock", str(self.root / "lock"), "--mirror", str(self.roots / "cargo-build"),
                   "--verbose", "--apply", "--max-idle", str(self.idle / 86400)]
        result = subprocess.run(command, env=self.env, capture_output=True, text=True,
                                timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        return path, result

    def test_a_process_that_opens_it_as_it_is_renamed_keeps_it(self):
        path, result = self.race("user")
        self.assertIn("used while it was being removed", result.stdout)
        self.assertEqual(os.listdir(self.roots / "lane"), ["target"])
        self.assertTrue((path / "debug/deps/libcrate.rlib").exists())

    def test_a_write_as_it_is_renamed_keeps_it(self):
        path, result = self.race("writer")
        self.assertIn("written while it was being removed", result.stdout)
        self.assertEqual(os.listdir(self.roots / "lane"), ["target"])
        self.assertTrue((path / "debug/deps/libcrate.rlib").exists())

    def test_a_copy_that_cannot_be_put_back_is_kept_aside(self):
        path, result = self.race("user", recreate="recreate")
        self.assertIn("cannot put it back", result.stderr)
        # The build's new directory, and the copy that a later run removes.
        names = sorted(os.listdir(self.roots / "lane"))
        self.assertEqual(len(names), 2)
        self.assertTrue(names[0].startswith(".target.cagents-pruned-"))
        self.assertTrue((self.roots / "lane" / names[0] / "debug/deps/libcrate.rlib").exists())
        self.assertEqual(os.listdir(path), ["debug"])

    def test_a_build_that_starts_after_removal_finds_no_directory(self):
        path = self.target(self.roots / "lane/target")
        self.settle()
        self.prune()
        self.assertFalse(path.exists())
        self.assertEqual(list((self.roots / "lane").iterdir()), [])


    # ---- Idle native-evidence tasks -----------------------------------------

    def full_task(self, path):
        """A task as sessions leave it: builds, fixture, seed, session state
        with its locks, logs, an older layout's installation, and shots."""
        self.evidence_task(path)
        (path / "fixture-seed/home").mkdir(parents=True)
        (path / "installation-before/bin").mkdir(parents=True)
        (path / "installation-before/bin/cagents").write_bytes(b"x" * 8192)
        (path / "session").mkdir()
        (path / "session/fixture-lifecycle.lock").write_text("")
        (path / "logs").mkdir()
        (path / "logs/session-after.log").write_text("log\n")
        (path / "demo-cwd").write_text("/somewhere\n")
        return path

    def reclaim(self, *arguments, **options):
        return self.prune("--evidence-task-days", str(self.idle / 86400),
                          "--evidence-tasks", str(self.roots / "cev"), *arguments, **options)

    def repository(self):
        """A repository whose .worktrees holds the remote route's checkouts."""
        repository = self.roots / "repo"
        repository.mkdir()
        git = ["git", "-C", str(repository), "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run(git + ["init", "-q"], check=True)
        (repository / "Cargo.toml").write_text("[workspace]\n")
        subprocess.run(git + ["add", "Cargo.toml"], check=True)
        subprocess.run(git + ["commit", "-qm", "init"], check=True)
        self.git = git
        return repository

    def checkout(self, repository, name, role):
        path = repository / ".worktrees" / f"cev-{name}-{role}"
        subprocess.run(self.git + ["worktree", "add", "-q", "--detach", str(path)], check=True)
        subprocess.run(self.git + ["update-ref", f"refs/native-evidence/{name}/{role}", "HEAD"], check=True)
        return path

    def refs(self, name):
        return subprocess.run(self.git + ["for-each-ref", "--format=%(refname)", f"refs/native-evidence/{name}/"],
                              capture_output=True, text=True, check=True).stdout.split()

    def test_an_idle_task_keeps_only_its_screenshots(self):
        task = self.full_task(self.roots / "cev/task")
        self.settle()
        output = self.reclaim(apply=False)
        self.assertIn(f"would reclaim {task}", output)
        self.assertTrue((task / "fixture-seed").exists())
        output = self.reclaim()
        self.assertIn(f"reclaimed {task}", output)
        self.assertIn("reclaimed 1 native-evidence tasks", output)
        self.assertEqual(sorted(os.listdir(task)), [".native-evidence", "reclaimed", "shots"])
        self.assertEqual((task / "shots/after-board.webp").read_bytes(), b"webp")
        self.assertIn("Its shots stay", (task / "reclaimed").read_text())
        # Nothing is left aside, and the reclaimed task is left alone after.
        self.assertEqual(os.listdir(self.roots / "cev"), ["task"])
        output = self.reclaim()
        self.assertIn("reclaimed 0 native-evidence tasks", output)
        self.assertIn(f"{task}\t", self.log.read_text())

    def test_a_task_used_within_its_days_stays_whole(self):
        task = self.full_task(self.roots / "cev/task")
        self.settle()
        self.reclaim("--evidence-task-days", "7")
        self.assertTrue((task / "fixture-seed").exists())
        # A new screenshot is use of the task too.
        self.real_idle()
        self.settle()
        (task / "shots/after-new.webp").write_bytes(b"webp")
        output = self.reclaim()
        self.assertTrue((task / "fixture-seed").exists())
        self.assertIn(f"keep {task / 'shots'}: written within", output)

    def test_the_reclaim_note_alone_does_not_make_a_task_recent(self):
        task = self.full_task(self.roots / "cev/task")
        self.real_idle()
        self.settle()
        self.reclaim()
        (task / "fixture").mkdir()
        self.settle()
        # Only the fixture made since counts, and it is idle by now.
        self.reclaim()
        self.assertFalse((task / "fixture").exists())

    def test_a_process_or_command_on_the_task_keeps_it(self):
        task = self.full_task(self.roots / "cev/task")
        self.settle()
        inside = subprocess.Popen(["sleep", "infinity"], cwd=task / "logs")
        self.addCleanup(inside.wait)
        self.addCleanup(inside.kill)
        output = self.reclaim()
        self.assertIn(f"keep {task}: process {inside.pid} uses it", output)
        self.assertTrue((task / "fixture-seed").exists())
        inside.kill()
        inside.wait()
        # A native-evidence command naming the task, as a session waiting
        # for a native slot does, holding nothing in it.
        script = self.root / "tool/scripts/native-evidence"
        script.parent.mkdir(parents=True)
        script.write_text("sleep infinity\n")
        command = subprocess.Popen(["bash", str(script), "--task", str(task), "start", "after"],
                                   start_new_session=True)
        self.addCleanup(command.wait)
        self.addCleanup(self.end_group, command.pid)
        output = self.reclaim()
        self.assertIn(f"keep {task}: process {command.pid} uses it", output)
        self.assertTrue((task / "fixture-seed").exists())

    def test_a_held_session_or_remote_lock_keeps_the_task(self):
        task = self.full_task(self.roots / "cev/task")
        remote_lock = self.roots / "cev-locks/task"
        remote_lock.parent.mkdir()
        remote_lock.write_text("")
        self.settle()
        for lock in (task / "session/fixture-lifecycle.lock", remote_lock):
            # Held by another open file description, as a command's own.
            with open(lock) as held:
                fcntl.flock(held, fcntl.LOCK_EX)
                output = self.reclaim(apply=True)
            self.assertIn(f"keep {task}: a native-evidence command holds its lock", output)
            self.assertTrue((task / "fixture-seed").exists())
        self.reclaim()
        self.assertFalse((task / "fixture-seed").exists())

    def test_the_remote_routes_checkouts_go_with_their_task(self):
        repository = self.repository()
        task = self.full_task(self.roots / "cev/task")
        checkouts = [self.checkout(repository, "task", role) for role in ("before", "after", "tool")]
        other = self.full_task(self.roots / "cev/other")
        (other / "shots/after-new.webp").write_bytes(b"webp")
        others = [self.checkout(repository, "other", "tool")]
        locked = self.checkout(repository, "kept", "tool")
        subprocess.run(self.git + ["worktree", "lock", str(locked)], check=True)
        self.real_idle()
        self.settle()
        (other / "shots/after-new.webp").write_bytes(b"webp")
        output = self.reclaim("--keep-checkout", str(repository))
        self.assertIn(f"reclaimed {task}", output)
        for checkout in checkouts:
            self.assertFalse(checkout.exists(), checkout)
        self.assertEqual(self.refs("task"), [])
        listed = subprocess.run(self.git + ["worktree", "list", "--porcelain"],
                                capture_output=True, text=True, check=True).stdout
        self.assertNotIn("cev-task-", listed)
        # A task in use keeps its checkouts, and a locked worktree stays.
        self.assertTrue(others[0].exists())
        self.assertEqual(self.refs("other"), ["refs/native-evidence/other/tool"])
        self.assertTrue(locked.exists())
        self.assertEqual(sorted(os.listdir(repository / ".worktrees")), ["cev-kept-tool", "cev-other-tool"])

    def test_checkouts_whose_task_is_gone_go_after_the_same_time(self):
        repository = self.repository()
        orphans = [self.checkout(repository, "gone-task", role) for role in ("after", "tool")]
        self.settle()
        output = self.reclaim("--keep-checkout", str(repository), "--evidence-task-days", "7")
        self.assertTrue(all(path.exists() for path in orphans))
        output = self.reclaim("--keep-checkout", str(repository))
        self.assertIn("native-evidence checkouts of a removed task", output)
        self.assertEqual(os.listdir(repository / ".worktrees"), [])
        self.assertEqual(self.refs("gone-task"), [])

    def test_a_task_elsewhere_never_takes_the_remote_routes_checkouts(self):
        repository = self.repository()
        task = self.full_task(self.roots / "elsewhere/task")
        mine = self.checkout(repository, "task", "tool")
        # The remote route's task of that name, which is not a task yet.
        (self.roots / "cev/task").mkdir(parents=True)
        self.settle()
        self.reclaim("--keep-checkout", str(repository))
        self.assertFalse((task / "fixture-seed").exists())
        self.assertTrue(mine.exists())


    def worktrees_listed(self):
        return subprocess.run(self.git + ["worktree", "list", "--porcelain"],
                              capture_output=True, text=True, check=True).stdout

    def test_a_worktree_named_as_the_routes_but_not_left_as_it_leaves_one_stays(self):
        repository = self.repository()
        worktrees = repository / ".worktrees"
        route = self.checkout(repository, "gone", "tool")
        # Somebody's own, on a branch, with work in progress.
        branch = worktrees / "cev-foo-after"
        subprocess.run(self.git + ["worktree", "add", "-q", "-b", "my-feature", str(branch)], check=True)
        (branch / "wip.txt").write_text("work\n")
        # Detached with no ref naming it, and detached at another commit than its ref's.
        unnamed = worktrees / "cev-bar-tool"
        subprocess.run(self.git + ["worktree", "add", "-q", "--detach", str(unnamed)], check=True)
        moved = self.checkout(repository, "baz", "before")
        subprocess.run(["git", "-C", str(moved), "-c", "user.name=t", "-c", "user.email=t@t",
                        "commit", "-q", "--allow-empty", "-m", "mine"], check=True)
        # The route's, but changed since, tracked, untracked or ignored.
        changed = self.checkout(repository, "qux", "after")
        (changed / "Cargo.toml").write_text("[workspace]\nmembers = []\n")
        untracked = self.checkout(repository, "quux", "after")
        (untracked / "notes.txt").write_text("notes\n")
        ignored = self.checkout(repository, "corge", "after")
        subprocess.run(self.git + ["config", "core.excludesFile", str(self.root / "excludes")], check=True)
        (self.root / "excludes").write_text("secret.env\n")
        (ignored / "secret.env").write_text("token\n")
        self.settle()
        output = self.reclaim("--keep-checkout", str(repository))
        self.assertFalse(route.exists())
        self.assertEqual(self.refs("gone"), [])
        for path in (branch, unnamed, moved, changed, untracked, ignored):
            self.assertTrue((path / "Cargo.toml").exists(), path)
            self.assertIn(f"worktree {path}\n", self.worktrees_listed())
        self.assertEqual((branch / "wip.txt").read_text(), "work\n")
        self.assertEqual((ignored / "secret.env").read_text(), "token\n")
        self.assertIn(f"keep {changed}: it holds changes to its commit", output)
        self.assertEqual(self.refs("baz"), ["refs/native-evidence/baz/before"])

    def test_a_namesake_worktree_in_use_keeps_the_task(self):
        repository = self.repository()
        task = self.full_task(self.roots / "cev/task")
        branch = repository / ".worktrees/cev-task-after"
        subprocess.run(self.git + ["worktree", "add", "-q", "-b", "mine", str(branch)], check=True)
        self.real_idle()
        self.settle()
        (branch / "wip.txt").write_text("work\n")
        output = self.reclaim("--keep-checkout", str(repository))
        self.assertIn(f"keep {branch}: written within", output)
        self.assertTrue((task / "fixture-seed").exists())
        self.assertTrue((branch / "wip.txt").exists())

    def test_a_reclaimed_task_takes_its_refs_even_without_checkouts(self):
        repository = self.repository()
        task = self.full_task(self.roots / "cev/task")
        subprocess.run(self.git + ["update-ref", "refs/native-evidence/task/after", "HEAD"], check=True)
        self.settle()
        self.reclaim("--keep-checkout", str(repository))
        self.assertFalse((task / "fixture-seed").exists())
        self.assertEqual(self.refs("task"), [])

    def test_a_checkout_that_cannot_move_puts_everything_back_as_it_was(self):
        repository = self.repository()
        task = self.full_task(self.roots / "cev/task")
        checkout = self.checkout(repository, "task", "tool")
        self.settle()
        worktrees = repository / ".worktrees"
        worktrees.chmod(0o555)
        self.addCleanup(worktrees.chmod, 0o755)
        output = self.reclaim("--keep-checkout", str(repository), status=1)
        self.assertIn(f"keep {task}: could not move it aside", output)
        self.assertTrue((task / "fixture-seed/home").exists())
        self.assertEqual(sorted(os.listdir(self.roots / "cev")), ["task"])
        self.assertEqual(self.refs("task"), ["refs/native-evidence/task/tool"])
        # Git's record of it is as it was: unlocked, and a working worktree.
        worktrees.chmod(0o755)
        self.assertNotIn("locked", self.worktrees_listed())
        subprocess.run(["git", "-C", str(checkout), "status", "-s"], check=True, capture_output=True)
        self.reclaim("--keep-checkout", str(repository))
        self.assertFalse(checkout.exists())
        self.assertNotIn("cev-task-tool", self.worktrees_listed())

    def test_the_next_run_finishes_an_interrupted_checkout_removal(self):
        repository = self.repository()
        renamed = self.checkout(repository, "gone", "tool")
        locked_only = self.checkout(repository, "gone", "after")
        ended = subprocess.Popen(["true"])
        ended.wait()
        for checkout in (renamed, locked_only):
            admin = Path(subprocess.run(["git", "-C", str(checkout), "rev-parse", "--absolute-git-dir"],
                                        capture_output=True, text=True, check=True).stdout.strip())
            (admin / "locked").write_text(f"scripts/prune-build-dirs is removing this native-evidence "
                                          f"checkout, process {ended.pid}\n")
        aside = renamed.with_name(f".{renamed.name}.cagents-pruned-{ended.pid}")
        renamed.rename(aside)
        # The record outlives a prune while its checkout is renamed aside.
        subprocess.run(self.git + ["worktree", "prune"], check=True)
        self.assertIn(str(renamed), self.worktrees_listed())
        self.settle()
        output = self.reclaim("--keep-checkout", str(repository))
        self.assertIn(f"removed {aside} (interrupted removal)", output)
        self.assertFalse(aside.exists())
        self.assertFalse(locked_only.exists())
        self.assertNotIn("cev-gone-", self.worktrees_listed())
        self.assertEqual(self.refs("gone"), [])

    def test_a_checkout_that_stays_keeps_its_ref(self):
        repository = self.repository()
        task = self.full_task(self.roots / "cev/task")
        before = self.checkout(repository, "task", "before")
        tool = self.checkout(repository, "task", "tool")
        (tool / "notes.txt").write_text("notes\n")
        # A ref whose checkout is already gone.
        subprocess.run(self.git + ["update-ref", "refs/native-evidence/task/after", "HEAD"], check=True)
        self.settle()
        self.reclaim("--keep-checkout", str(repository))
        self.assertFalse((task / "fixture-seed").exists())
        self.assertFalse(before.exists())
        self.assertTrue((tool / "notes.txt").exists())
        self.assertEqual(self.refs("task"), ["refs/native-evidence/task/tool"])

    def test_a_record_an_ended_run_left_locked_is_unlocked(self):
        repository = self.repository()
        task = self.full_task(self.roots / "cev/task")
        checkout = self.checkout(repository, "task", "tool")
        ended = subprocess.Popen(["true"])
        ended.wait()
        admin = Path(subprocess.run(["git", "-C", str(checkout), "rev-parse", "--absolute-git-dir"],
                                    capture_output=True, text=True, check=True).stdout.strip())
        (admin / "locked").write_text(f"scripts/prune-build-dirs is removing this native-evidence "
                                      f"checkout, process {ended.pid}\n")
        # Somebody else's lock stays.
        other = self.checkout(repository, "other", "tool")
        subprocess.run(self.git + ["worktree", "lock", "--reason", "mine", str(other)], check=True)
        # The task is in use, so its checkout stays, but `clean` can remove it again.
        self.reclaim("--keep-checkout", str(repository), "--evidence-task-days", "7")
        self.assertTrue((task / "fixture-seed").exists())
        self.assertFalse((admin / "locked").exists())
        self.assertIn("locked mine", self.worktrees_listed())
        subprocess.run(self.git + ["worktree", "remove", "--force", str(checkout)], check=True)

    def test_what_a_command_made_meanwhile_is_merged_with_never_replaced(self):
        pruner = load_script("prune_build_dirs", PRUNER)
        task = self.roots / "task"
        staging = self.roots / ".task.cagents-pruned-1"
        (staging / "logs").mkdir(parents=True)
        (staging / "logs/old.log").write_text("old\n")
        (staging / "logs/both.log").write_text("aside\n")
        (staging / "session").mkdir()
        (staging / "session/instance").write_text("1\n")
        # select_task made these again while the task was aside.
        (task / "logs").mkdir(parents=True)
        (task / "logs/both.log").write_text("new\n")
        (task / "session").mkdir()
        self.assertTrue(pruner.merge_back(staging / "session", task / "session"))
        self.assertEqual((task / "session/instance").read_text(), "1\n")
        self.assertFalse(pruner.merge_back(staging / "logs", task / "logs"))
        self.assertEqual((task / "logs/old.log").read_text(), "old\n")
        self.assertEqual((task / "logs/both.log").read_text(), "new\n")
        self.assertEqual((staging / "logs/both.log").read_text(), "aside\n")
        with self.assertRaises(FileExistsError):
            pruner.rename_noreplace(staging / "logs", task / "session")

    def lane(self, name="lane", files=("debug/cagents", "debug/deps/probe-0123")):
        """A linked worktree whose target holds executables as
        scripts/cargo-offload brings them back and lists them."""
        repository = self.roots / "repo"
        if not repository.exists():
            self.repository()
        path = repository / ".worktrees" / name
        subprocess.run(self.git + ["worktree", "add", "-q", "--detach", str(path)], check=True)
        admin = repository / ".git/worktrees" / name
        for file in files:
            (path / "target" / file).parent.mkdir(parents=True, exist_ok=True)
            (path / "target" / file).write_bytes(b"x" * 8192)
        load_script("cargo_offload", ROOT / "scripts/cargo-offload").list_offloaded(
            admin, path / "target", files)
        return path / "target", admin

    def offloaded(self, **options):
        return self.prune("--offloaded", str(self.roots / "repo/.git"), **options)

    def assert_offloaded_stay(self, target, admin, reason, **options):
        output = self.offloaded(**options)
        self.assertIn(reason, output)
        self.assertTrue((target / "debug/cagents").is_file())
        self.assertTrue((target / "debug/deps/probe-0123").is_file())
        self.assertTrue((admin / "cagents-offloaded.json").exists())

    def test_executables_another_host_built_go_once_idle_and_nothing_else_does(self):
        target, admin = self.lane()
        (target / ".check-format-cache").write_text("{}")
        (target / "debug/notes").write_text("unlisted\n")
        # The main checkout's, which nothing lists.
        main = self.roots / "repo/target/debug/cagents"
        main.parent.mkdir(parents=True)
        main.write_bytes(b"x")
        self.assertIn(f"would remove from {target}", self.offloaded(apply=False))
        self.assertTrue((target / "debug/cagents").exists())
        self.assertIn(f"removed from {target}", self.offloaded())
        self.assertEqual(sorted(str(path.relative_to(target)) for path in target.rglob("*")),
                         [".check-format-cache", "debug", "debug/notes"])
        self.assertTrue(main.exists())
        self.assertFalse((admin / "cagents-offloaded.json").exists())
        self.assertIn(str(target), self.log.read_text())

    def test_an_offloaded_executable_replaced_since_stays(self):
        target, _ = self.lane()
        (target / "debug/cagents").write_bytes(b"y" * 8192)
        self.offloaded()
        self.assertEqual((target / "debug/cagents").read_bytes(), b"y" * 8192)
        self.assertFalse((target / "debug/deps").exists())

    def test_offloaded_executables_stay_while_recent_used_or_being_built(self):
        target, admin = self.lane()
        self.idle = 3600
        self.assert_offloaded_stay(target, admin, "a build brought executables back lately")
        # Time passed for the list alone would not do: each file is dated too.
        pruner = load_script("prune_build_dirs", PRUNER)
        self.idle = 0
        cutoff = (admin / "cagents-offloaded.json").stat().st_ctime
        os.chmod(target / "debug/cagents", 0o755)
        with self.assertRaisesRegex(pruner.Kept, "written or changed lately"):
            pruner.prune_offloaded(admin, cutoff, True)
        build = os.open(admin, os.O_RDONLY)
        try:
            fcntl.flock(build, fcntl.LOCK_SH)
            self.assert_offloaded_stay(target, admin, "a build of it is running")
        finally:
            os.close(build)
        with open(target / "debug/cagents"):
            self.assert_offloaded_stay(target, admin, f"process {os.getpid()} uses it")

    def test_offloaded_executables_stay_where_cargo_builds_too(self):
        target, admin = self.lane()
        (target / ".rustc_info.json").write_text("{}")
        self.assert_offloaded_stay(target, admin, "Cargo builds in it here too")

    def test_no_symlink_leads_the_offloaded_removal_out_of_a_target(self):
        target, admin = self.lane()
        elsewhere = self.root / "elsewhere"
        target.rename(elsewhere)
        target.symlink_to(elsewhere)
        self.assert_offloaded_stay(target, admin, "a symlink")
        # Nor does one further down, whose files are the very ones listed.
        target.unlink()
        elsewhere.rename(target)
        (target / "debug/deps").rename(elsewhere)
        (target / "debug/deps").symlink_to(elsewhere)
        self.offloaded()
        self.assertTrue((elsewhere / "probe-0123").is_file())
        self.assertFalse((target / "debug/cagents").exists())

    def test_an_offloaded_list_cannot_name_a_file_outside_the_target(self):
        target, admin = self.lane()
        outside = target.parent / "work"
        outside.write_text("work\n")
        status = outside.stat()
        path = admin / "cagents-offloaded.json"
        state = [status.st_size, status.st_mtime_ns, status.st_ctime_ns, status.st_ino]
        for name in ("../work", str(outside)):
            path.write_text(json.dumps({name: state}))
            self.offloaded(status=1)
            self.assertTrue(outside.exists())
            self.assertTrue((target / "debug/cagents").exists())

    def test_offloaded_executables_go_back_when_used_as_they_are_removed(self):
        target, admin = self.lane()
        pruner = load_script("prune_build_dirs", PRUNER)
        users = iter((None, 42))
        pruner.in_use = lambda _: next(users)
        with self.assertRaisesRegex(pruner.Kept, "process 42 came to use it"):
            pruner.prune_offloaded(admin, time.time(), True)
        self.assertEqual(sorted(path.name for path in target.rglob("*") if path.is_file()),
                         ["cagents", "probe-0123"])
        # What a killed run left aside goes with the next.
        ended = subprocess.Popen(["true"])
        ended.wait()
        (target / "debug/cagents").rename(target / f"debug/.cagents.cagents-pruned-{ended.pid}")
        self.offloaded()
        self.assertFalse((target / "debug").exists())

    def test_what_a_killed_removal_left_goes_though_a_build_brought_the_file_back(self):
        target, admin = self.lane()
        ended = subprocess.Popen(["true"])
        ended.wait()
        left = target / f"debug/.cagents.cagents-pruned-{ended.pid}"
        (target / "debug/cagents").rename(left)
        (target / "debug/cagents").write_bytes(b"z" * 4096)
        load_script("cargo_offload", ROOT / "scripts/cargo-offload").list_offloaded(
            admin, target, ["debug/cagents"])
        # Of a process that still runs, or of no listed file: neither is ours to judge.
        running = target / f"debug/.cagents.cagents-pruned-{os.getpid()}"
        running.write_bytes(b"x")
        self.assert_offloaded_stay(target, admin, f"process {os.getpid()} may be removing cagents")
        running.unlink()
        other = target / f"debug/.notes.cagents-pruned-{ended.pid}"
        other.write_bytes(b"x")
        self.offloaded()
        self.assertEqual([path.name for path in target.rglob("*") if path.is_file()], [other.name])

    def test_it_reports_what_takes_the_space(self):
        repository = self.repository()
        self.checkout(repository, "task", "tool")
        task = self.full_task(self.roots / "cev/task")
        (task / "fixture-seed/home/big").write_bytes(b"x" * 3 * 2**20)
        output = self.prune("--usage", str(self.roots), "--keep-checkout", str(repository),
                            "--evidence-tasks", str(self.roots / "cev"), apply=False)
        lines = output.splitlines()
        self.assertRegex(lines[0], rf"^ +3 MiB  {self.roots / 'cev'}: native-evidence tasks")
        self.assertTrue(any(f"{repository / '.worktrees'}: worktrees" in line for line in lines), output)
        # A report removes nothing.
        self.assertTrue((task / "fixture-seed/home/big").exists())

if __name__ == "__main__":
    unittest.main()
