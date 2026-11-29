#!/usr/bin/python3
"""Boot-scoped identity record contracts without a native launchd session."""

import json
from pathlib import Path
import runpy
import tempfile
import unittest


PROBE = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/qualify-hosted-identity.py"))
BOOT = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"


class CoalitionRecord(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="coalition-record-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)

    def test_recover_published_coalition_on_same_boot(self):
        coalition = 2**64 - 1
        PROBE["publish_coalition"](self.root, BOOT, coalition)
        self.assertEqual(PROBE["recover_coalition"](self.root, BOOT), coalition)
        self.assertFalse((self.root / "coalition.pending").exists())

    def test_refuse_record_from_another_boot(self):
        PROBE["publish_coalition"](self.root, BOOT, 42)
        with self.assertRaisesRegex(RuntimeError, "not from this boot"):
            PROBE["recover_coalition"](self.root, "ffffffff-bbbb-cccc-dddd-eeeeeeeeeeee")

    def test_pending_record_is_not_a_recovery_record(self):
        (self.root / "coalition.pending").write_text(json.dumps(dict(boot=BOOT, coalition=42)))
        with self.assertRaises(FileNotFoundError):
            PROBE["recover_coalition"](self.root, BOOT)

    def test_refuse_invalid_numeric_coalition(self):
        path = self.root / "coalition.json"
        for value in (0, -1, True, "42", 2**64, None):
            with self.subTest(value=value):
                path.write_text(json.dumps(dict(boot=BOOT, coalition=value)))
                with self.assertRaisesRegex(RuntimeError, "invalid resource coalition"):
                    PROBE["recover_coalition"](self.root, BOOT)


if __name__ == "__main__":
    unittest.main()
