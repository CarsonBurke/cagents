#!/usr/bin/python3
"""Contract tests for scripts/script_loader.py, and for how every script names and loads Python."""

import os
import pathlib
import re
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


class ScriptsNameTheirPython(unittest.TestCase):
    """`python3` found on PATH can be a shim, which can re-execute forever or stop to ask."""

    # What cargo-offload starts over SSH on the build host, under that host's own
    # HOME: no moved HOME there, and its path to Python isn't this host's to name.
    on_the_build_host = {
        ("cargo-offload", 'return ["python3", "-c", BOOTSTRAP, encoded]'),
        ("cargo-offload", 'RUNNER = ["python3", "-c",'),
    }
    # Text that names the language rather than running it, such as the code
    # samples scripts/fixture-workspace writes into generated conversations.
    language_names = {
        ("content.py", '"python": """def {name}(rows, *, batch=500):'),
    }
    bare = re.compile(r"(?<![\w/.-])python3?(?:\.\d+)?(?![\w.-])")

    def test_no_script_finds_python_on_path(self):
        found = []
        for script in sorted((ROOT / "scripts").rglob("*")):
            if not script.is_file():
                continue
            try:
                lines = script.read_text().splitlines()
            except UnicodeDecodeError:
                continue
            if lines and lines[0].startswith("#!") and "python" in lines[0] and not lines[0].startswith("#!/usr/bin/python3"):
                found.append(f"{script.name}:1: {lines[0]}")
            for number, line in enumerate(lines, 1):
                text = line.strip()
                if (text.startswith("#") or (script.name, text) in self.on_the_build_host
                        or (script.name, text) in self.language_names):
                    continue
                if self.bare.search(line):
                    found.append(f"{script.name}:{number}: {text}")
        self.assertEqual(found, [], "name /usr/bin/python3; see docs/development.md, Scripts and mise shims")


if __name__ == "__main__":
    unittest.main()
