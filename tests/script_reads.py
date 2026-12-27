#!/usr/bin/python3
"""Check which files under scripts/ are taken to be used by the repository's Rust; compiles nothing."""
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_reads

# Rust that names a script only in what it tells a person to run.
MESSAGES = {("crates/cagents-chat-host/src/chat/runtime/retained_actor/transport/wire.rs", "scripts/test-lib"),
            ("crates/cagents-fixture-workspace/src/destination.rs", "scripts/fixture-workspace"),
            ("crates/cagents-fixture-workspace/src/lib.rs", "scripts/fixture-workspace"),
            ("crates/cagents-fixture-workspace/src/lib.rs", "scripts/run-development"),
            ("crates/cagents-host/src/host/automations/precheck/worker.rs", "scripts/test-lib"),
            ("crates/cagents-ui/src/browser/cef/host.rs", "scripts/cef-dist"),
            ("src/daemon.rs", "scripts/run-development"),
            ("src/daemon/hosting.rs", "scripts/run-development"),
            ("src/terminal/startup.rs", "scripts/run-development"),
            ("vendor/cef-dll-sys/build.rs", "scripts/cef-dist")}
# Rust that makes or lists a scripts directory of a test's own, not this one.
OWN_DIRECTORIES = {"crates/cagents-chat-host/src/chat/runtime/tests.rs",
                   "crates/cagents-host/src/host/agent_execution/tests/acp_mode.rs",
                   "crates/cagents-host/src/host/chat/retained_admission_tests.rs",
                   "crates/cagents-host/src/host/chat/start_retryability_tests.rs",
                   "crates/cagents-host/tests/host_contracts/agent_console_contract.rs",
                   "src/account/probe/acp.rs", "src/account/probe/conversations.rs",
                   "src/account/probe/reset_contract_tests.rs"}


def tracked(*patterns):
    return set(filter(None, subprocess.run(["git", "-C", str(ROOT), "ls-files", "-z", "--", *patterns],
                                           capture_output=True, text=True, check=True).stdout.split("\0")))


class Repository(unittest.TestCase):
    """Against the checkout's own Rust, as it is committed."""

    @classmethod
    def setUpClass(cls):
        cls.scripts = tracked("scripts/")
        cls.readers = script_reads.readers(ROOT, "HEAD")

    def test_every_script_path_in_rust_is_placed(self):
        # What a path between the quotes, a message, why a test is ignored or a
        # directory of the test's own does not explain may be a read that no lane
        # would run for.
        found = subprocess.run(["git", "-C", str(ROOT), "grep", "-n", "-z", "-w", "scripts", "HEAD", "--", "*.rs",
                                ":!vendor/*/src/*"], capture_output=True, text=True, check=True).stdout
        for line in found.splitlines():
            source, number, code = line.removeprefix("HEAD:").split("\0", 2)
            if code.lstrip().startswith(("//", "#[ignore")):
                continue
            rest = script_reads.LITERAL.sub("", code)
            with self.subTest(source=source, line=number):
                for path in re.findall(r"scripts/[\w./-]*[\w-]", rest):
                    self.assertTrue(path not in self.scripts or (source, path) in MESSAGES,
                                    f"{path}: say in scripts/script_reads.py that this Rust uses it, or here that it doesn't")
                if re.search(r"""["'/]scripts(?:["']|/(?![\w.-]))""", rest):
                    self.assertIn(source, OWN_DIRECTORIES, "the script this reads cannot be told: name it whole")

    def test_the_known_uses_are_found(self):
        for script, source in (("scripts/fixture_home.py", "src/account/probe/acp.rs"),
                               ("scripts/cef-dist", "vendor/cef-dll-sys/build.rs"),
                               # Run by the script that the Rust names, and imported by that one.
                               ("scripts/build-ceditor-product",
                                "crates/cagents-cli/tests/cli_contracts/ceditor_install_contract.rs"),
                               ("scripts/cargo_artifacts.py",
                                "crates/cagents-cli/tests/cli_contracts/ceditor_install_contract.rs"),
                               # Used for that source, which does not name it.
                               ("scripts/cargo-host-test-helper.py", "crates/cagents-host/tests/support/cli.rs"),
                               ("scripts/sherpa-onnx-libs", "crates/cagents-dictate/build.rs"),
                               # Through a package's relative imports.
                               ("scripts/fixture_workspace/content.py", "crates/cagents-fixture-workspace/src/lib.rs")):
            with self.subTest(script=script):
                self.assertIn(source, self.readers[script])
        self.assertNotIn("scripts/run-development", self.readers)
        self.assertNotIn("scripts/cargo-gate", self.readers)

    def test_what_is_listed_by_hand_exists(self):
        self.assertLessEqual({*script_reads.LANE_SCRIPTS, *script_reads.OTHERS}, self.scripts)
        self.assertLessEqual({source for sources in script_reads.OTHERS.values() for source in sources}, tracked("*.rs"))

    def test_the_lanes_own_scripts_include_what_they_import(self):
        for script in script_reads.LANE_SCRIPTS:
            with self.subTest(script=script):
                used = script_reads.uses(script, (ROOT / script).read_text()) & self.scripts
                self.assertLessEqual(used, script_reads.LANE_SCRIPTS)


