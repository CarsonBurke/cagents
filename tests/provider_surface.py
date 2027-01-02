#!/usr/bin/python3
"""Contracts for scripts/provider-surface."""
import contextlib
import io
import os
import sys
import tempfile
import textwrap
import tomllib
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_loader  # noqa: E402

surface = script_loader.load_script("provider_surface", ROOT / "scripts/provider-surface")
LISTING = '''# Kept.
[other]
program = "other-cli"
checked = "9"

[fake]
program = "fake"
acp = ["fake", "acp"]
schema = ["schema", "--out", "DIR"]
checked = "1.0.0"

[[fake.missing]]
what = "Forking a chat"
where = "src/fork.rs"
'''
FAKE = '''\
#!/bin/sh
case $1 in
--version) echo "fake v1.1.0 (build 3)" ;;
--help) echo "home was $HOME" >&2; printf '%s\\n' "Commands:" "  run|r  Runs --nothing" "Options:" "  -m, --model <M>  Not --this" ;;
acp) read -r line; echo "starting"; echo '{"id":0,"result":{"agentCapabilities":{"load":true,"image":false,"session":{"fork":{}}}}}'; sleep 60 ;;
schema) mkdir -p "$3"; echo '{"$defs":{"ForkParams":{"properties":{"method":{"const":"session/fork"}}}}}' > "$3/a.json" ;;
esac
'''
OFFERED = ["acp load", "acp session", "acp session.fork", "command r", "command run",
           "method session/fork", "option --model", "type ForkParams"]


class ProviderSurface(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.records = Path(folder.name)
        programs = self.records / "bin"
        programs.mkdir()
        (programs / "fake").write_text(FAKE)
        (programs / "fake").chmod(0o755)
        (self.records / "providers.toml").write_text(LISTING)
        for patch in (mock.patch.object(surface, "RECORDS", self.records),
                      # A container may not be let make a network.
                      mock.patch.object(surface, "NO_NETWORK", ()),
                      mock.patch.dict(os.environ, {"PATH": f"{programs}:/usr/bin:/bin"})):
            patch.start()
            self.addCleanup(patch.stop)

    def run_script(self, *arguments):
        said = io.StringIO()
        with mock.patch.object(sys, "argv", ["provider-surface", *arguments]), contextlib.redirect_stdout(said):
            code = surface.main()
        return code, said.getvalue()

    def test_what_is_new_or_gone_is_listed_with_what_to_check_again(self):
        (self.records / "fake.txt").write_text("command old\n" + "".join(f"{name}\n" for name in OFFERED[1:]))
        code, said = self.run_script()
        self.assertEqual(code, 1)
        self.assertEqual(said, textwrap.dedent("""\
            other: not installed
            fake: 1.1.0, last gone through with 1.0.0
              + acp load
              - command old
              ? still missing: Forking a chat (src/fork.rs)
            """))

    def test_recording_writes_the_names_and_the_version_of_that_provider(self):
        self.assertEqual(self.run_script("--record", "fake"), (0, "fake: recorded 8 names of 1.1.0\n"))
        self.assertEqual((self.records / "fake.txt").read_text().splitlines(), OFFERED)
        listing = (self.records / "providers.toml").read_text()
        self.assertEqual(listing, LISTING.replace('"1.0.0"', '"1.1.0"'))
        self.assertEqual(self.run_script("fake"), (0, "fake: 1.1.0, last gone through with 1.1.0: the same names\n"))

    def test_the_kept_listing_has_names_for_every_version_gone_through(self):
        kept = ROOT / "docs/provider-surface"
        for name, provider in tomllib.loads((kept / "providers.toml").read_text()).items():
            with self.subTest(name):
                self.assertEqual(bool(provider["checked"]), (kept / f"{name}.txt").exists())
                for missing in provider.get("missing", []):
                    self.assertEqual(set(missing), {"what", "where"})


if __name__ == "__main__":
    unittest.main()
