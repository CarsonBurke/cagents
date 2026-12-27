#!/usr/bin/python3
"""Contracts for STARTS_DAEMON in scripts/test-lib, read from the daemon's source; compiles nothing."""

from pathlib import Path
import re
import sys
import unittest


ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import rust_modules
import script_loader

test_lib = script_loader.load_script("test_lib_script", ROOT / "scripts/test-lib")
# How a test names the matched daemon: its setting, or a constant holding it.
NAMES_DAEMON = re.compile(r"\bCAGENTS_TEST_RETAINED_ACTOR_HELPER\b|\bMATCHED_HELPER\b")


class StartsDaemon(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tree = rust_modules.Tree(ROOT / "crates/cagents-host/src/lib.rs")
        assert not tree.problems, tree.problems
        cls.modules = {module.path.removeprefix("crate::") + "::": module for module in tree.modules()}

    def test_every_entry_names_a_module(self):
        for start in test_lib.STARTS_DAEMON:
            with self.subTest(start):
                self.assertTrue(any(path.startswith(start) for path in self.modules),
                                f"{start} names no module; if its tests moved, name where they are now")

    def test_every_test_module_that_names_the_daemon_is_listed(self):
        missing = [path for path, module in self.modules.items()
                   # Where the constant is defined, for the modules that use it.
                   if path != "host::fixture_test::" and module.may_test and any(NAMES_DAEMON.search(file.read_text()) for file in module.files)
                   and not any(path.startswith(start) for start in test_lib.STARTS_DAEMON)]
        self.assertEqual(missing, [], "add these to STARTS_DAEMON in scripts/test-lib")

    def test_a_selection_builds_the_daemon_when_it_may_hold_a_test_that_starts_it(self):
        for prefixes, names, expected in (
                (["host::provider_update_contract::"], [], True),
                (["host::provider_update_contract::omp::"], [], True),
                (["host::"], [], True),
                (["host::chat::"], [], True),
                ([], ["host::chat::retained_actor_tests::one"], True),
                (["host::model::"], ["host::chat::tests::one"], True),
                (["host::model::"], ["host::state::tests::one"], False),
                # A module's tests, and not those of one it is named after.
                (["host::chat::tests_of_another::"], [], False)):
            with self.subTest(prefixes=prefixes, names=names):
                self.assertEqual(test_lib.starts_daemon(prefixes, names), expected)


if __name__ == "__main__":
    unittest.main()
