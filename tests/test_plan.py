#!/usr/bin/python3
"""Choose tests for edits to a small workspace of path crates; nothing compiles."""
import contextlib
import io
import json
import os
from pathlib import Path
import posixpath
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import cargo_reach
import lane_manifest
import script_loader

test_plan = script_loader.load_repo_script(ROOT, "scripts/test-plan", name="test_plan")

LANES = {
    "cli": "--locked --no-default-features --package cagents --package cagents-cli --package leaf",
    "host": "--locked --no-default-features --package cagents --package cagents-chat-host --package cagents-host"
            " --package leaf --features cagents/host",
    "host_opt_in": "cagents-host/slow",
    "ui": "--locked --no-default-features --package cagents --package cagents-ui --package leaf --features cagents/ui",
    "editor": "--package ceditor",
    "dictate": "--package dictate",
    "cef": "--package browser",
}
SHARED = '{ path = "../..", default-features = false }'
PACKAGES = {
    ".": ("cagents", 'host = ["leaf/host"]\nui = []\ntest-support = []', 'leaf = { path = "crates/leaf" }', ""),
    "crates/leaf": ("leaf", "host = []", "", ""),
    "crates/cagents-cli": ("cagents-cli", "", f"cagents = {SHARED}", ""),
    "crates/cagents-chat-host": ("cagents-chat-host", "", f"cagents = {SHARED}", ""),
    "crates/cagents-host": ("cagents-host", "slow = []", f"cagents = {SHARED}",
                            'cagents = { path = "../..", features = ["test-support"] }'),
    "crates/cagents-ui": ("cagents-ui", "", f"cagents = {SHARED}", ""),
    "crates/ceditor": ("ceditor", "", "", ""),
    "crates/dictate": ("dictate", "", "", ""),
    "crates/browser": ("browser", "", "", ""),
}


class Workspace(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="test-plan-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        for directory, (name, features, dependencies, dev) in PACKAGES.items():
            members = f"[workspace]\nmembers = {json.dumps([*PACKAGES])}\nresolver = \"3\"\n" if directory == "." else ""
            self.write(f"{directory}/Cargo.toml",
                       f'{members}[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
                       f"[features]\n{features}\n[dependencies]\n{dependencies}\n[dev-dependencies]\n{dev}\n")
            self.write(f"{directory}/src/lib.rs", "")
        self.write("crates/cagents-host/src/bin/cagentsd.rs", "fn main() {}")
        self.write("crates/cagents-cli/src/bin/cagents.rs", "fn main() {}")
        self.write("Cargo.lock", "version = 4\n")
        self.write("mise.toml", "[vars]\n" + "".join(f"{name} = {json.dumps(value)}\n" for name, value in LANES.items()))
        self.git("init", "-q", "-b", "main")
        self.commit()

    def write(self, path, text):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text)

    def git(self, *arguments):
        return subprocess.run(["git", "-C", str(self.root), "-c", "user.name=t", "-c", "user.email=t@invalid",
                               "-c", "commit.gpgsign=false", *arguments], check=True, capture_output=True, text=True).stdout

    def commit(self):
        self.git("add", "-A")
        self.git("commit", "-qm", "fixture", "--allow-empty")

    def after(self, *paths):
        """What editing PATHS on top of what is written so far selects."""
        self.commit()
        for path in paths:
            before = self.root / path
            self.write(path, (before.read_text() if before.exists() else "") + "\n")
        entries, self.everything = test_plan.plan(self.root, "HEAD", None, [], None)
        self.entries = entries
        return {lane: sorted(entry["packages"]) for lane, entry in entries.items() if entry["packages"]}


