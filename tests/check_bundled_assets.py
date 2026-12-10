"""Contracts for scripts/check-bundled-assets."""

import hashlib
import importlib.machinery
import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "check-bundled-assets"
loader = importlib.machinery.SourceFileLoader("check_bundled_assets", str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
checker = importlib.util.module_from_spec(spec)
loader.exec_module(checker)

SKILL = "assets/skills/cagents/SKILL.md"


def sha256(text):
    return hashlib.sha256(text.encode()).hexdigest()


class BundledAssetHashes(unittest.TestCase):
    def setUp(self):
        # These trees bundle only the skill.
        bundles = self._bundles = checker.BUNDLES
        checker.BUNDLES = bundles[:1]
        self.addCleanup(setattr, checker, "BUNDLES", bundles)

    def tree(self, content, hashes, comment="// #1: a revision.\n"):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        (root / "assets/skills/cagents").mkdir(parents=True)
        (root / SKILL).write_text(content)
        (root / "src/agent_execution").mkdir(parents=True)
        entries = "".join(f'    {comment}    "{value}",\n' for value in hashes)
        (root / "src/agent_execution/bundled.rs").write_text(
            f'const CONTENT: &str = include_str!("../../{SKILL}");\n'
            "/// Every revision, oldest first.\n"
            f"const BUNDLED: &[&str] = &[\n{entries}];\n\n"
            'const LEGACY_BUNDLED: &[&str] = &["not a hash"];\n'
        )
        return root

    def test_a_current_hash_recorded_last_passes(self):
        self.assertEqual(checker.problems(self.tree("new", [sha256("old"), sha256("new")])), [])

    def test_an_edit_without_its_hash_fails_naming_the_hash_to_append(self):
        (problem,) = checker.problems(self.tree("newer", [sha256("old"), sha256("new")]))
        self.assertIn(f"{SKILL} changed. Append {sha256('newer')} to BUNDLED", problem)

    def test_the_current_hash_recorded_but_not_last_fails(self):
        (problem,) = checker.problems(self.tree("new", [sha256("new"), sha256("old")]))
        self.assertIn(f"Append {sha256('new')}", problem)

    def test_a_malformed_or_repeated_entry_fails(self):
        found = checker.problems(self.tree("new", [sha256("old").upper(), sha256("old"), sha256("old"),
                                                   sha256("new")]))
        self.assertEqual(len(found), 2)
        self.assertIn("is not a lowercase SHA-256", found[0])
        self.assertIn(f"repeats {sha256('old')}", found[1])

    def test_comments_quoting_text_are_not_entries(self):
        root = self.tree("new", [sha256("new")], comment='// #2: says "hello".\n')
        self.assertEqual(checker.problems(root), [])

    def test_moved_bundle_fails(self):
        root = self.tree("new", [sha256("new")])
        (root / "src/agent_execution/bundled.rs").unlink()
        (problem,) = checker.problems(root)
        self.assertIn("bundled.rs not found", problem)

    def test_a_missing_list_fails(self):
        root = self.tree("new", [sha256("new")])
        source = root / "src/agent_execution/bundled.rs"
        source.write_text(source.read_text().replace("const BUNDLED:", "const REVISIONS:"))
        (problem,) = checker.problems(root)
        self.assertIn("BUNDLED not found", problem)

    def test_another_installed_asset_without_a_history_fails(self):
        root = self.tree("new", [sha256("new")])
        (root / "assets/skills/other").mkdir()
        (root / "assets/skills/other/SKILL.md").write_text("other")
        (root / "crates/cagents-host/src").mkdir(parents=True)
        (root / "crates/cagents-host/src/other.rs").write_text(
            'const OTHER: &str = include_str!("../../../assets/skills/other/SKILL.md");\n'
        )
        (problem,) = checker.problems(root)
        self.assertIn("names assets/skills/other/SKILL.md, which has no recorded hashes", problem)

    def test_an_installed_asset_named_any_other_way_needs_a_history(self):
        for source in (
            'include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/skills/other/SKILL.md"));\n',
            'include_str!("../../assets/skills/other/SKILL.md",);\n',
        ):
            with self.subTest(source=source):
                root = self.tree("new", [sha256("new")])
                (root / "crates/cagents-host/tests").mkdir(parents=True)
                (root / "crates/cagents-host/tests/other.rs").write_text(f"const OTHER: &str = {source}")
                (problem,) = checker.problems(root)
                self.assertIn("names assets/skills/other/SKILL.md", problem)

    def test_each_of_several_assets_in_one_source_is_checked(self):
        root = self.tree("new", [sha256("new")])
        (root / "assets/antigravity-plugin/cagents").mkdir(parents=True)
        (root / "assets/antigravity-plugin/cagents/deliver").write_text("script")
        source = root / "src/agent_execution/bundled.rs"
        source.write_text(
            source.read_text()
            + 'const PLUGIN_DELIVER: &str = include_str!("../../assets/antigravity-plugin/cagents/deliver");\n'
            + f'const PLUGIN_DELIVER_BUNDLED: &[&str] =\n    &["{sha256("old")}"];\n'
        )
        checker.BUNDLES = (
            (Path("src/agent_execution/bundled.rs"), "CONTENT", "BUNDLED"),
            (Path("src/agent_execution/bundled.rs"), "PLUGIN_DELIVER", "PLUGIN_DELIVER_BUNDLED"),
        )
        (problem,) = checker.problems(root)
        self.assertIn(
            f"assets/antigravity-plugin/cagents/deliver changed. Append {sha256('script')}", problem
        )

    def test_this_repository_records_every_bundled_hash(self):
        checker.BUNDLES = self._bundles
        self.assertEqual(checker.problems(SCRIPT.parent.parent), [])

    def test_build_output_is_not_scanned(self):
        root = self.tree("new", [sha256("new")])
        (root / "target/debug").mkdir(parents=True)
        (root / "target/debug/copy.rs").write_text('"assets/skills/other/SKILL.md"\n')
        self.assertEqual(checker.problems(root), [])


if __name__ == "__main__":
    unittest.main()
