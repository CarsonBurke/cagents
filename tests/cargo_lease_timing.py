#!/usr/bin/python3
"""Lease phase contracts using a private journal and synthetic proc tree."""

import fcntl
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
import cargo_lease_timing as timing


class BuildThroughput(unittest.TestCase):
    def test_compares_only_recorded_phases_and_the_unit_store(self):
        with tempfile.TemporaryDirectory(prefix="cagents-throughput-") as directory:
            root = Path(directory)

            def log(path, rows):
                path.parent.mkdir(exist_ok=True)
                path.write_text("".join(json.dumps(row) + "\n" for row in rows))

            log(root / "leases.log", [
                {"time": 101, "slot": 0, "own": True, "queue_ms": 0},
                {"time": 102, "slot": 1, "own": False, "queue_ms": 12000},
                {"time": 103, "slot": 2, "own": False},
                {"time": 200, "slot": 3, "own": False, "queue_ms": 100000},
            ])
            log(root / "holds.log", [
                {"time": 102, "kind": "check:1", "own": False, "held": 8,
                 "warm_route": True, "phases": {"probe_fresh": True, "share_wait_ms": 0,
                                               "unit_store": {"hit": 2, "ms": 20}}},
                {"time": 103, "kind": "check:1", "own": False, "held": 32,
                 "phases": {"build_ms": 18000, "share_wait_ms": 12000, "conditional_shares": 1,
                            "conditional_blockers": ["slice_memory", "pressure", "slice_memory"]}},
                {"time": 104, "kind": "check:1", "own": False, "held": 10,
                 "phases": {"conditional_shares": 0, "conditional_blockers": ["slice_memory"],
                            "unit_store": {"hit": 4, "miss": 2, "kept": 1, "refused": 1, "ms": 30}}},
                # One of a hold's builds being fresh doesn't make the hold so.
                {"time": 105, "kind": "hold:test-lib", "own": False, "held": 10,
                 "warm_route": True, "phases": {"probe_fresh": True}},
            ])

            def compiled(time, slot, source, **more):
                return {"time": time, "slot": slot, "lane": "ui", "package": "p", "crate": "p", "mode": "test",
                        "tool": "rustc", "emit": "link", "cpu_ms": 10000, "status": 0, "source": source,
                        "store": "linked executable"} | more
            log(root / "compiles.jsonl.old", [compiled(50, "slot-1", "a"), compiled(110, "slot-0", "a")])
            log(root / "compiles.jsonl", [
                compiled(120, "slot-1", "a"), compiled(130, "slot-1", "a", lane="host"),
                compiled(140, "slot-1", "b", status=1), compiled(150, "slot-2", "b", store="kept"),
                compiled(160, "slot-2", None, store="libp.rlib names the slot"),
            ])

            command = Path(timing.__file__).with_name("build-throughput")
            result = subprocess.check_output(
                [sys.executable, str(command), str(root), "--since", "1970-01-01T00:01:40Z",
                 "--until", "1970-01-01T00:03:20Z"], text=True)
            report = json.loads(result)
            self.assertEqual(report["leases_per_hour"], 108)
            self.assertEqual(report["slot_wait"]["moved"], {"count": 1, "median_s": 12, "p90_s": 12})
            moved = report["completed_by_kind"]["check:1"]["moved"]
            self.assertEqual(moved["build"], {"count": 1, "median_s": 18, "p90_s": 18})
            self.assertEqual(moved["conditional_admission"], {
                "observed_leases": 2, "extra_share_leases": 1,
                "blockers": {"slice_memory": 2, "pressure": 1},
            })
            self.assertEqual(moved["exact_foreign_routes_confirmed_fresh_by_probe"], 1)
            held = report["completed_by_kind"]["hold:test-lib"]["moved"]
            self.assertEqual((held["exact_foreign_routes"], held["exact_foreign_routes_confirmed_fresh_by_probe"]), (1, 0))
            self.assertEqual(report["unit_store"], {"hit": 6, "miss": 2, "kept": 1, "refused": 1, "ms": 50,
                                                    "hit_share": 0.75})
            compiles = report["compiles"]
            self.assertEqual(compiles["total"], {"units": 6, "cpu_s": 60, "again_here_cpu_s": 10,
                                                 "again_elsewhere_cpu_s": 10})
            self.assertEqual(compiles["by_lane"]["host"]["again_here_cpu_s"], 10)
            self.assertEqual(compiles["unshared_cpu_s"], {"linked executable": 40, "names the slot": 10})
            self.assertEqual(list(compiles["costliest"]), ["p p test rustc link"])


