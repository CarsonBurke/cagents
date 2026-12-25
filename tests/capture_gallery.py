#!/usr/bin/env python3
"""Contract tests for scripts/capture-gallery without Rust builds or a compositor."""

from __future__ import annotations

import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import tempfile
import textwrap
import tomllib
import unittest

REPOSITORY = Path(__file__).resolve().parent.parent
SCRIPT = REPOSITORY / "scripts" / "capture-gallery"
AUTHORITY_NAMES = ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN")
SHOT_PATTERN = re.compile(r"^([a-z0-9]+)-([a-z0-9]+)-(dark|light)-([0-9]+)\.webp$")
HANG_GUARD = 30

QUICK_SURFACES = {
    "firstrun",
    "workspace",
    "sidebar",
    "chat",
    "composer",
    "palette",
    "newtab",
    "resume",
    "terminal",
    "editor",
    "diff",
    "worktrees",
    "workboard",
    "accounts",
    "settings",
    "automations",
    "statusbar",
    "device",
    "pr",
    "plan",
}


def write_executable(path: Path, body: str) -> None:
    path.write_text(textwrap.dedent(body).lstrip(), encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if k not in AUTHORITY_NAMES}
    env.pop("CAGENTS_EVIDENCE_TASK", None)
    env.pop("CAGENTS_EVIDENCE_REMOTE", None)
    if extra:
        env.update(extra)
    return env


