#!/usr/bin/env python3
"""Compiled units shared between build slots (scripts/cargo_unit_store.py)."""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
WRAPPER = ROOT / "scripts/cargo-incremental-retry.py"
HANG_GUARD = 60


class SharedUnits(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-unit-store-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.runs = self.root / "runs"
        # Reads the sources as rustc would, honors the path remapping, and
        # reports what it read and made.
        self.rustc = self.root / "rustc"
        self.rustc.write_text(textwrap.dedent(f"""\
            #!{sys.executable}
            import json, os, sys, time
            from pathlib import Path
            args = sys.argv[1:]
            def option(name):
                return next((args[i + 1] if a == name else a.partition("=")[2]
                             for i, a in enumerate(args) if a == name or a.startswith(name + "=")), None)
            with open({str(self.runs)!r}, "a") as runs:
                runs.write(option("--crate-name") + "\\n")
            time.sleep(float(os.environ.get("FIXTURE_SECONDS", 0)))
            remap = option("--remap-path-prefix")
            text = "".join(Path(name).read_text() for name in ("lib.rs", "module.rs"))
            here = os.getcwd()
            if remap:
                old, _, new = remap.partition("=")
                here = here.replace(old, new)
            root = os.environ.get("CAGENTS_CHECKOUT_ROOT")
            made = "\\n".join([text, here, str(root), os.environ.get("TRACKED", "")])
            if os.environ.get("FIXTURE_LEAK"):
                made += os.getcwd()
            out, stem = Path(option("--out-dir")), option("--crate-name") + "-0123"
            kinds = option("--emit").split(",")
            script = option("--crate-name").startswith("build_script_")
            for kind, suffix in (("metadata", "rmeta"), ("link", "so" if option("--crate-type") == "proc-macro" else "rlib")):
                if kind in kinds and script:
                    (out / stem).write_text(made)
                    (out / stem).chmod(0o755)
                elif kind in kinds:
                    (out / f"lib{{stem}}.{{suffix}}").write_text(kind + made)
                    print(json.dumps({{"$message_type": "artifact", "artifact": str(out / f"lib{{stem}}.{{suffix}}")}}),
                          file=sys.stderr)
            print(json.dumps({{"$message_type": "diagnostic", "message": "unused", "in": here}}), file=sys.stderr)
            crash = Path(os.environ.get("FIXTURE_CRASH_ONCE", "/nonexistent"))
            if crash.exists():
                crash.unlink()
                sys.exit(101)
            (out / f"{{stem}}.d").write_text(
                f"{{out}}/{{stem}}.d: lib.rs module.rs\\n\\nlib.rs:\\nmodule.rs:\\n\\n"
                f"# env-dep:CAGENTS_CHECKOUT_ROOT={{root}}\\n# env-dep:TRACKED"
                + (f"={{os.environ['TRACKED']}}" if "TRACKED" in os.environ else "") + "\\n")
            sys.exit(int(os.environ.get("FIXTURE_STATUS", 0)))
            """))
        self.rustc.chmod(0o755)

    def slot(self, name):
        slot = self.root / name
        package = slot / "src/crates/kit"
        (package / "src").mkdir(parents=True)
        (package / "i18n").mkdir()
        (slot / "src/Cargo.toml").write_text("[workspace]")
        (package / "Cargo.toml").write_text("[package]")
        (package / "i18n/en.ftl").write_text("hello = Hello")
        (slot / "src/lib.rs").write_text("mod module;")
        (slot / "src/module.rs").write_text("pub fn f() {}")
        out = slot / "src/target/debug/deps"
        out.mkdir(parents=True)
        (out / "libdep-1.rmeta").write_text("dep metadata")
        (out / "libdep-1.rlib").write_text("dep code")
        self.below(slot, "nothing")
        return slot

    def below(self, slot, digest):
        os.setxattr(slot / "src/target/debug/deps/libdep-1.rmeta", "user.cagents.below", digest.encode())

    def compile(self, slot, *, flags=(), emit="dep-info,metadata,link", kind="lib", setting="1", wrapper=WRAPPER,
                start_new_session=False, crate="kit", **overrides):
        source = slot / "src"
        out = source / "target/debug/deps"
        env = os.environ | {
            "CAGENTS_UNIT_STORE": setting, "CAGENTS_OFFLOAD_SLOT": str(slot),
            "CAGENTS_BUILD_OFFLOAD_BUILD_DIR": str(source / "target"),
            "CAGENTS_BUILD_OFFLOAD_WORKSPACE_DIRS": json.dumps([str(source / "crates/kit")]),
            "CARGO_MANIFEST_DIR": str(source / "crates/kit"), "CAGENTS_CHECKOUT_ROOT": str(source),
        } | overrides
        return subprocess.run(
            [str(wrapper), str(self.rustc), "--crate-name", crate, "--crate-type", kind, "--emit=" + emit,
             "--out-dir", str(out), "-C", f"incremental={source}/target/debug/incremental",
             "-Cmetadata=77", "-C", "extra-filename=-0123", "-L", f"dependency={out}",
             "--extern", f"dep={out}/libdep-1.rmeta", *flags],
            cwd=source, env=env, capture_output=True, text=True, timeout=HANG_GUARD,
            start_new_session=start_new_session)

    def ran(self):
        return len(self.runs.read_text().splitlines()) if self.runs.exists() else 0

    def output(self, slot, name):
        return (slot / "src/target/debug/deps" / name).read_text()

    def assert_compiles(self, slot, **options):
        before = self.ran()
        result = self.compile(slot, **options)
        self.assertEqual((result.returncode, self.ran()), (0, before + 1), result.stderr)
        return result

    def assert_served(self, slot, **options):
        before = self.ran()
        result = self.compile(slot, **options)
        self.assertEqual((result.returncode, self.ran()), (0, before), result.stderr)
        return result

    def test_another_slot_gets_the_outputs_and_diagnostics_with_its_own_paths(self):
        first, second = self.slot("slot-1"), self.slot("slot-10")
        compiled = self.assert_compiles(first)
        served = self.assert_served(second)
        self.assertEqual(served.stderr, compiled.stderr.replace(str(first), str(second)))
        self.assertIn(f'"in": "{second}/src"', served.stderr)
        for name in ("libkit-0123.rmeta", "libkit-0123.rlib"):
            self.assertEqual(self.output(first, name), self.output(second, name))
            self.assertNotIn(str(self.root), self.output(first, name))
        for slot in (first, second):
            # Cargo compares these with the environment it set.
            self.assertIn(f"CAGENTS_CHECKOUT_ROOT={slot}/src\n", self.output(slot, "kit-0123.d"))
            self.assertIn(f"{slot}/src/target/debug/deps/kit-0123.d: lib.rs", self.output(slot, "kit-0123.d"))

    def test_a_long_compile_is_recorded_by_what_it_was_of(self):
        slots = [self.slot(f"slot-{index}") for index in range(3)]
        (slots[2] / "src/module.rs").write_text("pub fn changed() {}")
        self.assert_compiles(slots[0])
        # These say why the store didn't save the compile, and that the
        # second slot repeated the first one's work.
        long = {"FIXTURE_SECONDS": "1.1", "FIXTURE_LEAK": "1", "CAGENTS_BUILD_LANE": "ui",
                "CARGO_PKG_NAME": "cagents-kit"}
        self.assert_compiles(slots[0], **long, TRACKED="set")
        self.assert_compiles(slots[1], **long, TRACKED="set")
        self.assert_compiles(slots[2], **long, TRACKED="set")
        self.assert_compiles(slots[2], FIXTURE_SECONDS="1.1", kind="bin")
        rows = [json.loads(line) for line in (self.root / "compiles.jsonl").read_text().splitlines()]
        self.assertEqual([(row["slot"], row["lane"], row["package"], row["mode"], row["emit"], row["store"])
                          for row in rows],
                         [(f"slot-{index}", "ui", "cagents-kit", "lib", "link", "libkit-0123.rmeta names the slot")
                          for index in range(3)]
                         + [("slot-2", None, "kit", "bin", "link", "linked executable")])
        self.assertEqual(rows[0]["source"], rows[1]["source"])
        self.assertEqual(len({row["source"] for row in rows}), 3)
        for row in rows:
            self.assertGreaterEqual(row["ms"], 1100)
            self.assertLess(row["cpu_ms"], row["ms"])

    def test_anything_the_compile_read_makes_it_compile_again(self):
        self.assert_compiles(self.slot("slot-0"))
        changes = {
            "source": ("src/module.rs", "pub fn g() {}"),
            "dependency metadata": ("src/target/debug/deps/libdep-1.rmeta", "other metadata"),
            "file a macro may read": ("src/crates/kit/i18n/en.ftl", "hello = Hi"),
            "package manifest": ("src/crates/kit/Cargo.toml", "[package] # changed"),
            "workspace manifest": ("src/Cargo.toml", "[workspace] # changed"),
            "lint settings above the package": ("src/clippy.toml", "msrv = '1.0'"),
        }
        for index, (what, (name, text)) in enumerate(changes.items(), 1):
            with self.subTest(what):
                slot = self.slot(f"slot-{index}")
                (slot / name).write_text(text)
                self.below(slot, "nothing")
                self.assert_compiles(slot)
        slot = self.slot("slot-9")
        for what, options in {
            "tracked variable": {"TRACKED": "set"}, "macro variable": {"CARGO_PKG_VERSION": "9.9.9"},
            "flag": {"flags": ("--cfg", "other")}, "emit": {"emit": "dep-info,metadata"},
        }.items():
            with self.subTest(what):
                self.assert_compiles(slot, **options)

    def test_a_dependency_that_changed_only_in_code_still_matches(self):
        self.assert_compiles(self.slot("slot-0"))
        slot = self.slot("slot-1")
        (slot / "src/target/debug/deps/libdep-1.rlib").write_text("other code")
        self.assert_served(slot)

    def test_metadata_below_a_dependency_counts_though_the_dependency_is_the_same(self):
        self.assert_compiles(self.slot("slot-0"))
        slot = self.slot("slot-1")
        self.below(slot, "something else")
        self.assert_compiles(slot)
        os.removexattr(slot / "src/target/debug/deps/libdep-1.rmeta", "user.cagents.below")
        self.assert_compiles(slot)

    def test_metadata_says_what_lies_below_it_whether_compiled_or_served(self):
        def mark(slot):
            return os.getxattr(slot / "src/target/debug/deps/libkit-0123.rmeta", "user.cagents.below")
        first, second, third = (self.slot(f"slot-{index}") for index in range(3))
        self.assert_compiles(first)
        self.assert_served(second)
        self.assertEqual(mark(first), mark(second))
        self.below(third, "something else")
        self.assert_compiles(third)
        self.assertNotEqual(mark(first), mark(third))

    def test_a_retried_compile_is_not_kept_but_still_counts_below_others(self):
        slot, crash = self.slot("slot-0"), self.root / "crash"
        crash.touch()
        before = self.ran()
        result = self.compile(slot, FIXTURE_CRASH_ONCE=str(crash))
        self.assertEqual((result.returncode, self.ran()), (0, before + 2), result.stderr)
        self.assertTrue(os.getxattr(slot / "src/target/debug/deps/libkit-0123.rmeta", "user.cagents.below"))
        self.assertEqual(list((self.root / "unit-store").glob("v1/*/*/*/entry.json")), [])

    def test_a_unit_found_too_old_to_look_at_is_found_again_once_compiled(self):
        slot = self.slot("slot-0")
        module = slot / "src/module.rs"
        original = module.read_text()
        self.assert_compiles(slot)
        entry, = (self.root / "unit-store").glob("v1/*/*/*/entry.json")
        record = entry.read_text()
        os.utime(entry, (1, 1))
        for index in range(64):
            newer = entry.parent.with_name(f"newer-{index}")
            newer.mkdir()
            changed = json.loads(record)
            changed["inputs"][0][1] = "other"
            (newer / "entry.json").write_text(json.dumps(changed))
        self.assertEqual(module.read_text(), original)
        self.assert_compiles(slot)
        self.assert_served(slot)

    def test_a_native_archive_counts_by_content(self):
        # Named by a flag, and found beside the build script's other output.
        for flags in (("-l", "static=native"), ("-lstatic:+whole-archive=alias:native",), ()):
            with self.subTest(flags):
                name = f"slot-{self.ran()}"
                results = []
                for index, code in enumerate(("fast", "fast", "safe")):
                    slot = self.slot(f"{name}{index}")
                    made = slot / "src/target/debug/build/kit-1/out"
                    made.mkdir(parents=True)
                    (made / "libnative.a").write_text(code)
                    before = self.ran()
                    options = {"flags": ("-L", f"native={made}", *flags), "OUT_DIR": str(made)}
                    self.assertEqual(self.compile(slot, **options).returncode, 0)
                    results.append(self.ran() - before)
                self.assertEqual(results, [1, 0, 1])

    def test_a_native_archive_that_is_not_found_compiles_untouched(self):
        for index in range(2):
            self.assert_compiles(self.slot(f"slot-{index}"), flags=("-l", "static=nowhere"))

    def test_returning_to_earlier_sources_finds_the_earlier_unit(self):
        slot = self.slot("slot-0")
        self.assert_compiles(slot)
        original = (slot / "src/module.rs").read_text()
        (slot / "src/module.rs").write_text("pub fn g() {}")
        self.assert_compiles(slot)
        (slot / "src/module.rs").write_text(original)
        self.assert_served(slot)
        self.assertIn("pub fn f", self.output(slot, "libkit-0123.rlib"))

    def test_outputs_that_name_their_slot_are_not_shared(self):
        self.assert_compiles(self.slot("slot-0"), FIXTURE_LEAK="1")
        self.assert_compiles(self.slot("slot-1"), FIXTURE_LEAK="1")
        rows = [json.loads(line) for line in (self.root / "unit-store/unit-store.jsonl").read_text().splitlines()]
        self.assertEqual([(row["slot"], row["crate"], row["refused"]) for row in rows],
                         [(slot, "kit", "libkit-0123.rmeta names the slot") for slot in ("slot-0", "slot-1")])

    def test_a_failed_compile_is_not_kept(self):
        slot = self.slot("slot-0")
        self.assertEqual(self.compile(slot, FIXTURE_STATUS="1").returncode, 1)
        self.assert_compiles(slot)

    def test_an_executable_or_a_macro_of_unknown_parts_compiles_untouched(self):
        for options in ({"kind": "bin"}, {"flags": ("--test",)}, {"kind": "proc-macro"}):
            with self.subTest(options):
                slot = self.slot(f"slot-{self.ran()}")
                self.assert_compiles(slot, **options)
                suffix = "so" if options.get("kind") == "proc-macro" else "rlib"
                self.assertIn(f"{slot}/src", self.output(slot, f"libkit-0123.{suffix}"))
        self.assertFalse((self.root / "unit-store").exists())

    def test_checking_a_test_target_is_shared(self):
        options = {"flags": ("--test",), "emit": "dep-info,metadata"}
        self.assert_compiles(self.slot("slot-0"), **options)
        self.assert_served(self.slot("slot-1"), **options)

    def test_a_damaged_entry_compiles(self):
        self.assert_compiles(self.slot("slot-0"))
        entry, = (self.root / "unit-store").glob("v1/*/*/*/entry.json")
        library = entry.with_name("libkit-0123.rlib")
        whole = library.read_text()
        library.write_text(whole[:-1])
        self.assert_compiles(self.slot("slot-1"))
        library.write_text(whole)
        self.assert_served(self.slot("slot-2"))  # Compiling it kept it whole.
        entry.write_text("{")
        self.assert_compiles(self.slot("slot-3"))
        self.assert_served(self.slot("slot-4"))

    def test_nothing_is_left_beside_the_outputs(self):
        slot = self.slot("slot-0")
        self.assert_compiles(slot)
        other = self.slot("slot-1")
        self.assert_served(other)
        for made in (slot, other):
            self.assertEqual({path.name for path in (made / "src/target/debug/deps").iterdir()},
                             {"libdep-1.rmeta", "libdep-1.rlib", "libkit-0123.rmeta", "libkit-0123.rlib",
                              "kit-0123.d"})
            self.assertEqual([path for path in (made / "src/target").glob(".cagents-units/*")], [])

    def test_a_store_that_cannot_be_written_leaves_the_compile_alone(self):
        slot = self.slot("slot-0")
        (slot / "src/target/.cagents-units").write_text("in the way")
        self.assert_compiles(slot)
        (self.root / "unit-store").write_text("in the way")
        self.assert_compiles(self.slot("slot-1"))

    def test_the_store_drops_what_was_used_longest_ago(self):
        store = self.root / "unit-store/v1"
        slot = self.slot("slot-0")
        for flag in ("old", "new"):
            self.assert_compiles(slot, flags=("--cfg", flag))
        entries = {path: "old" if index == 0 else "new" for index, path in enumerate(
            sorted(store.glob("*/*/*/entry.json"), key=lambda path: path.stat().st_mtime_ns))}
        self.assertEqual(sorted(entries.values()), ["new", "old"])
        # Room for one of the two, once the last look is long enough ago.
        old, new = entries
        for library in (old.with_name("libkit-0123.rlib"), new.with_name("libkit-0123.rlib")):
            os.truncate(library, 700 * 1024 ** 2)
        os.utime(store / "trimmed", (1, 1))
        with patch.dict(os.environ, {"CAGENTS_UNIT_STORE_GIB": "4" if self.pressed() else "1"}):
            self.assert_compiles(slot, flags=("--cfg", "newest"))
        self.assertEqual((old.parent.parent.exists(), new.exists()), (False, True))
        self.assertEqual(list(store.glob("staged-*")), [])

    def test_crates_from_outside_the_repository_are_not_dropped_for_its_own(self):
        store = self.root / "unit-store/v1"
        slot = self.slot("slot-0")
        registry = self.root / "registry/serde"
        registry.mkdir(parents=True)
        vendored = slot / "src/vendor/cosmic"
        vendored.mkdir(parents=True)
        self.assert_compiles(slot, crate="serde", CARGO_MANIFEST_DIR=str(registry))
        self.assert_compiles(slot, crate="cosmic", CARGO_MANIFEST_DIR=str(vendored))
        self.assert_compiles(slot, flags=("--cfg", "old"))
        # The repository's own is newer, yet the only one over its budget.
        entries = {json.loads(path.read_text())["crate"]: path for path in store.glob("*/*/*/entry.json")}
        self.assertEqual(sorted(entries), ["cosmic", "kit", "serde"])
        for crate, path in entries.items():
            os.truncate(path.with_name(f"lib{crate}-0123.rlib"), 1100 * 1024 ** 2)
        os.utime(store / "trimmed", (1, 1))
        with patch.dict(os.environ, {"CAGENTS_UNIT_STORE_GIB": "4" if self.pressed() else "1"}):
            self.assert_compiles(slot, flags=("--cfg", "new"))
        self.assertEqual({crate: path.exists() for crate, path in entries.items()},
                         {"cosmic": True, "kit": False, "serde": True})

    def pressed(self):
        return shutil.disk_usage(self.root).free < 80 * 1024 ** 3

    def test_verifying_compiles_and_notes_whether_the_store_agreed(self):
        self.assert_compiles(self.slot("slot-0"))
        self.assert_compiles(self.slot("slot-1"), setting="verify")
        row = json.loads((self.root / "unit-store/unit-store.jsonl").read_text())
        self.assertEqual((row["same_inputs"], row["same"]), (True, {".rmeta": True, ".rlib": True}))

    def test_it_can_be_turned_off_for_a_command_or_the_host(self):
        self.assert_compiles(self.slot("slot-0"))
        second = self.slot("slot-1")
        self.assert_compiles(second, setting="0")
        self.assertIn(f"{second}/src", self.output(second, "libkit-0123.rlib"))
        (self.root / "unit-store/off").touch()
        self.assert_compiles(self.slot("slot-2"))

    def test_a_probe_serves_a_stored_unit_and_ends_at_any_other(self):
        probe = self.root / "probe"
        probe.mkdir()
        options = {"wrapper": ROOT / "scripts/cargo-gate-rustc-guard", "start_new_session": True,
                   "CAGENTS_BUILD_PROBE_DIRECTORY": str(probe), "CAGENTS_BUILD_PROBE_RUSTC_WRAPPER": str(WRAPPER)}
        slot = self.slot("slot-1")
        self.assertEqual(self.compile(slot, **options).returncode, -signal.SIGKILL)
        self.assertEqual((self.ran(), (probe / "compiles").exists()), (0, True))
        (probe / "compiles").unlink()
        self.assert_compiles(self.slot("slot-0"))
        self.assert_served(slot, **options)
        self.assertFalse((probe / "compiles").exists())

    def test_a_build_script_is_shared_and_runs(self):
        options = {"kind": "bin", "crate": "build_script_build", "emit": "dep-info,link"}
        results = []
        for index in range(2):
            slot = self.slot(f"slot-{index}")
            os.setxattr(slot / "src/target/debug/deps/libdep-1.rlib", "user.cagents.origin",
                        json.dumps(["key", "entry", []]).encode())
            before = self.ran()
            self.assertEqual(self.compile(slot, **options).returncode, 0)
            results.append(self.ran() - before)
            self.assertTrue(os.access(slot / "src/target/debug/deps/build_script_build-0123", os.X_OK))
        self.assertEqual(results, [1, 0])

    def test_a_macro_is_shared_once_what_it_links_is_known(self):
        for index, code in enumerate(("pub fn f() {}", "pub fn f() {}", "pub fn changed() {}")):
            slot = self.slot(f"slot-{index}")
            # Leave the library's metadata alone: the macro links its code.
            (slot / "src/target/debug/deps/libdep-1.rlib").unlink()
            library = slot / "src/target/debug/deps/libdep-1.rlib"
            library.write_text(code)
            os.setxattr(library, "user.cagents.origin", json.dumps([code, "entry", []]).encode())
            before = self.ran()
            self.assertEqual(self.compile(slot, kind="proc-macro").returncode, 0)
            self.assertEqual(self.ran() - before, (1, 0, 1)[index], code)


if __name__ == "__main__":
    unittest.main()
