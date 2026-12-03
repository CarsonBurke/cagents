"""Contracts for scripts/check-older-clients."""

import importlib.machinery
import importlib.util
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent.parent / "scripts" / "check-older-clients"
loader = importlib.machinery.SourceFileLoader("check_older_clients", str(SCRIPT))
spec = importlib.util.spec_from_loader(loader.name, loader)
checker = importlib.util.module_from_spec(spec)
loader.exec_module(checker)


class OlderClientProof(unittest.TestCase):
    def tree(self, protocol, proven, recordings):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        root = Path(directory.name)
        (root / "src/terminal/ipc").mkdir(parents=True)
        (root / "src/terminal/ipc.rs").write_text(
            f"/// Docs.\npub const PROTOCOL_VERSION: u16 = {protocol};\n"
        )
        clients = "".join(
            f"const C{index}: OlderClient = OlderClient {{\n    proven_at: {value},\n}};\n"
            for index, value in enumerate(proven)
        )
        # A test fixture's symbolic value is not a claim about the release.
        clients += "fn knowing() -> OlderClient { OlderClient { proven_at: PROTOCOL_VERSION, } }\n"
        older_clients = root / checker.OLDER_CLIENTS
        older_clients.parent.mkdir(parents=True)
        older_clients.write_text(clients)
        (root / "tests/fixtures/wire-formats").mkdir(parents=True)
        for recording in recordings:
            (root / f"tests/fixtures/wire-formats/{recording}.json").write_text("{}\n")
        return root

    def commit(self, root):
        subprocess.run(["git", "init", "-q", str(root)], check=True)
        subprocess.run(["git", "-C", str(root), "add", "."], check=True)
        subprocess.run(
            [
                "git", "-C", str(root),
                "-c", "user.name=Test", "-c", "user.email=test@example.com",
                "commit", "-qm", "fixture",
            ],
            check=True,
        )

    def test_clients_proven_at_the_recorded_protocol_pass(self):
        self.assertEqual(checker.problems(self.tree(151, [151], [128, 129, 151])), [])

    def test_a_bump_without_a_recording_fails(self):
        (problem,) = checker.problems(self.tree(152, [152], [128, 151]))
        self.assertIn("152.json is missing", problem)

    def test_a_client_proven_at_an_earlier_protocol_fails(self):
        (problem,) = checker.problems(self.tree(151, [129], [128, 129, 151]))
        self.assertIn("proven at protocol 129, not 151", problem)

    def test_a_recording_newer_than_the_protocol_fails(self):
        (problem,) = checker.problems(self.tree(151, [151], [151, 152]))
        self.assertIn("152.json is newer", problem)

    def test_a_moved_older_client_list_fails(self):
        root = self.tree(151, [151], [151])
        (root / checker.OLDER_CLIENTS).unlink()
        (problem,) = checker.problems(root)
        self.assertIn("older_clients.rs not found", problem)

    def test_a_tree_from_before_the_move_is_still_checked(self):
        root = self.tree(151, [129], [128, 129, 151])
        (root / checker.OLDER_CLIENTS).rename(root / checker.LEGACY_OLDER_CLIENTS)
        self.commit(root)
        (problem,) = checker.problems_in_tree(root, "HEAD^{tree}")
        self.assertIn("proven at protocol 129, not 151", problem)

    def test_two_older_client_lists_fail(self):
        root = self.tree(151, [151], [151])
        (root / checker.LEGACY_OLDER_CLIENTS).write_text(
            (root / checker.OLDER_CLIENTS).read_text()
        )
        (problem,) = checker.problems(root)
        self.assertIn("older-client lists exist at both", problem)

    def test_a_git_tree_is_checked_like_a_directory(self):
        for proven in [151, 129]:
            with self.subTest(proven=proven):
                root = self.tree(151, [proven], [128, 129, 151])
                self.commit(root)
                self.assertEqual(
                    checker.problems_in_tree(root, "HEAD^{tree}"),
                    checker.problems(root),
                )

    def test_a_git_tree_ignores_a_git_dir_pointing_elsewhere(self):
        root = self.tree(151, [129], [128, 129, 151])
        self.commit(root)
        expected = checker.problems(root)
        elsewhere = tempfile.TemporaryDirectory()
        self.addCleanup(elsewhere.cleanup)
        subprocess.run(["git", "init", "-q", elsewhere.name], check=True)
        saved = os.environ.get("GIT_DIR")
        os.environ["GIT_DIR"] = str(Path(elsewhere.name) / ".git")
        try:
            self.assertEqual(checker.problems_in_tree(root, "HEAD^{tree}"), expected)
        finally:
            if saved is None:
                del os.environ["GIT_DIR"]
            else:
                os.environ["GIT_DIR"] = saved

    def test_a_tree_without_the_protocol_has_nothing_to_check(self):
        root = self.tree(151, [151], [151])
        (root / "src/terminal/ipc.rs").unlink()
        self.commit(root)
        self.assertIsNone(checker.problems_in_tree(root, "HEAD^{tree}"))


if __name__ == "__main__":
    unittest.main()
