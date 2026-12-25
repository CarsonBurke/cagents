#!/usr/bin/python3
"""scripts/native-evidence with this repository's own runner, manifests and CEF
helper, where tests/native_evidence.py's checkouts have stand-ins for them."""
import json
from pathlib import Path
import shutil
import subprocess
import sys
import unittest

REPOSITORY = Path(__file__).resolve().parent.parent
sys.path[:0] = [str(REPOSITORY / "scripts"), str(REPOSITORY / "tests")]
import native_evidence
from script_loader import load_script

# What a checkout's own development runner starts or loads: itself, the gate
# and what installs with it, and the lane and CEF helpers.
RUNNER_SCRIPTS = (
    "run-development", "refuse-compile", "cargo-lane", "cargo_tests.py", "cargo_warnings.py", "lane_manifest.py",
    "cef-dist", "script_loader.py", "cargo-gate", "cargo-gate-command.py", "cargo-gate-rustc-guard", "cargo-gate-sync.py",
    "cargo-host-test-helper.py", "cargo-incremental-retry.py", "cargo-offload", "cargo_artifacts.py",
    "cargo_build_layout.py", "cargo_lease_timing.py", "cargo_unit_store.py", "build-disk-guard", "build-host",
    "git_ancestry.py", "install-cargo-gate", "memory-capped", "native_slots.py", "offload_client.py",
    "prune-build-dirs", "seed-build-dir",
)


class RepositoryRunner(native_evidence.EvidenceFixture):
    def checkout_with_repository_runner(self) -> Path:
        checkout = self.checkout("after")
        for script in RUNNER_SCRIPTS:
            shutil.copy2(REPOSITORY / "scripts" / script, checkout / "scripts" / script)
        # Native evidence selects each product's build from its manifest.
        for package in ("cagents-cli", "cagents-ui", "cagents-host", "cagents-browser"):
            (checkout / "crates" / package).mkdir(parents=True)
            shutil.copy(REPOSITORY / "crates" / package / "Cargo.toml", checkout / "crates" / package)
        (checkout / "mise.toml").write_text('[tools]\nzig = "0.15.2"\n')
        git = ["git", "-C", str(checkout), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
        subprocess.run([*git, "add", "."], check=True, env=self.env)
        subprocess.run([*git, "commit", "-qm", "real runner"], check=True, env=self.env)
        return checkout

    def prepared_cef_root(self) -> Path:
        cef_dist = load_script("cef_dist", REPOSITORY / "scripts/cef-dist")
        root = self.root / "cef"
        prepared = cef_dist.directory(root)
        prepared.mkdir(parents=True, exist_ok=True)
        (prepared / "archive.json").write_text(
            json.dumps({"sha256": cef_dist.SHA256[cef_dist.target()[1]], "files": {}})
        )
        return root

    def test_the_repositorys_own_runner_starts_through_the_session_cargo(self) -> None:
        checkout = self.checkout_with_repository_runner()
        self.run_tool("build", "after", str(checkout))
        built = (self.logs / "cargo").read_text()
        metadata = (self.logs / "cargo-metadata").read_text()
        started = self.run_tool("start", "after", "--instance", "native-review", check=False)
        self.assertEqual(started.returncode, 0, (self.logs / "app-output").read_text())
        self.wait_for(lambda: (self.logs / "ui-ran").exists(), '(self.logs / "ui-ran").exists()')
        self.assertTrue((self.logs / "ui-ran").exists(), "the runner did not start the recorded UI")
        self.assertEqual((self.logs / "cargo").read_text(), built)
        self.assertEqual((self.logs / "cargo-metadata").read_text(), metadata)
        self.run_tool("stop")

    def test_a_cef_side_builds_the_browser_host_and_runs_the_runner_with_cef(self) -> None:
        checkout = self.checkout_with_repository_runner()
        # A distribution scripts/cef-dist accepts as prepared, so the runner
        # downloads nothing.
        self.env["CEF_PATH"] = str(self.prepared_cef_root())
        self.run_tool("build", "after", str(checkout), "--cef")
        built = (self.logs / "cargo").read_text()
        self.assertIn("--no-default-features -p cagents-ui --features development --bin cagents-ui", built)
        self.assertIn("-p cagents-browser --features engine --bin cagents-browser", built)
        self.assertIn("lane cef", (self.task / "target-after" / "evidence-source").read_text())
        started = self.run_tool("start", "after", "--instance", "native-review", check=False)
        self.assertEqual(started.returncode, 0, (self.logs / "app-output").read_text())
        self.wait_for(lambda: (self.logs / "ui-ran").exists(), '(self.logs / "ui-ran").exists()')
        # The runner built nothing more than the side did, with --cef.
        self.assertTrue((self.logs / "ui-ran").exists(), "the runner did not start the recorded UI")
        self.assertEqual((self.logs / "cargo").read_text(), built)
        self.run_tool("stop")

    def test_an_integrated_side_builds_and_runs_the_embedded_browser_lane_with_cef(self) -> None:
        checkout = self.checkout_with_repository_runner()
        self.env["CEF_PATH"] = str(self.prepared_cef_root())
        self.run_tool("build", "after", str(checkout), "--integrated")
        built = (self.logs / "cargo").read_text()
        self.assertIn("--no-default-features -p cagents-ui --features development --bin cagents-ui", built)
        self.assertIn("-p cagents-browser --features engine --bin cagents-browser", built)
        self.assertNotIn("development,ui --bin cagents-ui", built)
        self.assertIn("lane integrated", (self.task / "target-after" / "evidence-source").read_text())
        started = self.run_tool("start", "after", "--instance", "native-review", check=False)
        self.assertEqual(started.returncode, 0, (self.logs / "app-output").read_text())
        self.wait_for(lambda: (self.logs / "ui-ran").exists(), '(self.logs / "ui-ran").exists()')
        # The real runner asked the session's cargo only for what was built.
        self.assertTrue((self.logs / "ui-ran").exists(), "the runner did not start the recorded UI")
        self.assertEqual((self.logs / "cargo").read_text(), built)
        self.run_tool("stop")
        # A browserless build of the same side goes back to that lane.
        self.run_tool("build", "after", str(checkout))
        self.assertIn("lane browserless", (self.task / "target-after" / "evidence-source").read_text())


if __name__ == "__main__":
    unittest.main()