class CaptureGalleryContracts(unittest.TestCase):
    def setUp(self) -> None:
        self.root = Path(tempfile.mkdtemp(prefix="cg-", dir="/var/tmp"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.head = subprocess.run(
            ["git", "-C", str(REPOSITORY), "rev-parse", "HEAD"],
            capture_output=True, text=True, check=True, timeout=HANG_GUARD,
        ).stdout.strip()
        self.head10 = self.head[:10]

    def run_script(self, *args: str, extra_env: dict[str, str] | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(
            [str(SCRIPT), *args],
            env=clean_env(extra_env),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=HANG_GUARD,
        )

    def test_help_documents_interface(self) -> None:
        for flag in ("--help", "-h"):
            with self.subTest(flag=flag):
                result = self.run_script(flag)
                self.assertEqual(result.returncode, 0, result.stderr)
                for token in (
                    "--commit",
                    "--out",
                    "--remote",
                    "--round",
                    "--task",
                    "--narrow-width",
                    "--dry-run",
                    "--list-shots",
                    "SURFACE-STATE-THEME-WIDTH.webp",
                ):
                    self.assertIn(token, result.stdout)

    def test_argument_validation_rejects_invalid_inputs(self) -> None:
        out_dir = str(self.root / "out")
        cases = (
            ("--unknown-flag",),
            ("--round", "invalid", "--list-shots"),
            ("--commit", "HEAD"),
            ("--out", out_dir, "--remote", "bad host", "--dry-run"),
            ("--out", out_dir, "--width", "0", "--dry-run"),
            ("--out", out_dir, "--height", "abc", "--dry-run"),
            ("--out", out_dir, "--narrow-width", "-1", "--dry-run"),
            ("--out", out_dir, "--limit", "1801", "--dry-run"),
            ("--out", out_dir, "--commit", "refs/heads/does-not-exist-99999", "--dry-run"),
            ("--out", out_dir, "--task", str(REPOSITORY / "nested-task"), "--dry-run"),
            ("--out", out_dir, "--remote", "fw16", "--task", str(self.root / "name-longer-than-18-chars"), "--dry-run"),
        )
        for args in cases:
            with self.subTest(args=args):
                result = self.run_script(*args)
                self.assertEqual(result.returncode, 2, f"stdout={result.stdout}\nstderr={result.stderr}")

    def test_list_shots_quick_covers_all_primary_surfaces(self) -> None:
        result = self.run_script("--list-shots", "--round", "quick")
        self.assertEqual(result.returncode, 0, result.stderr)
        shots = [line.strip() for line in result.stdout.splitlines() if line.strip()]
        self.assertEqual(len(shots), len(set(shots)), "duplicate shot names in quick manifest")
        surfaces = set()
        for shot in shots:
            match = SHOT_PATTERN.match(shot)
            self.assertIsNotNone(match, f"shot does not match SURFACE-STATE-THEME-WIDTH.webp: {shot}")
            surface, _state, theme, width = match.groups()
            surfaces.add(surface)
            self.assertEqual(theme, "dark")
            self.assertEqual(width, "1500")
        self.assertTrue(QUICK_SURFACES <= surfaces, f"missing surfaces: {QUICK_SURFACES - surfaces}")

    def test_list_shots_full_extends_quick_with_light_narrow_scales_and_errors(self) -> None:
        quick = self.run_script("--list-shots", "--round", "quick").stdout.splitlines()
        full_default = self.run_script("--list-shots", "--round", "full")
        self.assertEqual(full_default.returncode, 0, full_default.stderr)
        full = [line.strip() for line in full_default.stdout.splitlines() if line.strip()]
        self.assertEqual(len(full), len(set(full)), "duplicate shot names in full manifest")
        self.assertTrue(set(quick) < set(full), "full manifest must be a strict superset of quick")

        themes, widths, states = set(), set(), set()
        for shot in full:
            match = SHOT_PATTERN.match(shot)
            self.assertIsNotNone(match, f"bad shot filename: {shot}")
            _surface, state, theme, width = match.groups()
            themes.add(theme)
            widths.add(width)
            states.add(state)

        self.assertEqual(themes, {"dark", "light"})
        self.assertIn("900", widths)
        self.assertIn("1500", widths)
        for expected_state in ("scale125", "scale150", "narrow", "hover", "focus", "disconnected", "offline", "ratelimit"):
            self.assertIn(expected_state, states)

        custom = self.run_script("--list-shots", "--round", "full", "--narrow-width", "720")
        self.assertEqual(custom.returncode, 0, custom.stderr)
        self.assertIn("workspace-narrow-dark-720.webp", custom.stdout.splitlines())

    def test_dry_run_local_and_remote_plans(self) -> None:
        out_dir = self.root / "gallery"
        task_dir = self.root / "gal-task"

        local = self.run_script(
            "--commit", "HEAD", "--out", str(out_dir), "--task", str(task_dir), "--round", "quick", "--dry-run",
        )
        self.assertEqual(local.returncode, 0, local.stderr)
        self.assertIn("mode: local", local.stdout)
        self.assertIn(f"commit10: {self.head10}", local.stdout)
        self.assertIn(f"out: {out_dir / self.head10}", local.stdout)
        self.assertIn("native_slots.py run", local.stdout)
        self.assertFalse(out_dir.exists(), "--dry-run must not create output directories")

        # Remote dry-run succeeds even when caller carries inherited agent authority.
        remote = self.run_script(
            "--commit", "HEAD", "--out", str(out_dir), "--task", str(task_dir),
            "--remote", "fw16", "--round", "full", "--dry-run",
            extra_env={"CAGENTS_AGENT_AUTHORITY": "stub-hosted-authority"},
        )
        self.assertEqual(remote.returncode, 0, remote.stderr)
        self.assertIn("mode: remote (fw16)", remote.stdout)
        self.assertIn(f"--remote fw16 --task {task_dir} build before {self.head}", remote.stdout)
        self.assertIn("ssh fw16 (wrapped in native_slots.py run", remote.stdout)
        self.assertIn(f"scp fw16:.local/state/cev/{task_dir.name}/gallery-out/{self.head10}/*.webp", remote.stdout)

    def test_local_capture_refuses_inherited_authority(self) -> None:
        out_dir = self.root / "gallery"
        task_dir = self.root / "gal-auth"
        result = self.run_script(
            "--commit", "HEAD", "--out", str(out_dir), "--task", str(task_dir),
            extra_env={"CAGENTS_AGENT_AUTHORITY": "stub-hosted-authority"},
        )
        self.assertEqual(result.returncode, 77, result.stderr)
        self.assertIn("genuine User shell", result.stderr)
        self.assertFalse(out_dir.exists())

    def test_settings_toml_generation_and_fixture_home_guard(self) -> None:
        fixture = self.root / "marked-fixture"
        fixture.mkdir()
        (fixture / ".cagents-fixture-root").touch()
        settings_path = fixture / "config" / "cagents-development" / "settings.toml"

        for theme, scale in (("dark", "1.0"), ("light", "1.25"), ("dark", "1.5")):
            with self.subTest(theme=theme, scale=scale):
                result = self.run_script("__write-settings", str(settings_path), theme, scale)
                self.assertEqual(result.returncode, 0, result.stderr)
                parsed = tomllib.loads(settings_path.read_text(encoding="utf-8"))
                self.assertEqual(parsed["schema_version"], 3)
                self.assertEqual(parsed["app_theme"], theme)
                self.assertAlmostEqual(parsed["ui_scale"], float(scale))
                self.assertEqual(parsed["account_usage_display"], "left")
                self.assertEqual(parsed["context_usage_display"], "used")

        # Unmarked directory must be refused by require_fixture_home.
        unmarked = self.root / "unmarked" / "settings.toml"
        refused = self.run_script("__write-settings", str(unmarked), "dark", "1.0")
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("not inside a marked fixture home", refused.stderr)
        self.assertFalse(unmarked.exists())

        # Invalid theme or scale must be refused.
        bad_theme = self.run_script("__write-settings", str(settings_path), "sepia", "1.0")
        self.assertEqual(bad_theme.returncode, 2)
        bad_scale = self.run_script("__write-settings", str(settings_path), "dark", "9.9")
        self.assertEqual(bad_scale.returncode, 2)

    def test_index_md_generation_from_webp_files(self) -> None:
        gallery = self.root / "out" / self.head10
        gallery.mkdir(parents=True)
        sample_shots = (
            "firstrun-empty-dark-1500.webp",
            "workspace-overview-dark-1500.webp",
            "workspace-overview-light-1500.webp",
            "workspace-narrow-dark-900.webp",
            "workspace-scale125-dark-1500.webp",
            "pr-review-dark-1500.webp",
            "plan-approval-dark-1500.webp",
            "accounts-disconnected-dark-1500.webp",
        )
        for name in sample_shots:
            (gallery / name).write_bytes(b"RIFF\x00\x00\x00\x00WEBP")

        result = self.run_script("__render-index", str(gallery), self.head, "full")
        self.assertEqual(result.returncode, 0, result.stderr)

        index_path = gallery / "index.md"
        self.assertTrue(index_path.is_file())
        content = index_path.read_text(encoding="utf-8")
        self.assertIn(f"`{self.head10}`", content)
        self.assertIn(f"`{self.head}`", content)
        self.assertIn("- **Round:** `full`", content)
        self.assertIn(f"- **Captured images:** {len(sample_shots)}", content)
        for name in sample_shots:
            self.assertIn(f"]({name})", content)
        self.assertIn("## Workspace", content)
        self.assertIn("## Pull requests & review", content)
        self.assertIn("## Plan card & approval", content)
        self.assertIn("`900px`", content)
        self.assertIn("`disconnected`", content)
        self.assertNotIn(str(self.root), content)

    def test_remote_orchestration_with_stubbed_tools(self) -> None:
        stub_bin = self.root / "bin"
        stub_bin.mkdir()
        log_dir = self.root / "logs"
        log_dir.mkdir()
        out_dir = self.root / "gallery"
        task_dir = self.root / "gal-stub"

        stub_ne = stub_bin / "native-evidence"
        write_executable(
            stub_ne,
            f"""
            #!/bin/bash
            printf '%s\\n' "$*" >> {str(log_dir / 'ne.log')!r}
            """,
        )
        write_executable(
            stub_bin / "ssh",
            f"""
            #!/bin/bash
            printf '%s\\n' "$*" >> {str(log_dir / 'ssh-args.log')!r}
            cat > {str(log_dir / 'ssh-stdin.sh')!r}
            """,
        )
        write_executable(
            stub_bin / "scp",
            f"""
            #!/bin/bash
            printf '%s\\n' "$*" >> {str(log_dir / 'scp.log')!r}
            dest="${{@: -1}}"
            mkdir -p -- "$dest"
            printf 'RIFF....WEBP' > "$dest/workspace-overview-dark-1500.webp"
            printf 'RIFF....WEBP' > "$dest/plan-approval-dark-1500.webp"
            """,
        )

        # Pre-seed a stale shot in OUT/<COMMIT10> to verify prior .webp files are cleared.
        gallery = out_dir / self.head10
        gallery.mkdir(parents=True)
        stale_shot = gallery / "stale-old-dark-1500.webp"
        stale_shot.write_bytes(b"RIFF\x00\x00\x00\x00WEBP")

        result = self.run_script(
            "--commit", "HEAD",
            "--out", str(out_dir),
            "--remote", "fw16",
            "--round", "quick",
            "--task", str(task_dir),
            extra_env={
                "PATH": f"{stub_bin}{os.pathsep}{os.environ['PATH']}",
                "CAGENTS_GALLERY_NATIVE_EVIDENCE": str(stub_ne),
                "CAGENTS_AGENT_AUTHORITY": "stub-hosted-authority",
            },
        )
        self.assertEqual(result.returncode, 0, f"stdout={result.stdout}\nstderr={result.stderr}")

        ne_log = (log_dir / "ne.log").read_text(encoding="utf-8").strip()
        self.assertEqual(ne_log, f"--remote fw16 --task {task_dir} build before {self.head}")

        ssh_args = (log_dir / "ssh-args.log").read_text(encoding="utf-8")
        self.assertIn("fw16 bash -s", ssh_args)
        ssh_stdin = (log_dir / "ssh-stdin.sh").read_text(encoding="utf-8")
        self.assertIn("unset CAGENTS_EVIDENCE_REMOTE CAGENTS_EVIDENCE_TASK", ssh_stdin)
        self.assertIn("native_slots.py", ssh_stdin)
        self.assertIn("__capture-local", ssh_stdin)
        self.assertIn("trap cleanup_remote EXIT", ssh_stdin)

        scp_log = (log_dir / "scp.log").read_text(encoding="utf-8")
        self.assertIn(f"fw16:.local/state/cev/{task_dir.name}/gallery-out/{self.head10}/*.webp", scp_log)

        self.assertFalse(stale_shot.exists(), "stale .webp files must be cleared before fetching new shots")
        index_md = (gallery / "index.md").read_text(encoding="utf-8")
        self.assertNotIn("stale-old-dark-1500.webp", index_md)
        self.assertIn("workspace-overview-dark-1500.webp", index_md)
        self.assertIn("plan-approval-dark-1500.webp", index_md)
        self.assertIn("- **Captured images:** 2", index_md)

    def test_narrow_width_fallback_caches_width_and_handles_double_refusal(self) -> None:
        stub_bin = self.root / "bin"
        stub_bin.mkdir()
        task_dir = self.root / "narrow-task"
        (task_dir / "fixture").mkdir(parents=True)
        (task_dir / ".cagents-fixture-root").touch()
        width_state = self.root / "current-width"
        start_log = self.root / "starts.log"

        stub_ne = stub_bin / "native-evidence"
        write_executable(
            stub_ne,
            f"""
            #!/bin/bash
            # Skip leading --task DIR
            if [ "${{1:-}}" = --task ]; then shift 2; fi
            case "${{1:-}}" in
                start)
                    w=""
                    while [ "$#" -gt 0 ]; do
                        if [ "$1" = --width ]; then w=$2; shift 2; continue; fi
                        shift
                    done
                    printf '%s\\n' "$w" > {str(width_state)!r}
                    printf '%s\\n' "$w" >> {str(start_log)!r}
                    exit 0
                    ;;
                drive)
                    w=$(cat {str(width_state)!r})
                    min_w=${{STUB_MIN_WINDOW_WIDTH:-900}}
                    printf '{{"window":{{"size":[%s,900]}},"output":{{"logical":{{"width":%s,"height":900}}}}}}\\n' "$min_w" "$w"
                    exit 0
                    ;;
                stop)
                    exit 0
                    ;;
            esac
            """,
        )

        # Request 720 twice with fallback 900: first attempt falls back to 900,
        # second attempt uses cached active_narrow_width=900 without retrying 720.
        result = self.run_script(
            "__start-narrow",
            "--task", str(task_dir),
            "--theme", "dark",
            "--narrow-width", "720",
            "--narrow-fallback", "900",
            "--height", "900",
            "--repeat", "2",
            extra_env={"CAGENTS_GALLERY_NATIVE_EVIDENCE": str(stub_ne)},
        )
        self.assertEqual(result.returncode, 0, f"stdout={result.stdout}\nstderr={result.stderr}")
        self.assertEqual(result.stdout.splitlines(), ["900", "900"])
        self.assertIn("narrow width 720 was refused; falling back to 900", result.stderr)
        starts = start_log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(starts, ["720", "900", "900"])

        # Even if fallback 900 also fails viewport check, fail cleanly with a warning.
        start_log.unlink()
        both_refused = self.run_script(
            "__start-narrow",
            "--task", str(task_dir),
            "--theme", "dark",
            "--narrow-width", "720",
            "--narrow-fallback", "900",
            "--height", "900",
            extra_env={
                "CAGENTS_GALLERY_NATIVE_EVIDENCE": str(stub_ne),
                "STUB_MIN_WINDOW_WIDTH": "1100",
            },
        )
        self.assertEqual(both_refused.returncode, 1)
        self.assertIn("narrow fallback width 900 also failed to fit 900x900", both_refused.stderr)
        self.assertEqual(start_log.read_text(encoding="utf-8").splitlines(), ["720", "900"])

    def test_cleanup_local_trap_uses_global_task_under_set_u(self) -> None:
        script_text = SCRIPT.read_text(encoding="utf-8")
        # cleanup_local runs on EXIT after capture_local returns, so referencing
        # capture_local's `local task` fails under `set -u`.
        self.assertIn("CLEANUP_LOCAL_TASK=$task", script_text)
        self.assertIn('"$native_evidence_bin" --task "$CLEANUP_LOCAL_TASK" stop', script_text)
        self.assertNotIn("locate_text 'New channel|invoice|rounding drift'", script_text)


if __name__ == "__main__":
    unittest.main()
