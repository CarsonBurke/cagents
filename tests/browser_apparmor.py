#!/usr/bin/env python3
"""The Debian package's AppArmor maintainer script, against a stand-in
apparmor_parser in a private tree that stands for /."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "packaging/apparmor/maintainer-script"
PROFILE = ROOT / "packaging/apparmor/cagents-browser"
# Bounds only a hang; a passing run returns as soon as its process exits.
HANG_GUARD = 30
# A parser that accepts the profile when FIXTURE_PARSER_VERSION is 4 or
# later, as AppArmor 4 does and 3 does not, and loads it only where the
# kernel's AppArmor stands. Every call is recorded.
PARSER = """#!/bin/sh
printf '%s\\n' "$*" >> "$FIXTURE_CALLS"
case $1 in
    --skip-kernel-load) [ "$FIXTURE_PARSER_VERSION" -ge 4 ] ;;
    --replace) [ -z "${FIXTURE_LOAD_FAILS:-}" ] ;;
    --remove) [ -z "${FIXTURE_REMOVE_FAILS:-}" ] ;;
    *) exit 2 ;;
esac
"""


class BrowserAppArmor(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="cagents-apparmor-", dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.shipped = self.root / "usr/share/cagents/apparmor/cagents-browser"
        self.shipped.parent.mkdir(parents=True)
        self.shipped.write_bytes(PROFILE.read_bytes())
        self.profiles = self.root / "etc/apparmor.d"
        self.profiles.mkdir(parents=True)
        self.profile = self.profiles / "cagents-browser"
        self.kernel = self.root / "sys/kernel/security/apparmor"
        self.kernel.mkdir(parents=True)
        self.tools = self.root / "tools"
        self.tools.mkdir()
        self.base_tools = self.root / "base-tools"
        self.base_tools.mkdir()
        for utility in ("install", "rm"):
            resolved = shutil.which(utility)
            self.assertIsNotNone(resolved, f"missing host utility: {utility}")
            (self.base_tools / utility).symlink_to(resolved)
        self.calls = self.root / "calls"
        self.tool("apparmor_parser", PARSER)
        self.tool("ischroot", "#!/bin/sh\n[ -n \"${FIXTURE_CHROOT:-}\" ]\n")
        self.environment = {
            "PATH": f"{self.tools}:{self.base_tools}",
            "FIXTURE_CALLS": str(self.calls),
            "FIXTURE_PARSER_VERSION": "4",
        }

    def tool(self, name, text):
        path = self.tools / name
        path.write_text(text)
        path.chmod(0o755)

    def run_script(self, mode, *arguments, **environment):
        # The script names system paths; this tree stands in for them.
        text = SCRIPT.read_text().replace("@MODE@", mode)
        for system in ("/usr/share/cagents/apparmor", "/etc/apparmor.d", "/sys/kernel/security/apparmor"):
            self.assertIn(system, text)
            text = text.replace(system, f"{self.root}{system}")
        script = self.root / mode
        script.write_text(text)
        script.chmod(0o755)
        result = subprocess.run([script, *arguments], env={**self.environment, **environment},
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def parser_calls(self):
        if not self.calls.exists():
            return []
        return [line.split()[0] for line in self.calls.read_text().splitlines()]

    def test_profile_grants_only_userns_to_the_debian_browser_host(self):
        text = PROFILE.read_text()
        self.assertIn("abi <abi/4.0>,\n", text)
        self.assertIn("include <tunables/global>\n", text)
        self.assertIn(
            "profile cagents-browser /usr/libexec/cagents/browser/cagents-browser flags=(unconfined) {\n",
            text,
        )
        self.assertIn("  userns,\n", text)
        self.assertIn("  include if exists <local/cagents-browser>\n", text)

    def test_apparmor_4_gets_the_profile_and_loads_it(self):
        # Even if /etc/apparmor.d does not exist yet, postinst creates it.
        self.profiles.rmdir()
        self.run_script("postinst", "configure", "")
        self.assertEqual(self.profile.read_bytes(), PROFILE.read_bytes())
        self.assertEqual(self.profile.stat().st_mode & 0o777, 0o644)
        self.assertEqual(self.parser_calls(), ["--skip-kernel-load", "--replace"])
        # An upgrade replaces it with the new package's.
        self.shipped.write_text(PROFILE.read_text() + "# newer\n")
        self.run_script("postinst", "configure", "0.2.15")
        self.assertTrue(self.profile.read_text().endswith("# newer\n"))

    def test_a_profile_that_cannot_load_now_waits_for_the_next_boot(self):
        result = self.run_script("postinst", "configure", "", FIXTURE_LOAD_FAILS="1")
        self.assertTrue(self.profile.exists())
        self.assertIn("loads at the next boot", result.stderr)
        self.calls.unlink()
        self.run_script("postinst", "configure", "", FIXTURE_CHROOT="1")
        self.assertEqual(self.parser_calls(), ["--skip-kernel-load"])
        self.calls.unlink()
        self.kernel.rmdir()
        self.run_script("postinst", "configure", "")
        self.assertEqual(self.parser_calls(), ["--skip-kernel-load"])

    def test_older_apparmor_or_none_gets_no_profile(self):
        self.run_script("postinst", "configure", "", FIXTURE_PARSER_VERSION="3")
        self.assertFalse(self.profile.exists())
        self.assertEqual(self.parser_calls(), ["--skip-kernel-load"])
        # AppArmor went back to 3: the profile it can no longer read goes,
        # and local additions stay.
        self.run_script("postinst", "configure", "")
        local = self.profiles / "local/cagents-browser"
        local.parent.mkdir()
        local.write_text("# mine\n")
        self.run_script("postinst", "configure", "", FIXTURE_PARSER_VERSION="3")
        self.assertFalse(self.profile.exists())
        self.assertTrue(local.exists())
        (self.tools / "apparmor_parser").unlink()
        self.run_script("postinst", "configure", "")
        self.assertFalse(self.profile.exists())

    def test_removal_unloads_and_removes_the_profile_and_upgrades_keep_it(self):
        self.run_script("postinst", "configure", "")
        self.calls.unlink()
        for argument in ("upgrade", "failed-upgrade", "abort-install"):
            self.run_script("postrm", argument, "0.2.16")
            self.assertTrue(self.profile.exists())
        self.assertEqual(self.parser_calls(), [])
        # dpkg removes the shipped copy before postrm, and local additions stay.
        local = self.profiles / "local/cagents-browser"
        local.parent.mkdir()
        local.write_text("# mine\n")
        self.shipped.unlink()
        self.run_script("postrm", "remove")
        self.assertFalse(self.profile.exists())
        self.assertTrue(local.exists())
        self.assertEqual(self.parser_calls(), ["--remove"])
        self.run_script("postrm", "purge")
        self.assertTrue(local.exists())
        # Removal still deletes the profile when unloading fails or cannot run.
        self.profile.write_bytes(PROFILE.read_bytes())
        self.calls.unlink()
        self.run_script("postrm", "remove", FIXTURE_REMOVE_FAILS="1")
        self.assertFalse(self.profile.exists())
        self.assertEqual(self.parser_calls(), ["--remove"])
        self.profile.write_bytes(PROFILE.read_bytes())
        self.calls.unlink()
        self.run_script("postrm", "remove", FIXTURE_CHROOT="1")
        self.assertFalse(self.profile.exists())
        self.assertEqual(self.parser_calls(), [])

    def test_other_maintainer_actions_change_nothing(self):
        for argument in ("abort-upgrade", "abort-remove", "triggered"):
            self.run_script("postinst", argument, "0.2.15")
        self.assertFalse(self.profile.exists())
        self.assertEqual(self.parser_calls(), [])


if __name__ == "__main__":
    unittest.main()
