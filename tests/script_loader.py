#!/usr/bin/python3
"""Contract tests for scripts/script_loader.py."""

import os
import pathlib
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import script_loader


class ScriptLoaderTests(unittest.TestCase):
    def test_load_script_executes_extensionless_file_and_registers_module(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = pathlib.Path(tmp) / "sample-tool"
            script.write_text(
                "from dataclasses import dataclass\n"
                "@dataclass\n"
                "class Item:\n"
                "    value: int\n"
                "ANSWER = Item(42).value\n",
                encoding="utf-8",
            )
            name = "_cagents_test_sample_tool"
            sys.modules.pop(name, None)
            try:
                loaded = script_loader.load_script(name, script)
                self.assertEqual(loaded.ANSWER, 42)
                self.assertIs(sys.modules.get(name), loaded)
            finally:
                sys.modules.pop(name, None)

    def test_load_script_cleans_up_sys_modules_on_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = pathlib.Path(tmp) / "broken-tool"
            script.write_text("raise RuntimeError('boom')\n", encoding="utf-8")
            name = "_cagents_test_broken_tool"
            sys.modules.pop(name, None)
            with self.assertRaisesRegex(RuntimeError, "boom"):
                script_loader.load_script(name, script)
            self.assertNotIn(name, sys.modules)

    def test_load_sibling_and_repo_script_resolve_real_scripts(self):
        manifest = script_loader.load_repo_script(ROOT, "scripts/lane_manifest.py")
        self.assertTrue(hasattr(manifest, "load_lanes"))
        sentinel = script_loader.load_sibling(
            ROOT / "scripts" / "land-pr",
            "_cagents_test_sentinel_sibling",
            "main-build-sentinel",
            register=False,
        )
        self.assertTrue(hasattr(sentinel, "TEST_LANES"))

    def test_no_other_script_or_test_duplicates_source_file_loader(self):
        offenders = []
        allowed = {
            (ROOT / "scripts" / "script_loader.py").resolve(),
            pathlib.Path(__file__).resolve(),
        }
        for folder in (ROOT / "scripts", ROOT / "tests"):
            for current, dirnames, filenames in os.walk(folder):
                dirnames[:] = sorted(d for d in dirnames if d not in {"__pycache__", ".git"})
                for filename in sorted(filenames):
                    path = pathlib.Path(current) / filename
                    if path.is_symlink() or not path.is_file() or path.resolve() in allowed:
                        continue
                    if path.suffix not in {".py", ""}:
                        continue
                    try:
                        text = path.read_text(encoding="utf-8")
                    except UnicodeDecodeError:
                        continue
                    if "SourceFileLoader" in text:
                        offenders.append(path.relative_to(ROOT).as_posix())
        self.assertEqual(
            offenders,
            [],
            "Use scripts/script_loader.py instead of duplicating SourceFileLoader boilerplate",
        )


if __name__ == "__main__":
    unittest.main()