class SelectionTests(Workspace):
    def test_a_library_edit_selects_what_is_built_from_it(self):
        self.assertEqual(self.after("crates/cagents-ui/src/lib.rs"), {"ui": ["cagents-ui"]})
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("src/lib.rs"), {
            "cli": ["cagents", "cagents-cli"], "host": ["cagents", "cagents-chat-host", "cagents-host"],
            "ui": ["cagents", "cagents-ui"]})
        self.assertIn("built from cagents: src/lib.rs", self.entries["ui"]["packages"]["cagents-ui"])
        self.assertEqual(self.entries["ui"]["skipped"], ["leaf"])

    def test_a_test_target_edit_selects_only_its_own_package(self):
        self.write("tests/contract.rs", "")
        self.assertEqual(self.after("tests/contract.rs"), {"cli": ["cagents"], "host": ["cagents"], "ui": ["cagents"]})

    def test_the_daemon_and_cli_are_programs_other_tests_run(self):
        self.assertEqual(self.after("crates/cagents-cli/src/lib.rs"), {"cli": ["cagents-cli"], "host": ["cagents-host"]})
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("crates/cagents-host/src/lib.rs"), {"host": ["cagents-chat-host", "cagents-host"]})

    def test_a_file_a_test_names_selects_the_package_and_one_a_library_names_its_dependents(self):
        self.write("tests/fixtures/one.json", "")
        self.write("tests/fixtures/two.json", "")
        self.write("src/lib.rs", 'fn recorded() { read("tests/fixtures/one.json") }\n'
                                 '#[cfg(test)]\nmod tests { fn f() { read("tests/fixtures/two.json") } }\n')
        self.assertEqual(self.after("tests/fixtures/one.json")["ui"], ["cagents", "cagents-ui"])
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("tests/fixtures/two.json")["ui"], ["cagents"])

    def test_a_file_only_a_test_module_names_selects_its_package_alone(self):
        self.write("tests/fixtures/data/one.json", "")
        self.write("src/lib.rs", "#[cfg(test)]\nmod audit;\n")
        self.write("src/audit.rs", 'fn f(name: &str) { root().join("tests").join("fixtures/data").join(name) }')
        self.assertEqual(self.after("tests/fixtures/data/one.json")["ui"], ["cagents"])

    def test_an_edited_test_module_selects_its_package_alone_unless_others_can_use_it(self):
        self.write("src/lib.rs", '#[cfg(test)]\n#[path = "checks.rs"]\n#[allow(dead_code, reason = "a[0] reads well")]\nmod tests;\n'
                                 '#[cfg(any(test, feature = "test-support"))]\npub mod shared_tests;\n')
        self.write("src/checks.rs", "mod inner;")
        self.write("src/checks/inner.rs", "")
        self.write("src/shared_tests.rs", "")
        self.assertEqual(self.after("src/checks.rs", "src/checks/inner.rs")["ui"], ["cagents"])
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("src/shared_tests.rs")["ui"], ["cagents", "cagents-ui"])

    def test_an_included_file_is_part_of_what_includes_it(self):
        self.write("shared/table.txt", "")
        self.write("crates/leaf/src/lib.rs", 'const T: &str = include_str!("../../../shared/table.txt");')
        self.assertEqual(self.after("shared/table.txt")["cli"], ["cagents", "cagents-cli", "leaf"])

    def test_a_target_outside_its_package_brings_what_is_beside_it_and_what_it_includes(self):
        manifest = self.root / "crates/leaf/Cargo.toml"
        self.write("crates/leaf/Cargo.toml", manifest.read_text()
                   + '[[test]]\nname = "borrowed"\npath = "../../vendor/library/tests/borrowed.rs"\n')
        self.write("vendor/library/Cargo.toml", '[package]\nname = "library"\nversion = "0.1.0"\n')
        self.write("vendor/library/tests/borrowed.rs", 'mod common; const F: &[u8] = include_bytes!("../../fonts/a.ttf");')
        self.write("vendor/library/tests/common.rs", "")
        self.write("vendor/library/tests/fonts/b.ttf", "")
        self.write("vendor/library/src/lib.rs", "")
        self.write("vendor/fonts/a.ttf", "")
        for path in ("tests/borrowed.rs", "tests/common.rs", "tests/fonts/b.ttf", "../fonts/a.ttf"):
            with self.subTest(path=path):
                self.assertEqual(self.after(posixpath.normpath(f"vendor/library/{path}")),
                                 {"cli": ["leaf"], "host": ["leaf"], "ui": ["leaf"]})
                self.assertIsNone(self.everything)
                self.git("checkout", "-q", ".")
        self.assertEqual(self.after("vendor/library/src/lib.rs"), {})

    def test_a_borrowed_target_keeps_what_else_reads_the_files_beside_it(self):
        self.write("tests/fixtures/provider.sh", '#!/bin/sh\nexec python3 "$here/engine.py"\n')
        self.write("tests/fixtures/engine.py", "")
        self.write("crates/cagents-host/src/lib.rs", '#[cfg(test)]\nmod tests { fn f() { run("tests/fixtures/provider.sh") } }\n')
        manifest = self.root / "crates/leaf/Cargo.toml"
        self.write("crates/leaf/Cargo.toml", manifest.read_text() + '[[test]]\nname = "b"\npath = "../../tests/b.rs"\n')
        self.write("tests/b.rs", "")
        self.assertEqual(self.after("tests/fixtures/engine.py")["host"], ["cagents-host", "leaf"])

    def test_a_script_in_a_packages_directory_still_leads_to_what_runs_it(self):
        self.write("tests/helper/run.sh", '#!/bin/sh\nexec python3 "$here/engine.py"\n')
        self.write("tests/fixtures/engine.py", "")
        self.write("tests/helper/Cargo.toml", '[package]\nname = "helper"\nversion = "0.1.0"\n')
        self.write("tests/helper/src/lib.rs", "")
        self.write("crates/cagents-host/src/lib.rs", '#[cfg(test)]\nmod tests { fn f() { run("tests/helper/run.sh") } }\n')
        self.assertEqual(self.after("tests/fixtures/engine.py"), {"host": ["cagents-host"]})

    def test_a_library_below_a_borrowed_test_still_reaches_what_is_built_from_it(self):
        manifest = self.root / "crates/leaf/Cargo.toml"
        self.write("crates/leaf/Cargo.toml", manifest.read_text() + '[lib]\npath = "../../shared/tests/common/lib.rs"\n'
                   '[[test]]\nname = "b"\npath = "../../shared/tests/b.rs"\n')
        self.write("shared/tests/common/lib.rs", "")
        self.write("shared/tests/b.rs", "")
        self.assertEqual(self.after("shared/tests/common/lib.rs")["cli"], ["cagents", "cagents-cli", "leaf"])

    def test_a_library_outside_its_package_is_part_of_what_is_built_from_it(self):
        manifest = self.root / "crates/leaf/Cargo.toml"
        self.write("crates/leaf/Cargo.toml", manifest.read_text() + '[lib]\npath = "../../shared/tests/lib.rs"\n')
        self.write("shared/tests/lib.rs", 'fn f() { read("tests/fixtures/one.json") }')
        self.write("tests/fixtures/one.json", "")
        for path in ("shared/tests/lib.rs", "tests/fixtures/one.json"):
            with self.subTest(path=path):
                self.assertEqual(self.after(path)["cli"], ["cagents", "cagents-cli", "leaf"])
                self.git("checkout", "-q", ".")

    def test_a_script_reaches_the_tests_that_run_one_which_runs_it(self):
        self.write("tests/fixtures/provider.sh", '#!/bin/sh\nexec python3 "$here/engine.py"\n')
        self.write("tests/fixtures/engine.py", '"""See scripts/bounded."""\nimport frames\nprint("run scripts/bounded first")\n')
        self.write("tests/fixtures/frames.py", "")
        self.write("scripts/bounded", "#!/bin/sh\n")
        self.write("crates/cagents-ui/tests/ui.rs", 'fn f() { run("../../tests/fixtures/provider.sh") }')
        self.assertEqual(self.after("tests/fixtures/frames.py"), {"ui": ["cagents-ui"]})
        self.assertEqual(self.entries["ui"]["packages"]["cagents-ui"],
                         "tests/fixtures/frames.py, which tests/fixtures/engine.py names, which "
                         "tests/fixtures/provider.sh names, which crates/cagents-ui/tests/ui.rs names")
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("scripts/bounded"), {}, "prose in a script runs nothing")

    def test_an_included_script_brings_only_its_own_text(self):
        self.write("tests/fixtures/provider.sh", "exec $here/engine.py")
        self.write("tests/fixtures/engine.py", "")
        self.write("crates/cagents-ui/src/lib.rs", 'const S: &str = include_str!("../../../tests/fixtures/provider.sh");')
        self.assertEqual(self.after("tests/fixtures/provider.sh"), {"ui": ["cagents-ui"]})

    def test_a_declaration_covers_a_walk_and_nothing_silences_strings(self):
        self.write("crates/leaf/src/lib.rs", "//! test-plan reads: crates/cagents-ui*/src/*.rs\n")
        self.write("crates/ceditor/src/lib.rs", '// test-plan reads: nothing\nconst P: &str = "scripts/bounded";')
        self.write("scripts/bounded", "")
        self.assertIn("leaf", self.after("crates/cagents-ui/src/lib.rs")["cli"])
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("scripts/bounded"), {})

    def test_a_script_nobody_declares_and_what_runs_the_lanes_run_everything(self):
        self.write("scripts/cargo-lane", "#!/usr/bin/python3\nimport cargo_warnings\n")
        for path in ("scripts/new-tool", "scripts/cargo-lane", "scripts/cargo_warnings.py"):
            self.write(path, (self.root / path).read_text() if (self.root / path).exists() else "")
            with self.subTest(path):
                self.after(path)
                self.assertIn(path, self.everything)
                self.git("checkout", "-q", ".")

    def test_what_builds_the_programs_selects_the_tests_that_run_them(self):
        self.write("scripts/cargo-host-test-helper.py", "import cargo_artifacts\n")
        self.write("scripts/cargo_artifacts.py", "")
        self.assertEqual(self.after("scripts/cargo_artifacts.py"), {"host": ["cagents-chat-host", "cagents-host"]})

    def test_code_after_an_inline_test_module_is_shipped(self):
        self.write("tests/fixtures/shipped.json", "")
        self.write("tests/fixtures/tested.json", "")
        self.write("src/lib.rs", '#[cfg(test)]\nmod tests {\n    const T: &str = "tests/fixtures/tested.json";\n}\n'
                                 'const S: &str = "tests/fixtures/shipped.json";\n')
        self.assertEqual(self.after("tests/fixtures/shipped.json")["ui"], ["cagents", "cagents-ui"])
        self.git("checkout", "-q", ".")
        self.assertEqual(self.after("tests/fixtures/tested.json")["ui"], ["cagents"])

    def test_documents_select_nothing_and_unplaced_files_everything(self):
        self.write("docs/guide.md", "")
        self.assertEqual(self.after("docs/guide.md", "README.md"), {})
        for path in ("Cargo.lock", "mise.toml", "crates/leaf/Cargo.toml", "packaging/service.conf"):
            with self.subTest(path):
                self.git("checkout", "-q", ".")
                selected = self.after(path)
                self.assertIn(path, self.everything)
                self.assertEqual({lane: len(packages) for lane, packages in selected.items()},
                                 {"cli": 3, "host": 4, "ui": 3, "editor": 1, "dictate": 1, "cef": 1})

    def test_uncommitted_untracked_and_deleted_files_count_without_touching_the_index(self):
        self.write("tests/fixtures/one.json", "")
        self.write("crates/cagents-ui/tests/ui.rs", 'const F: &str = "tests/fixtures/one.json";')
        self.commit()
        (self.root / "tests/fixtures/one.json").unlink()
        self.write("crates/ceditor/src/new.rs", "")
        entries, _ = test_plan.plan(self.root, "HEAD", None, [], None)
        self.assertEqual([lane for lane, entry in entries.items() if entry["packages"]], ["ui", "editor"])
        self.assertIn("?? crates/ceditor/src/new.rs", self.git("status", "--porcelain"))

    def test_a_named_head_ignores_the_checkout_and_starts_at_the_merge_base(self):
        base = self.git("rev-parse", "HEAD").strip()
        self.write("crates/cagents-ui/src/lib.rs", "//")
        self.commit()
        head = self.git("rev-parse", "HEAD").strip()
        self.git("checkout", "-q", "-b", "other", base)
        self.write("crates/ceditor/src/lib.rs", "//")
        self.commit()
        entries, _ = test_plan.plan(self.root, "other", head, ["ui", "editor"], None)
        self.assertEqual({lane: list(entry["packages"]) for lane, entry in entries.items()},
                         {"ui": ["cagents-ui"], "editor": []})
        with self.assertRaisesRegex(test_plan.GitError, "no test lane nope"):
            test_plan.plan(self.root, "HEAD", None, ["nope"], None)


