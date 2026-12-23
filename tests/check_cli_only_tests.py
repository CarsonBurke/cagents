"""Contracts for scripts/check-cli-only-tests."""

import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
import rust_modules
import script_loader

SCRIPT = ROOT / "scripts" / "check-cli-only-tests"
script = script_loader.load_script("check_cli_only_tests_script", SCRIPT)

GATED = f"#[cfg({script.GATE})]\nmod tests {{\n    #[test]\n    fn works() {{}}\n}}\n"
UNGATED = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn works() {}\n}\n"


class Tree(unittest.TestCase):
    def check(self, files):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        for name, text in files.items():
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_text(text)
        return script.check(root)

    def assertRefused(self, files, module, reason):
        failures, _ = self.check(files)
        self.assertEqual(len(failures), 1, failures)
        self.assertTrue(failures[0].startswith(f"{module} runs only in the cli lane"), failures)
        self.assertIn(reason, failures[0])

    def test_this_repository_passes(self):
        failures, _ = script.check(ROOT)
        self.assertEqual(failures, [])

    def test_a_featureless_module_may_be_gated_and_is_not_listed_as_eligible(self):
        failures, eligible = self.check({
            "src/lib.rs": "mod plain;\nmod other;\n",
            "src/plain.rs": "pub fn plain() {}\n" + GATED,
            "src/other.rs": "pub fn other() {}\n" + UNGATED,
        })
        self.assertEqual(failures, [])
        self.assertEqual(eligible, ["src/other.rs:2: crate::other::tests"])

    def test_every_form_of_feature_branch_in_the_module_refuses_the_gate(self):
        for branch in ('#[cfg(feature = "host")]\nfn hosted() {}\n',
                       'fn f() -> bool { cfg!(feature="ui") }\n',
                       '#[cfg_attr(not(feature = "ui"), allow(dead_code))]\nfn f() {}\n'):
            with self.subTest(branch=branch):
                self.assertRefused({"src/lib.rs": "mod plain;\n", "src/plain.rs": branch + GATED},
                                   "crate::plain::tests", "src/plain.rs branches on a feature")

    def test_the_test_code_itself_is_scanned(self):
        tests = GATED.replace("fn works() {}", 'fn works() { assert!(cfg!(feature = "host")); }')
        self.assertRefused({"src/lib.rs": "mod plain;\n", "src/plain.rs": tests},
                           "crate::plain::tests", "src/plain.rs branches on a feature")

    def test_submodules_path_files_and_includes_of_the_owner_are_scanned(self):
        branch = '#[cfg(feature = "ui")]\nfn f() {}\n'
        cases = [
            ("src/plain/child.rs", {"src/lib.rs": "mod plain;\n", "src/plain.rs": "mod child;\n" + GATED,
                                   "src/plain/child.rs": branch}),
            ("src/plain/child.rs", {"src/lib.rs": "mod plain;\n", "src/plain/mod.rs": "mod child;\n" + GATED,
                                 "src/plain/child.rs": branch}),
            ("src/plain_tests.rs", {"src/lib.rs": "mod plain;\n",
                                   "src/plain.rs": f'#[cfg({script.GATE})]\n#[path = "plain_tests.rs"]\nmod tests;\n',
                                   "src/plain_tests.rs": branch}),
            ("src/plain/parts.rs", {"src/lib.rs": "mod plain;\n",
                                   "src/plain.rs": 'include!("plain/parts.rs");\n' + GATED,
                                   "src/plain/parts.rs": branch}),
            ("src/plain/inner/leaf.rs", {"src/lib.rs": "mod plain;\n",
                                        "src/plain.rs": "mod inner {\n    mod leaf;\n}\n" + GATED,
                                        "src/plain/inner/leaf.rs": branch}),
        ]
        for file, files in cases:
            with self.subTest(file=file):
                self.assertRefused(files, "crate::plain::tests", f"{file} branches on a feature")

    def test_a_module_the_cli_lane_does_not_build_refuses_the_gate(self):
        self.assertRefused({"src/lib.rs": '#[cfg(feature = "host")]\nmod hosted;\n',
                            "src/hosted.rs": "mod plain;\n", "src/hosted/plain.rs": GATED},
                           "crate::hosted::plain::tests", "crate::hosted is declared under a feature")

    def test_branches_outside_the_owner_and_mod_in_comments_or_strings_do_not_count(self):
        failures, _ = self.check({
            "src/lib.rs": "mod plain;\nmod gated;\n",
            "src/gated.rs": '#[cfg(feature = "host")]\nfn f() {}\n',
            "src/plain.rs": '// mod fake;\nconst S: &str = "mod fake;";\n' + GATED,
        })
        self.assertEqual(failures, [])

    def test_a_mention_in_a_comment_of_the_owner_still_refuses(self):
        self.assertRefused({"src/lib.rs": "mod plain;\n",
                            "src/plain.rs": '// see #[cfg(feature = "ui")] elsewhere\n' + GATED},
                           "crate::plain::tests", "src/plain.rs branches on a feature")

    def test_lexical_forms_do_not_hide_or_invent_declarations(self):
        # Each prefix ends with a string or comment holding a quote or a
        # brace; a real `mod child;` follows, whose feature branch must count.
        for prefix in ('const A: &str = "\\"{";\n', "const B: &str = r#\"a\"{\"#;\n",
                       'const C: &[u8] = b"}";\n', "const D: &CStr = cr#\"a\"b\"#;\n",
                       "const E: char = '\"';\nfn f<'a>(x: &'a str) {}\n",
                       "/* outer /* inner */ still \" */\n"):
            with self.subTest(prefix=prefix):
                self.assertRefused({"src/lib.rs": "mod plain;\n",
                                    "src/plain.rs": prefix + "mod child;\n" + GATED,
                                    "src/plain/child.rs": '#[cfg(feature = "ui")]\nfn f() {}\n'},
                                   "crate::plain::tests", "src/plain/child.rs branches on a feature")

    def test_a_module_gated_by_its_own_inner_attribute_refuses_the_gate(self):
        self.assertRefused({"src/lib.rs": "mod hosted;\n",
                            "src/hosted.rs": '//! Host only.\n#![cfg(feature = "host")]\nmod plain;\n',
                            "src/hosted/plain.rs": GATED},
                           "crate::hosted::plain::tests", "crate::hosted is declared under a feature")

    def test_another_lane_excluding_gate_is_refused_but_a_lane_only_gate_is_not(self):
        for gate in ('cfg(all(test, not(feature = "host")))',
                     'cfg(all(test,not(any(feature="host",feature="ui"))))'):
            with self.subTest(gate=gate):
                failures, _ = self.check({"src/lib.rs": "mod plain;\n",
                                          "src/plain.rs": f"#[{gate}]\nmod tests {{}}\n"})
                self.assertEqual(len(failures), 1, failures)
                self.assertIn("is not the cli-only gate", failures[0])
        failures, eligible = self.check({"src/lib.rs": "mod plain;\n",
                                         "src/plain.rs": '#[cfg(all(test, feature = "host"))]\nmod tests {}\n'})
        self.assertEqual((failures, eligible), ([], []))

    def test_a_path_file_declares_its_submodules_beside_itself(self):
        self.assertRefused({"src/lib.rs": "mod plain;\n",
                            # Relative to the declaring file's directory.
                            "src/plain.rs": '#[path = "elsewhere/impl.rs"]\nmod inner;\n' + GATED,
                            "src/elsewhere/impl.rs": "mod leaf;\n",
                            "src/elsewhere/leaf.rs": '#[cfg(feature = "ui")]\nfn f() {}\n',
                            "src/elsewhere/impl/leaf.rs": "fn clean() {}\n"},
                           "crate::plain::tests", "src/elsewhere/leaf.rs branches on a feature")

    def test_an_unbalanced_file_is_a_problem_not_a_traceback(self):
        failures, _ = self.check({"src/lib.rs": "mod plain;\n", "src/plain.rs": "mod inner {\n"})
        self.assertEqual(len(failures), 1, failures)
        self.assertTrue(failures[0].startswith("crate::plain: unbalanced brackets in "), failures)

    def test_an_unreadable_module_is_a_problem_not_a_pass(self):
        failures, _ = self.check({"src/lib.rs": "mod missing;\n"})
        self.assertEqual(len(failures), 1)
        self.assertIn("crate::missing: cannot read", failures[0])


class FocusedLanes(unittest.TestCase):
    def test_a_mistyped_module_is_seen_in_the_source_of_every_lane(self):
        # Nothing at a crate's root may hide it, as an unknown macro there would.
        lanes = script_loader.load_script("test_lib_lanes", ROOT / "scripts/test-lib").LANES
        for library in sorted({manifest.parent / "src/lib.rs" for _, manifest, _ in lanes.values()}):
            with self.subTest(library=str(library.relative_to(ROOT))):
                self.assertEqual(rust_modules.without_tests(library, ["no_such_module::"]),
                                 {"no_such_module::": "the crate has no module no_such_module"})


if __name__ == "__main__":
    unittest.main()