class LeaseTiming(unittest.TestCase):
    def test_the_phases_of_a_holds_builds_add_up(self):
        for started, finished, lane in ((1, 3, "host"), (None, 4, "cli"), (7, 12, "host")):
            timing.record(self.journal, "sync_ms", 5)
            timing.record(self.journal, "lane", lane)
            if started:
                timing.record(self.journal, "run_started_ns", started * 10**9)
            timing.record(self.journal, "run_finished_ns", finished * 10**9)
        self.assertEqual(timing.summarize(self.journal),
                         {"version": 1, "sync_ms": 15, "run_ms": 7000, "lanes": ["cli", "host"]})
        # Tests that were cancelled don't count until the next command ends.
        for event, value in (("lane", "ui"), ("run_started_ns", 20 * 10**9), ("lane", "ui"),
                             ("run_finished_ns", 90 * 10**9)):
            timing.record(self.journal, event, value)
        self.assertEqual(timing.summarize(self.journal)["run_ms"], 7000)

    def test_a_full_record_takes_the_place_of_the_one_before_it(self):
        with patch.object(timing, "COMPILES_BYTES", 40):
            for unit in range(4):
                timing.record_compile(self.slot / "slot-0", {"unit": unit, "text": "x" * 10})
        self.assertEqual((self.slot / "compiles.jsonl.old").read_text().count("\n"), 2)
        self.assertFalse((self.slot / "compiles.jsonl").exists())

    def test_a_commands_lane_is_what_the_gate_takes_it_for(self):
        for command, lane in (("test --locked --package cagents --features cagents/ui", "ui"),
                              ("clippy -p cagents-ui-kit", "ui"), ("check --all-features", "ui"),
                              ("build --features=cagents/host --bin cagentsd", "host"),
                              ("clippy --package cagents-browser --features cef", "cef"),
                              ("test -pcagents-chat-host", "host"), ("test --package cagents-cli", "cli"),
                              ("test --package cagents -- --features ui", "cli")):
            self.assertEqual(timing.lane(command.split()), lane, command)

    def test_store_outcomes_are_counted_with_their_time(self):
        for outcome, elapsed in (("hit", 5), ("hit", 7), ("miss", 1), ("unheard-of", 1)):
            timing.record(self.journal, "unit_store", outcome, elapsed)
        self.assertEqual(timing.summarize(self.journal)["unit_store"], {"hit": 2, "miss": 1, "ms": 13})

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-lease-timing-")
        self.addCleanup(temporary.cleanup)
        self.slot = Path(temporary.name)
        self.generation = "1" * 32
        self.journal = timing.open_lease(self.slot, self.generation)
        self.assertIsNotNone(self.journal)

    def test_rollover_creates_a_private_generation_and_removes_only_old_journals(self):
        unrelated = self.slot / "lease-phases-not-a-generation.jsonl"
        unrelated.write_text("another file")
        self.assertIsNone(timing.open_lease(self.slot, "../outside"))
        self.assertEqual(stat.S_IMODE(self.journal.stat().st_mode), 0o600)
        current = timing.open_lease(self.slot, "2" * 32)
        self.assertEqual(current, timing.path_for(self.slot, "2" * 32))
        self.assertFalse(self.journal.exists())
        self.assertTrue(unrelated.is_file())

    def test_conditional_admissions_accumulate_and_only_report_known_blockers(self):
        timing.record(self.journal, "conditional_shares", 0)
        timing.record(self.journal, "conditional_blocker", "slice_memory")
        timing.record(self.journal, "conditional_blocker", "slice_memory")
        timing.record(self.journal, "conditional_blocker", "pressure")
        timing.record(self.journal, "conditional_blocker", ["reservation"])
        timing.record(self.journal, "conditional_blocker", "/private/location")
        timing.record(self.journal, "conditional_shares", 1)
        timing.record(self.journal, "conditional_shares", 2)
        timing.record(self.journal, "conditional_shares", 2048)
        timing.record(self.journal, "conditional_shares", True)
        self.assertEqual(timing.summarize(self.journal), {
            "version": 1, "conditional_shares": 3, "conditional_blockers": ["pressure", "slice_memory"],
        })

    def test_a_lease_reports_its_largest_forecast_and_peak(self):
        for event, value in (("forecast_bytes", 5 << 30), ("peak_bytes", 3 << 30),
                             ("forecast_bytes", 4 << 30), ("peak_bytes", 6 << 30),
                             ("peak_bytes", 0), ("peak_bytes", 2**51), ("peak_bytes", 1.5),
                             ("conditional_blocker", "settling")):
            timing.record(self.journal, event, value)
        self.assertEqual(timing.summarize(self.journal), {
            "version": 1, "forecast_bytes": 5 << 30, "peak_bytes": 6 << 30,
            "conditional_blockers": ["settling"],
        })

    def test_completed_and_partial_phases_keep_exact_and_sampled_times_separate(self):
        timing.record(None, "status", 0)
        timing.record(str(self.journal), "sync_ms", 19)
        timing.record(self.journal, "prepare_ms", 24)
        timing.record(self.journal, "probe_ms", 50)
        timing.record(self.journal, "probe_ms", 5)
        timing.record(self.journal, "share_wait_ms", 132)
        timing.record(self.journal, "share_wait_ms", 11)
        timing.record(self.journal, "build_ms", 1234)
        timing.record(self.journal, "combined_ms", 867)
        timing.record(self.journal, "run_started_ns", 500_000_000)
        timing.record(self.journal, "compiler", "cagents", "0.2.7", "test", 1000, None)
        timing.record(self.journal, "compiler", "cagents", "0.2.7", "test", 200, 20)
        timing.record(self.journal, "compiler", "cagents", "0.2.7", "lib", 20, None)
        timing.record(self.journal, "compiler", "/private/checkouts/source", "0.2.7", "lib", 3, None)
        self.assertNotIn("run_ms", timing.summarize(self.journal))
        timing.record(self.journal, "run_finished_ns", 523_000_000)
        timing.record(self.journal, "status", -15)
        timing.record(self.journal, "build_ms", float("inf"))
        summary = timing.summarize(self.journal)
        self.assertEqual(summary, {
            "version": 1, "sync_ms": 19, "prepare_ms": 24, "probe_ms": 55, "share_wait_ms": 143,
            "build_ms": 1234, "combined_ms": 867, "run_ms": 23, "status": -15,
            "compiler": {"groups": [
                {"crate": "cagents", "version": "0.2.7", "mode": "test", "units": 2, "rustc_ms": 1200,
                 "link_sample_lower_bound_ms": 20, "link_sampled_units": 1},
                {"crate": "cagents", "version": "0.2.7", "mode": "lib", "units": 1, "rustc_ms": 20},
            ], "units": 3, "rustc_ms": 1220, "omitted_groups": 0, "omitted_units": 0},
        })
        self.assertNotIn("private", self.journal.read_text())

    def test_writer_contention_and_untrusted_files_do_not_block_or_write(self):
        with self.journal.open("rb") as owner:
            fcntl.flock(owner, fcntl.LOCK_EX | fcntl.LOCK_NB)
            timing.record(self.journal, "build_ms", 12)
        self.assertIsNone(timing.summarize(self.journal))
        self.journal.chmod(0o644)
        timing.record(self.journal, "build_ms", 12)
        self.assertEqual(self.journal.read_bytes(), b"")
        target = self.slot / "target"
        target.write_text("do not touch")
        self.journal.unlink()
        self.journal.symlink_to(target)
        timing.record(self.journal, "status", 0)
        self.assertIsNone(timing.summarize(self.journal))
        self.assertEqual(target.read_text(), "do not touch")

    def test_summary_prefers_expensive_groups_and_accounts_for_omission(self):
        for i in range(200):
            timing.record(self.journal, "compiler", f"crate-{i}", "0.2.7", "lib", i, None)
        summary = timing.summarize(self.journal)
        self.assertLessEqual(len(json.dumps(summary)), timing.SUMMARY_BYTES)
        compiler = summary["compiler"]
        self.assertEqual(compiler["groups"][0]["crate"], "crate-199")
        self.assertEqual(compiler["rustc_ms"], sum(range(200)))
        kept = len(compiler["groups"])
        self.assertLess(kept, 200)
        self.assertEqual(compiler["omitted_groups"], 200 - kept)
        self.assertEqual(compiler["omitted_units"], 200 - kept)

    def test_compiler_budget_keeps_room_for_completion_markers(self):
        with self.journal.open("wb") as file:
            file.seek(timing.COMPILER_BYTES - 1)
            file.write(b"\n")
        timing.record(self.journal, "compiler", "cagents", "0.2.7", "test", 10, None)
        timing.record(self.journal, "status", 0)
        self.assertEqual(timing.summarize(self.journal), {"version": 1, "status": 0, "journal_full": True})

    def test_compiler_context_captures_completed_unit_without_changing_process(self):
        compiler = unittest.mock.Mock(pid=123, returncode=9)
        with patch.dict(os.environ, {"CARGO_PKG_NAME": "owned-crate", "CARGO_PKG_VERSION": "1.2.3"}), \
                patch.object(timing.time, "monotonic_ns", return_value=31_000_000):
            with timing.compiler_unit(self.journal, compiler, ["rustc", "--crate-name=owned_crate",
                                      "--crate-type=lib", "--emit=metadata,dep-info"], 1_000_000):
                pass
        group = timing.summarize(self.journal)["compiler"]["groups"][0]
        self.assertEqual(group, {"crate": "owned-crate", "version": "1.2.3", "mode": "lib",
                                 "units": 1, "rustc_ms": 30})
        self.assertEqual(compiler.mock_calls, [])

    def test_proc_sampler_follows_driver_children_and_ignores_wrong_parent_or_zombie(self):
        proc = self.slot / "proc"

        def process(pid, name, parent, start, children="", state="S", thread=None):
            path = proc / str(pid)
            tasks = path / "task" / str(thread or pid)
            tasks.mkdir(parents=True)
            fields = " ".join(["0"] * 17 + [str(start), "0", "0"])
            (path / "stat").write_text(f"{pid} ({name}) {state} {parent} {fields}\n")
            (tasks / "children").write_text(children)

        process(100, "rustc", 1, 1000, "200 300 400 ", thread=110)
        process(200, "cc", 100, 2000, "201 ")
        process(201, "ld.lld", 200, 2010)
        process(300, "rust-lld", 10, 3000)
        process(400, "mold", 100, 4000, state="Z")
        with patch.object(timing, "PROC", proc):
            self.assertEqual(timing.linker_sample(100, 1000), {(201, 2010)})
            self.assertIsNone(timing.linker_sample(100, 1001))

    def test_linker_lower_bound_excludes_both_scan_durations(self):
        now = 0

        def scan(pid, start_tick):
            nonlocal now
            now += 20_000_000
            return {(201, 2010)}

        def wait(period):
            nonlocal now
            now += 100_000_000

        stop = unittest.mock.Mock()
        stop.is_set.side_effect = [False, False, True]
        stop.wait.side_effect = wait
        elapsed = [0]
        with patch.object(timing, "process_state", return_value=("rustc", 1, 1000)), \
                patch.object(timing, "linker_sample", side_effect=scan), \
                patch.object(timing.time, "monotonic_ns", side_effect=lambda: now):
            timing.observe_linkers(100, stop, elapsed)
        self.assertEqual(elapsed, [100_000_000])


if __name__ == "__main__":
    unittest.main()