class ArgumentTests(Workspace):
    def test_a_narrowed_run_asks_for_the_features_the_rest_turned_on(self):
        self.after("crates/leaf/tests/unit.rs")
        self.assertEqual(self.entries["host"]["arguments"],
                         ["--locked", "--no-default-features", "--package", "leaf", "--features", "leaf/host"])
        self.git("clean", "-qfd")
        self.after("crates/cagents-host/tests/unit.rs")
        self.assertEqual(self.entries["host"]["arguments"],
                         ["--locked", "--no-default-features", "--package", "cagents-host", "--features",
                          "cagents/host,cagents-host/slow"])

    def test_a_whole_lane_keeps_its_own_arguments(self):
        entries, everything = test_plan.plan(self.root, "HEAD", None, [], "main")
        self.assertEqual(everything, "main")
        self.assertEqual(entries["cli"]["arguments"], LANES["cli"].split())
        self.assertEqual(entries["host"]["arguments"], [*LANES["host"].split(), "--features", "cagents-host/slow"])

    @unittest.skipUnless(shutil.which("cargo"), "cargo resolves the fixture")
    def test_reach_and_features_are_what_cargo_resolves(self):
        lanes = test_plan.test_lanes(self.root)
        # A version manager's shims would refuse the fixture's own configuration.
        (self.root / "mise.toml").unlink()
        (self.root / "Cargo.lock").unlink()
        subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=self.root, check=True, capture_output=True)
        self.commit()
        packages, locked = cargo_reach.workspace(self.root, "HEAD")
        for name, lane in lanes.items():
            selection = test_plan.select(lane.packages, lane.features, lane)
            listed = subprocess.run(["cargo", "tree", "--offline", "--edges", "normal,build,dev", "--prefix", "none",
                                     "--format", "{p}|{f}", *selection], cwd=self.root, check=True,
                                    capture_output=True, text=True).stdout
            expected = {}
            for line in filter(None, listed.splitlines()):
                package, _, features = line.removesuffix(" (*)").rpartition("|")
                expected.setdefault(package.split()[0], set()).update(filter(None, features.split(",")))
            with self.subTest(name):
                self.assertEqual(cargo_reach.lane_reach(packages, locked, selection), set(expected))
                active, external = cargo_reach.lane_features(packages, selection)
                self.assertEqual(external, set())
                self.assertEqual({package: features & set(packages[package]["features"])
                                  for package, features in active.items()}, expected)

    def test_verify_refuses_a_path_the_source_does_not_name(self):
        named = ('fn f() { Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/one.json"); }\n'
                 'fn g() { Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join("tests/fixtures").join(name); }\n')
        self.write("tests/fixtures/one.json", "")
        self.write("crates/leaf/src/lib.rs", named)
        errors = io.StringIO()
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors):
            self.assertEqual(test_plan.verify(self.root), 0)
            for computed in ('.join(name)', '.join("..")', '.join("../../tests/gone").join(name)'):
                self.write("crates/leaf/src/lib.rs", f'{named}fn h() {{ Path::new(env!("CARGO_MANIFEST_DIR")){computed}; }}')
                self.assertEqual(test_plan.verify(self.root), 1, computed)
            self.write("crates/leaf/src/lib.rs", "// test-plan reads: tests/fixtures/*\n"
                                                 'fn h() { Path::new(env!("CARGO_MANIFEST_DIR")).join(name); }')
            self.assertEqual(test_plan.verify(self.root), 0)
            for declared, status in (("tests/*", 0), ("docs/*", 1)):
                self.write("crates/leaf/src/lib.rs", f"// test-plan reads: {declared}\n"
                           'fn h() { Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests").join(name); }')
                self.assertEqual(test_plan.verify(self.root), status, declared)
        self.assertEqual(errors.getvalue().count("crates/leaf/src/lib.rs:3: starts from"), 3)