class Readers(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="script-reads-")
        self.addCleanup(temporary.cleanup)
        self.repo = Path(temporary.name)
        self.git("init", "-q")

    def git(self, *arguments):
        subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                        "-c", "commit.gpgsign=false", *arguments], check=True, capture_output=True)

    def readers(self, files):
        for path, text in files.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")
        return {script: sources for script, sources in script_reads.readers(self.repo, "HEAD").items()
                if script not in script_reads.OTHERS}

    def test_a_path_that_is_the_whole_literal_is_a_use(self):
        self.assertEqual(self.readers({"src/a.rs": 'include_str!("../scripts/one.py");\n'
                                                   'concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/two")\n'
                                                   '    // "scripts/three"\n"Run scripts/four."\n'}),
                         {"scripts/one.py": {"src/a.rs"}, "scripts/two": {"src/a.rs"}})

    def test_a_script_brings_what_it_imports_or_runs(self):
        found = self.readers({
            "src/a.rs": '"scripts/tool"\n', "src/b.rs": '"scripts/start"\n',
            "scripts/tool": "#!/usr/bin/python3\nfrom package import cli\n",
            "scripts/package/cli.py": "from . import data\nfrom .deep.more import x\nimport helper\n",
            "scripts/package/data.py": "import json\n", "scripts/package/deep/more.py": "from ..data import y\n",
            "scripts/helper.py": "not python (\n",
            "scripts/start": '#!/bin/sh\n# scripts/not-this\nexec "$root/scripts/tool"\n'})
        both = {"src/a.rs", "src/b.rs"}
        self.assertEqual({script: found[script] for script in tracked_in(self.repo)}, {
            "scripts/tool": both, "scripts/package/cli.py": both, "scripts/package/data.py": both,
            "scripts/package/deep/more.py": both, "scripts/helper.py": both, "scripts/start": {"src/b.rs"}})
        self.assertNotIn("scripts/not-this", found)

    def test_a_fixtures_import_is_a_use(self):
        found = self.readers({
            "tests/fixtures/deep/agent.py": "import os, second as s\nif ready:\n    from helper import (\n        x)\nimport gone\n",
            "scripts/helper.py": "", "scripts/second.py": "", "scripts/other.py": ""})
        # One the tree no longer has counts too, so taking it away runs the lane.
        for script in ("helper", "second", "gone"):
            self.assertEqual(found[f"scripts/{script}.py"], {"tests/fixtures/deep/agent.py"})
        self.assertNotIn("scripts/other.py", found)

    def test_a_script_rust_still_names_after_it_is_gone_is_a_use(self):
        self.assertEqual(self.readers({"src/a.rs": '"scripts/gone"\n'}), {"scripts/gone": {"src/a.rs"}})

    def test_no_rust_that_names_a_script_is_no_use(self):
        self.assertEqual(self.readers({"src/a.rs": "", "scripts/tool": ""}), {})


def tracked_in(repo):
    return subprocess.run(["git", "-C", str(repo), "ls-files", "scripts/"], capture_output=True, text=True,
                          check=True).stdout.split()


if __name__ == "__main__":
    unittest.main()
