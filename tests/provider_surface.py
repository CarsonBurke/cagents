#!/usr/bin/python3
"""Contracts for scripts/provider-surface."""
import contextlib
import io
import os
import subprocess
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

[[fake.gaps]]
what = "Forking a chat"
where = "src/fork.rs"
'''
FAKE = '''\
#!/bin/sh
case $1 in
--version) echo "fake v1.1.0 (build 3)" ;;
--help) [ "$FAKE_HELP" = no ] && { echo "no help today" >&2; exit 3; }
  printf '%s\\n' "Commands:" "  run|r  Runs --nothing" "Options:" "  -m, --model <M>  Not --this" ;;
acp) read -r line; echo "starting"; echo '{"id":0,"result":{"agentCapabilities":{"load":true,"image":false,"session":{"fork":{}}}}}'; exec sleep 60 ;;
schema) echo '{"$defs":{"ForkParams":{"properties":{"method":{"const":"session/fork"}}}}}' > "$3/a.json" ;;
esac
'''
# What a provider might do beside answering. The process is told from others' by its time.
STRAYS = f'''\
#!/bin/sh
echo written > "$HOME/mine"; echo written > /tmp/provider-surface-left-{os.getpid()}
echo written > "$(dirname "$0")/beside" 2>/dev/null
sleep {10_000_000 + os.getpid()} &
'''
OFFERED = ["acp load", "acp session", "acp session.fork", "command r", "command run",
           "method session/fork", "option --model", "type ForkParams"]


def confines():
    try:
        return subprocess.run([*surface.sandboxed("/usr"), "true"], capture_output=True).returncode == 0
    except FileNotFoundError:
        return False


class ProviderSurface(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.records = Path(folder.name)
        self.programs = self.records / "bin"
        self.programs.mkdir()
        self.fake = self.programs / "fake"
        self.fake.write_text(FAKE)
        self.fake.chmod(0o755)
        (self.records / "providers.toml").write_text(LISTING)
        self.homes = self.records / "homes"
        self.homes.mkdir()
        for patch in (mock.patch.object(surface, "RECORDS", self.records),
                      mock.patch.object(surface, "HOMES", self.homes),
                      mock.patch.dict(os.environ, {"PATH": f"{self.programs}:/usr/bin:/bin"})):
            patch.start()
            self.addCleanup(patch.stop)

    def run_script(self, *arguments):
        """Runs it without confining the provider, which CI's machines can't."""
        inside = self.records / "inside"

        def unconfined(home):
            inside.unlink(missing_ok=True)
            inside.symlink_to(home)
            return ["env"]

        with mock.patch.object(surface, "INSIDE", inside), mock.patch.object(surface, "sandboxed", unconfined):
            return self.run_confined(*arguments)

    def run_confined(self, *arguments):
        said = io.StringIO()
        with mock.patch.object(sys, "argv", ["provider-surface", *arguments]), contextlib.redirect_stdout(said):
            code = surface.main()
        return code, said.getvalue()

    def test_what_is_new_or_gone_is_listed_with_what_to_check_again(self):
        (self.records / "fake.txt").write_text("command old\n" + "".join(f"{name}\n" for name in OFFERED[1:]))
        code, said = self.run_script()
        self.assertEqual(code, 1)
        self.assertEqual(said, textwrap.dedent(f"""\
            other: not installed
            fake: 1.1.0, {self.fake}, last gone through with 1.0.0
              + acp load
              - command old
              ? cagents goes without: Forking a chat (src/fork.rs)
            """))

    def test_recording_writes_the_names_and_the_version_of_that_provider(self):
        self.assertEqual(self.run_script("--record", "fake"), (0, f"fake: recorded 8 names of 1.1.0, {self.fake}\n"))
        self.assertEqual((self.records / "fake.txt").read_text().splitlines(), OFFERED)
        listing = (self.records / "providers.toml").read_text()
        self.assertEqual(listing, LISTING.replace('"1.0.0"', '"1.1.0"'))
        self.assertEqual(self.run_script("fake"), (0, f"fake: 1.1.0, {self.fake}, last gone through with 1.1.0: the same names\n"))

    @unittest.skipUnless(confines(), "bubblewrap can't confine anything here")
    def test_a_provider_writes_to_its_passing_home_only_and_leaves_nothing_running(self):
        self.fake.write_text(FAKE.replace("#!/bin/sh\n", STRAYS))
        self.assertEqual(self.run_confined("--record", "fake")[0], 0)
        self.assertEqual((self.records / "fake.txt").read_text().splitlines(), OFFERED)
        self.assertFalse(Path(f"/tmp/provider-surface-left-{os.getpid()}").exists())
        self.assertEqual([path.name for path in self.programs.iterdir()], ["fake"])
        self.assertEqual(list(self.homes.iterdir()), [])
        running = subprocess.run(["pgrep", "-f", f"^sleep {10_000_000 + os.getpid()}$"], capture_output=True, text=True)
        self.assertEqual(running.stdout, "")

    def test_help_that_fails_records_nothing(self):
        listing = LISTING.replace('program = "fake"\n', 'program = "fake"\nenvironment = { FAKE_HELP = "no" }\n')
        (self.records / "providers.toml").write_text(listing)
        code, said = self.run_script("--record", "fake")
        self.assertEqual((code, said), (1, f"fake: can't be checked: {self.fake} --help failed: no help today\n"))
        self.assertFalse((self.records / "fake.txt").exists())
        self.assertEqual((self.records / "providers.toml").read_text(), listing)

    def test_an_older_one_than_was_gone_through_is_neither_compared_nor_recorded(self):
        (self.records / "providers.toml").write_text(LISTING.replace('"1.0.0"', '"1.10.0"'))
        for arguments in (["fake"], ["--record", "fake"]):
            with self.subTest(arguments):
                self.assertEqual(self.run_script(*arguments), (
                    0, f"fake: 1.1.0, {self.fake}, is older than 1.10.0, which was gone through\n"))
        self.assertFalse((self.records / "fake.txt").exists())

    def test_a_missing_acp_server_is_said(self):
        (self.records / "providers.toml").write_text(LISTING.replace('["fake", "acp"]', '["fake-acp"]'))
        self.assertEqual(self.run_script("fake"), (
            1, "fake: can't be checked: fake-acp, its ACP server, isn't installed\n"))


class KeptListing(unittest.TestCase):
    def test_the_kept_listing_has_names_for_every_version_gone_through(self):
        kept = ROOT / "docs/provider-surface"
        for name, provider in tomllib.loads((kept / "providers.toml").read_text()).items():
            with self.subTest(name):
                self.assertEqual(bool(provider["checked"]), (kept / f"{name}.txt").exists())
                for gap in provider.get("gaps", []):
                    self.assertEqual(set(gap), {"what", "where"})


if __name__ == "__main__":
    unittest.main()
