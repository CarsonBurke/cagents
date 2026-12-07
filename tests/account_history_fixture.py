#!/usr/bin/python3
"""Offline contracts for the usage history seeder; no Rust build is used."""
import importlib.util
import json
import os
from pathlib import Path
import stat
import tempfile
import time
import unittest

SOURCE = Path(__file__).resolve().parent / "fixtures/account-history.py"
SPEC = importlib.util.spec_from_file_location("account_history_fixture", SOURCE)
FIXTURE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(FIXTURE)

# The bytes src/account/history/tests.rs pins for the same history, so the
# seeder writes what the app reads.
GOLDEN = ("010108636f6465783a2f6801046140780a02077072696d6172790002356801d08c0102e807c00cc4"
          "1301f0a802a40da40d000105097365636f6e6461727901065765656b6c790001e807e807845200")
GOLDEN_HISTORY = {"codex:/h": {"login": "a@x\n", "windows": {
    "secondary": {"kind": "Weekly", "label": "Weekly", "span_secs": None,
                  "points": [(1000, 1000, 10500, None)]},
    "primary": {"kind": "Session", "label": "5h", "span_secs": 18000,
                "points": [(1000, 1600, 2500, 19000), (1700, 1700, 0, -3)]},
}}}


def decode(data):
    """Enough of a postcard reader to check what the seeder wrote."""
    position = 0

    def varint():
        nonlocal position
        value = shift = 0
        while True:
            byte = data[position]
            position += 1
            value |= (byte & 0x7F) << shift
            shift += 7
            if not byte & 0x80:
                return value

    def text():
        nonlocal position
        length = varint()
        position += length
        return data[position - length:position].decode()

    def option(read):
        nonlocal position
        position += 1
        return read() if data[position - 1] else None

    def signed():
        value = varint()
        return (value >> 1) ^ -(value & 1)

    assert varint() == FIXTURE.VERSION
    history = {}
    for _ in range(varint()):
        key = text()
        login = option(text)
        windows = {}
        for _ in range(varint()):
            window_key = text()
            kind = FIXTURE.KINDS[varint()]
            label = text()
            span = option(varint)
            points = [(varint(), varint(), varint(), option(signed)) for _ in range(varint())]
            windows[window_key] = {"kind": kind, "label": label, "span_secs": span, "points": points}
        history[key] = {"login": login, "windows": windows}
    assert position == len(data)
    return history


class AccountHistoryFixture(unittest.TestCase):
    def test_the_format_matches_the_reader(self):
        data = FIXTURE.encode(GOLDEN_HISTORY)
        self.assertEqual(data.hex(), GOLDEN)
        self.assertEqual(decode(data), GOLDEN_HISTORY)

    def test_seeded_history_meets_each_cached_figure(self):
        with tempfile.TemporaryDirectory(prefix="account-history-", dir="/var/tmp") as root:
            root = Path(root)
            (root / ".cagents-fixture-root").touch()
            cache = root / "cache"
            cache.mkdir()
            now = int(time.time())
            identity = {"email": "First@Invalid", "organization": None, "plan": "max"}

            def window(key, kind, used, reset, span):
                return {"key": key, "kind": kind, "label": key, "used": used,
                        "resets_at": now + reset, "span_secs": span, "binding": False}
            (cache / "account-usage.json").write_text(json.dumps({"version": 1, "entries": {
                "claude:/a": {"identity": identity, "snapshot": {
                    "observed_at": now * 1000, "windows": [
                        window("five_hour", "Session", 0.37, 7200, 18000),
                        window("seven_day", "Weekly", 0.62, 2 * 86400, None)]}},
                "codex:/b": {"identity": None, "snapshot": {"observed_at": now * 1000,
                                                            "windows": []}},
            }}))
            counts = FIXTURE.seed(cache, days=10)
            self.assertEqual(list(counts), ["claude:/a"])
            path = cache / "account-usage-history.bin"
            self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)
            history = decode(path.read_bytes())
            account = history["claude:/a"]
            self.assertEqual(account["login"], "first@invalid\n")
            for key, used in (("five_hour", 3700), ("seven_day", 6200)):
                points = account["windows"][key]["points"]
                self.assertLessEqual(len(points), FIXTURE.MAX_POINTS)
                self.assertGreater(len(points), 20, key)
                self.assertEqual(points[-1][1], now)
                self.assertEqual(points[-1][2], used)
                self.assertGreaterEqual(points[0][0], now - 10 * 86400)
                for earlier, later in zip(points, points[1:]):
                    self.assertLess(earlier[1], later[0])
                    if earlier[3] == later[3]:
                        # Within one reset period, use only grows.
                        self.assertLessEqual(earlier[2], later[2])
                resets = {point[3] for point in points}
                self.assertGreater(len(resets), 1, f"{key} resets within ten days")
            # Nights go unobserved: some readings are more than 45 min apart.
            weekly = account["windows"]["seven_day"]["points"]
            self.assertTrue(any(later[0] - earlier[1] > 45 * 60
                                for earlier, later in zip(weekly, weekly[1:])))

    def test_a_cache_outside_a_fixture_root_is_refused(self):
        with tempfile.TemporaryDirectory(prefix="account-history-", dir="/var/tmp") as root:
            with self.assertRaises(SystemExit):
                FIXTURE.seed(Path(root))


if __name__ == "__main__":
    unittest.main()
