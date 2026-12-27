#!/usr/bin/python3
"""Exercise scripts/check-lane-isolation on a small offline workspace of path crates."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/check-lane-isolation"
# Stand-ins named like the real graphs' marker packages.
MARKERS = ("libcosmic", "ghostty-vt-sys", "rusqlite", "cef-dll-sys", "iced_renderer", "diesel", "ashpd", "image")
VARS = {
    "cli": "--no-default-features --package cagents --package cagents-cli",
    "host": "--no-default-features --package cagents --package cagents-host --features cagents/host",
    "ui": "--no-default-features --package cagents --package cagents-ui --features cagents/ui",
    "editor": "--package editor",
    "transcript": "--no-default-features --package cagents-ui-transcript",
    "settings": "--no-default-features --package settings",
    "accounts": "--no-default-features --package cagents-ui-accounts",
    "automation": "--no-default-features --package automation",
    "composer": "--no-default-features --package composer",
    "review": "--no-default-features --package review",
    "work": "--no-default-features --package work",
    "dictate": "--no-default-features --package dictate",
    "browser_import": "--no-default-features --package browser-import",
    "cef": "--no-default-features --package browser-host --features engine",
}


def real_tool(name):
    """The toolchain's own executable: a version manager's shim would read the
    fixture's mise.toml as its own configuration."""
    if shutil.which("rustup"):
        found = subprocess.run(["rustup", "which", name], capture_output=True, text=True, cwd=ROOT)
        if found.returncode == 0:
            return found.stdout.strip()
    return name


CARGO = real_tool("cargo")


class LaneIsolationTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="lane-isolation-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        for marker in MARKERS:
            self.package(f"markers/{marker}", marker)
        self.package(".", "cagents", features={
            "host": ["dep:ghostty-vt-sys", "dep:rusqlite"],
            "ui": ["dep:rusqlite"],
        }, dependencies={
            "ghostty-vt-sys": '{ path = "markers/ghostty-vt-sys", optional = true }',
            "rusqlite": '{ path = "markers/rusqlite", optional = true }',
        }, workspace=True)
        # The application talks to the CEF browser host through its crate
        # without the engine.
        self.package("crates/cagents-ui", "cagents-ui",
                     dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
            "libcosmic": '{ path = "../../markers/libcosmic" }',
            "browser-host": '{ path = "../browser-host", default-features = false }',
        })
        self.package("crates/cagents-cli", "cagents-cli", dependencies={
            "cagents": '{ path = "../..", default-features = false }',
        })
        self.package("crates/cagents-host", "cagents-host", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["host"] }',
        })
        self.package("crates/editor", "editor", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.package("crates/dictate", "dictate")
        self.package("crates/browser-import", "browser-import")
        self.package("crates/browser-host", "browser-host", features={"engine": ["dep:cef-dll-sys"]}, dependencies={
            "cef-dll-sys": '{ path = "../../markers/cef-dll-sys", optional = true }',
        })
        self.package("crates/settings", "settings", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.package("crates/accounts", "cagents-ui-accounts", dependencies={
            "cagents": '{ path = "../..", default-features = false }',
        })
        self.package("crates/automation", "automation", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.package("crates/composer", "composer", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.package("crates/review", "review", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.package("crates/work", "work", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.package("crates/transcript", "cagents-ui-transcript", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        self.write_vars(VARS)

    def package(self, directory, name, features=None, dependencies=None, workspace=False):
        path = self.root / directory
        (path / "src").mkdir(parents=True, exist_ok=True)
        (path / "src/lib.rs").write_text("")
        manifest = ""
        if workspace:
            manifest += ('[workspace]\nmembers = [".", "crates/cagents-cli", "crates/cagents-host", "crates/cagents-ui", "crates/editor", "crates/dictate", "crates/settings", "crates/accounts", "crates/automation", "crates/composer", "crates/review", "crates/transcript", "crates/work", "crates/browser-host", "crates/browser-import"]\n'
                         'resolver = "3"\n\n')
        manifest += f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n'
        if features is not None:
            manifest += "\n[features]\n" + "".join(
                f"{feature} = {list(enabled)!r}\n".replace("'", '"') for feature, enabled in features.items())
        if dependencies:
            manifest += "\n[dependencies]\n" + "".join(
                f"{dependency} = {spec}\n" for dependency, spec in dependencies.items())
        (path / "Cargo.toml").write_text(manifest)

    def write_vars(self, variables):
        (self.root / "mise.toml").write_text("[vars]\n" + "".join(
            f'{lane} = "{selection}"\n' for lane, selection in variables.items()))

    def run_check(self, lock=True):
        environment = dict(os.environ, CARGO_NET_OFFLINE="true", CARGO_TARGET_DIR=str(self.root / "target"),
                           RUSTC=real_tool("rustc"))
        if lock:
            # The real checkout's lock is current, as its lanes require.
            subprocess.run([CARGO, "generate-lockfile", "--offline"], cwd=self.root, env=environment, check=True,
                           capture_output=True, timeout=60)
        return subprocess.run([str(SCRIPT), "--cargo", CARGO, "--root", str(self.root)], capture_output=True, text=True,
                              env=environment, timeout=120)

    def test_lanes_that_resolve_only_their_own_graphs_pass(self):
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{len(VARS)} lanes resolve only their own graphs", result.stdout)

    def test_a_ui_lane_that_resolves_ghostty_fails_and_says_through_what(self):
        # A crate split that reunifies the host's graph with the UI's.
        self.write_vars(dict(VARS, ui=VARS["ui"] + ",cagents/host"))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the ui lane resolves Ghostty (ghostty-vt-sys), through:", result.stderr)
        self.assertIn("ghostty-vt-sys v0.1.0", result.stderr)
        self.assertNotIn("the host lane", result.stderr)

    def test_an_application_lane_that_links_cef_fails(self):
        self.write_vars(dict(VARS, ui=VARS["ui"] + ",browser-host/engine"))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the ui lane resolves CEF (cef-dll-sys), through:", result.stderr)
        self.assertNotIn("the cef lane", result.stderr)

    def test_a_lane_that_builds_the_daemon_fails(self):
        self.write_vars(dict(VARS, ui=VARS["ui"] + " --package cagents-host"))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the ui lane resolves the daemon (cagents-host), through:", result.stderr)
        self.assertNotIn("the host lane", result.stderr)

    def test_a_non_cli_lane_that_resolves_cli_execution_fails(self):
        manifest = self.root / "crates/cagents-host/Cargo.toml"
        manifest.write_text(manifest.read_text() + '\n[dev-dependencies]\ncagents-cli = { path = "../cagents-cli" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the host lane resolves CLI execution (cagents-cli), through:", result.stderr)
        self.assertIn("cagents-host v0.1.0", result.stderr)

    def test_the_daemon_lane_cannot_resolve_the_work_client(self):
        self.package("crates/cagents-work-client", "cagents-work-client")
        manifest = self.root / "crates/cagents-host/Cargo.toml"
        manifest.write_text(manifest.read_text() + 'cagents-work-client = { path = "../cagents-work-client" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the host lane resolves the Work board client (cagents-work-client), through:", result.stderr)
        self.assertIn("cagents-host v0.1.0", result.stderr)

    def test_a_host_lane_that_resolves_the_ui_toolkit_fails(self):
        manifest = self.root / "crates/cagents-host/Cargo.toml"
        manifest.write_text(manifest.read_text() + 'libcosmic = { path = "../../markers/libcosmic" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the host lane resolves libcosmic (libcosmic)", result.stderr)

    def test_the_root_ui_crate_must_not_resolve_libcosmic_ashpd_or_image(self):
        manifest = self.root / "Cargo.toml"
        original = manifest.read_text()
        for package, label in (("libcosmic", "libcosmic"), ("ashpd", "desktop portals"), ("image", "image decoding")):
            with self.subTest(package=package):
                try:
                    manifest.write_text(
                        original.replace(
                            'ui = ["dep:rusqlite"]',
                            f'ui = ["dep:rusqlite", "dep:{package}"]',
                        ) + f'{package} = {{ path = "markers/{package}", optional = true }}\n'
                    )
                    result = self.run_check()
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(f"the cagents/ui crate resolves {label} ({package})", result.stderr)
                finally:
                    manifest.write_text(original)

    def test_no_lane_may_reintroduce_diesel(self):
        manifest = self.root / "crates/cagents-host/Cargo.toml"
        manifest.write_text(manifest.read_text() + 'diesel = { path = "../../markers/diesel" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the host lane resolves Diesel (diesel)", result.stderr)

    def test_the_browserless_editor_must_not_resolve_cef(self):
        self.write_vars(dict(VARS, editor="--package editor --package browser-host --features browser-host/engine"))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the editor lane resolves CEF (cef-dll-sys)", result.stderr)

    def test_a_dev_dependency_counts_because_the_lane_compiles_tests(self):
        manifest = self.root / "crates/dictate/Cargo.toml"
        manifest.write_text(manifest.read_text() + '\n[dev-dependencies]\nlibcosmic = { path = "../../markers/libcosmic" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the dictate lane resolves libcosmic (libcosmic)", result.stderr)

    def test_the_browser_import_must_not_resolve_the_ui_toolkit(self):
        manifest = self.root / "crates/browser-import/Cargo.toml"
        manifest.write_text(manifest.read_text() + '\n[dependencies]\nlibcosmic = { path = "../../markers/libcosmic" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the browser_import lane resolves libcosmic (libcosmic)", result.stderr)

    def test_the_editor_must_not_build_on_the_application(self):
        manifest = self.root / "crates/editor/Cargo.toml"
        manifest.write_text(manifest.read_text() + 'cagents-ui = { path = "../cagents-ui" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the editor lane resolves the application (cagents-ui)", result.stderr)

    def test_isolated_ui_packages_must_not_test_through_the_application(self):
        # A dev-dependency can pull the application into a narrow test lane.
        for lane in ("settings", "transcript", "accounts", "automation", "composer", "work"):
            with self.subTest(lane=lane):
                manifest = self.root / f"crates/{lane}/Cargo.toml"
                original = manifest.read_text()
                try:
                    manifest.write_text(original + '\n[dev-dependencies]\ncagents-ui = { path = "../cagents-ui" }\n')
                    result = self.run_check()
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(f"the {lane} lane resolves the application (cagents-ui)", result.stderr)
                finally:
                    manifest.write_text(original)

    def test_accounts_also_reject_a_direct_renderer_dev_dependency(self):
        manifest = self.root / "crates/accounts/Cargo.toml"
        manifest.write_text(manifest.read_text() +
                            '\n[dev-dependencies]\niced_renderer = { path = "../../markers/iced_renderer" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the accounts lane resolves Iced's renderer (iced_renderer)", result.stderr)

    def test_the_composer_must_not_depend_on_transcript_rendering(self):
        manifest = self.root / "crates/composer/Cargo.toml"
        manifest.write_text(manifest.read_text() + 'cagents-ui-transcript = { path = "../transcript" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the composer lane resolves the transcript (cagents-ui-transcript)", result.stderr)

    def test_a_selection_cargo_cannot_resolve_fails_with_its_error(self):
        self.write_vars(dict(VARS, dictate="--package no-such-package"))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the dictate lane cargo tree failed", result.stderr)
        self.assertIn("no-such-package", result.stderr)

    def test_dependencies_it_cannot_fetch_fail_before_any_lane_is_resolved(self):
        # Fetching is locked, so a stale or missing Cargo.lock is never rewritten.
        result = self.run_check(lock=False)
        self.assertEqual(result.returncode, 1)
        self.assertIn("could not fetch the dependencies Cargo.lock names", result.stderr)
        self.assertNotRegex(result.stderr, r"the \w+ lane")
        self.assertFalse((self.root / "Cargo.lock").exists())

    def test_a_lane_missing_from_mise_is_refused(self):
        self.write_vars({lane: selection for lane, selection in VARS.items() if lane != "dictate"})
        result = self.run_check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("mise.toml has no lane dictate", result.stderr)

    def write_test_commands(self, **replaced):
        """Gives the fixture the library test commands the shared library check compares."""
        commands = {
            "shared-cli": ("cagents", ()), "shared-host": ("cagents", ("host",)), "shared-ui": ("cagents", ("ui",)),
            "cli": ("cagents-cli", ()), "project-trust": ("cagents-cli", ()),
            "pull-request-signals": ("cagents-cli", ()), "terminal-client": ("cagents-cli", ()),
            "ui-accounts": ("cagents-ui-accounts", ()),
            **dict.fromkeys(("host", "daemon-process", "chat-host", "terminal-host", "source-control", "conversation-history",
                             "storage-host"), ("cagents-host", ())),
            "ui": ("cagents-ui", ()), "ui-automation": ("automation", ()), "ui-composer": ("composer", ()), "ui-kit": ("settings", ()),
            "ui-review": ("review", ()), "ui-settings": ("settings", ()), "ui-transcript": ("cagents-ui-transcript", ()), "ui-work": ("work", ()), **replaced,
        }
        lanes = {name: (package, None, ("--features", ",".join(features)) if features else ())
                 for name, (package, features) in commands.items()}
        self.package("crates/cagents-ui-kit", "cagents-ui-kit", features={"extra": []}, dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["ui"] }',
        })
        workspace = self.root / "Cargo.toml"
        workspace.write_text(workspace.read_text().replace('members = [', 'members = ["crates/cagents-ui-kit", ', 1))
        for user in ("cagents-ui", "editor", "settings", "automation", "composer", "review", "transcript", "work"):
            manifest = self.root / f"crates/{user}/Cargo.toml"
            manifest.write_text(manifest.read_text() + 'cagents-ui-kit = { path = "../cagents-ui-kit" }\n')
        (self.root / "scripts").mkdir()
        (self.root / "scripts/test-lib").write_text(f"LANES = {lanes!r}\n")

    def use_marker_feature_in_the_daemon(self):
        """The daemon turns on a feature of a dependency the library also uses."""
        self.package("markers/rusqlite", "rusqlite", features={"hooks": []})
        manifest = self.root / "crates/cagents-host/Cargo.toml"
        manifest.write_text(manifest.read_text()
                            + 'rusqlite = { path = "../../markers/rusqlite", features = ["hooks"] }\n')
        self.package("crates/daemon-part", "daemon-part", dependencies={
            "cagents": '{ path = "../..", default-features = false, features = ["host"] }',
        })
        workspace = self.root / "Cargo.toml"
        workspace.write_text(workspace.read_text().replace('members = [', 'members = ["crates/daemon-part", ', 1))
        self.write_test_commands(**{"terminal-host": ("daemon-part", ())})

    def test_commands_that_share_one_library_pass(self):
        self.write_test_commands()
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "the libraries are compared where builds run")
    def test_a_command_that_compiles_the_library_with_other_features_fails_and_names_them(self):
        self.use_marker_feature_in_the_daemon()
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("test:host and test:lib terminal-host each compile cagents,", result.stderr)
        self.assertIn("test:host has rusqlite#0.1.0 (lib) with features: hooks", result.stderr)
        self.assertIn("test:lib terminal-host has rusqlite#0.1.0 (lib) with features: none", result.stderr)
        self.assertNotIn("test:lib chat-host", result.stderr)

    def test_naming_the_feature_in_the_library_makes_the_commands_share_it(self):
        self.use_marker_feature_in_the_daemon()
        manifest = self.root / "Cargo.toml"
        manifest.write_text(manifest.read_text().replace(
            'host = ["dep:ghostty-vt-sys", "dep:rusqlite"]',
            'host = ["dep:ghostty-vt-sys", "dep:rusqlite", "rusqlite/hooks"]'))
        result = self.run_check()
        self.assertEqual(result.returncode, 0, result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "the libraries are compared where builds run")
    def test_a_command_that_compiles_another_ui_kit_fails(self):
        self.write_test_commands()
        manifest = self.root / "crates/composer/Cargo.toml"
        manifest.write_text(manifest.read_text().replace('path = "../cagents-ui-kit"', 'path = "../cagents-ui-kit", features = ["extra"]'))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("test:ui and test:lib ui-composer each compile cagents_ui_kit,", result.stderr)
        self.assertIn("cagents-ui-kit#0.1.0 (lib) with features: extra", result.stderr)
        self.assertNotIn("each compile cagents,", result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "the libraries are compared where builds run")
    def test_a_command_that_stops_linking_a_shared_library_fails(self):
        self.write_test_commands()
        manifest = self.root / "crates/composer/Cargo.toml"
        manifest.write_text(manifest.read_text().replace('cagents-ui-kit = { path = "../cagents-ui-kit" }\n', ""))
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("test:lib ui-composer no longer links cagents_ui_kit", result.stderr)
        self.assertNotIn("test:lib ui-settings", result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "the libraries are compared where builds run")
    def test_a_command_cargo_cannot_resolve_is_reported_with_the_rest(self):
        self.write_test_commands(**{"shared-cli": ("missing", ()), "host": ("missing", ())})
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        for command in ("shared-cli", "host"):
            self.assertIn(f"test:lib {command}: cargo could not resolve it", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    @unittest.skipUnless(sys.platform == "linux", "the libraries are compared where builds run")
    def test_a_dev_dependency_that_depends_on_the_library_fails(self):
        self.write_test_commands()
        manifest = self.root / "Cargo.toml"
        manifest.write_text(manifest.read_text()
                            + '\n[dev-dependencies]\ncagents-ui-accounts = { path = "crates/accounts" }\n')
        result = self.run_check()
        self.assertEqual(result.returncode, 1)
        self.assertIn("test:lib shared-cli compiles the shared library beside its test harness", result.stderr)


if __name__ == "__main__":
    unittest.main()