class CommandTests(Workspace):
    def main(self, *arguments):
        output, errors = io.StringIO(), io.StringIO()
        with patch.object(test_plan, "ROOT", self.root), patch.object(sys, "argv", ["test-plan", *arguments]), \
                contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
            status = test_plan.main()
        return status, output.getvalue(), errors.getvalue()

    def test_show_prints_reasons_and_a_matrix_of_the_lanes_with_work(self):
        self.write("crates/cagents-ui/src/lib.rs", "//")
        status, output, _ = self.main("show", "--base", "HEAD")
        self.assertEqual(status, 0)
        self.assertIn("ui: 1 of 3 packages\n  cagents-ui  crates/cagents-ui/src/lib.rs\n  not affected: cagents, leaf\n", output)
        self.assertIn("cli: nothing it tests is affected\n", output)
        matrix = json.loads(self.main("show", "--base", "HEAD", "--json")[1])
        self.assertIsNone(matrix["everything"])
        self.assertEqual(matrix["include"], [
            {"lane": "ui", "packages": ["cagents-ui"],
             "arguments": ["--locked", "--no-default-features", "--package", "cagents-ui", "--features", "cagents/ui"]}])

    def test_run_tests_every_chosen_lane_and_returns_a_failure(self):
        self.write("scripts/cargo-lane", '#!/bin/sh\necho "$@" >>calls\ncase "$*" in *ceditor*) exit 101 ;; esac\n')
        (self.root / "scripts/cargo-lane").chmod(0o755)
        self.commit()
        self.write("crates/cagents-ui/src/lib.rs", "//")
        self.write("crates/ceditor/src/lib.rs", "//")
        self.write("crates/dictate/src/lib.rs", "//")
        status, _, _ = self.main("run", "--base", "HEAD", "--", "--", "--exact", "one")
        self.assertEqual(status, 101)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertEqual([call.split("--package ")[1].split()[0] for call in calls], ["cagents-ui", "ceditor", "dictate"])
        for call in calls:
            self.assertTrue(call.startswith("test --no-fail-fast "), call)
            self.assertTrue(call.endswith(" --all-targets -- --exact one"), call)
        self.main("run", "--base", "HEAD", "--lane", "ui", "--", "--test", "ui")
        last = (self.root / "calls").read_text().splitlines()[-1]
        self.assertTrue(last.endswith(" --test ui") and "--all-targets" not in last, last)

    def test_run_returns_the_first_failure(self):
        self.write("scripts/cargo-lane", '#!/bin/sh\ncase "$*" in *cagents-ui*) exit 101 ;; esac\nexit 5\n')
        (self.root / "scripts/cargo-lane").chmod(0o755)
        self.commit()
        self.write("crates/cagents-ui/src/lib.rs", "//")
        self.write("crates/ceditor/src/lib.rs", "//")
        self.assertEqual(self.main("run", "--base", "HEAD")[0], 101)

    def test_a_signal_stops_the_lane_and_the_ones_after_it(self):
        # The lane says it is ready, then waits on a pipe that nobody writes to.
        self.write("scripts/cargo-lane", "#!/bin/bash\necho started >>calls\ntrap 'echo stopped >>calls; exit 143' TERM\n"
                                         "kill -TERM $PPID\nread -r <>pipe\n")
        (self.root / "scripts/cargo-lane").chmod(0o755)
        self.write(".gitignore", "calls\npipe\n")
        self.commit()
        os.mkfifo(self.root / "pipe")
        self.write("crates/cagents-ui/src/lib.rs", "//")
        self.write("crates/ceditor/src/lib.rs", "//")
        before = signal.getsignal(signal.SIGTERM)
        self.assertEqual(self.main("run", "--base", "HEAD")[0], 143)
        self.assertEqual((self.root / "calls").read_text(), "started\nstopped\n")
        self.assertIs(signal.getsignal(signal.SIGTERM), before)

    def test_a_missing_base_is_an_error_not_an_empty_selection(self):
        status, output, errors = self.main("show", "--base", "origin/main")
        self.assertEqual((status, output), (2, ""))
        self.assertIn("origin/main", errors)


class RepositoryTests(unittest.TestCase):
    def test_every_source_here_names_what_its_tests_read(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(test_plan.verify(ROOT), 0)

    def test_tests_borrowed_from_a_vendored_crate_select_their_borrower(self):
        planned = test_plan.Plan(test_plan.Tree(ROOT, test_plan.working_tree(ROOT)), test_plan.test_lanes(ROOT))
        borrowed = [path for path in planned.tree.files if path.startswith("vendor/cosmic-text/tests/")]
        self.assertIn("vendor/cosmic-text/tests/wrapped_ellipsis.rs", borrowed)
        for path in borrowed:
            self.assertIn("cagents-cosmic-text-contracts", planned.choose([path])[0]["ui"], path)

    def test_opt_in_features_belong_to_packages_of_their_lane(self):
        lanes = lane_manifest.load_lanes(ROOT)
        for lane, features in lane_manifest.opt_in_features(ROOT).items():
            for feature in features:
                self.assertIn(feature.split("/")[0], lanes[lane].packages)
        for lane, top in test_plan.TOPS.items():
            self.assertIn(top, lanes[lane].packages)


if __name__ == "__main__":
    unittest.main()
