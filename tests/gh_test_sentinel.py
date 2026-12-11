#!/usr/bin/python3
"""Reading main's test sentinel issue: its format, discovery and remembered number; no network."""
import importlib.machinery
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]


def script(name, file):
    loader = importlib.machinery.SourceFileLoader(name, str(ROOT / "scripts" / file))
    loaded = importlib.util.module_from_spec(importlib.util.spec_from_loader(loader.name, loader))
    loader.exec_module(loaded)
    return loaded


reader = script("gh_test_sentinel", "gh-test-sentinel")
sentinel = script("main_build_sentinel", "main-build-sentinel")
SHA = "c" * 40


class ParseTests(unittest.TestCase):
    def test_reads_the_lanes_the_sentinel_writes(self):
        # The contract: whatever report_tests writes, this reads back.
        with tempfile.TemporaryDirectory() as directory, patch.object(sentinel, "github"):
            state = Path(directory)
            verdict = {"sha": SHA, "passed": False, "lanes": {
                "cli": {"status": 0, "seconds": 3}, "host": {"status": 101, "seconds": 679},
                "ui": {"status": 101, "seconds": 12}, "browser": {"status": 0, "seconds": 4}}}
            sentinel.report_tests(state, {"test_issue": 3839}, verdict)
            body = (state / "test-issue.md").read_text()
        snapshot = reader.issue(3839)({"number": 3839, "title": sentinel.TEST_TITLE, "state": "open",
                                       "body": body})
        self.assertEqual(snapshot, {"state": "open", "sha": SHA,
                                    "lanes": {"cli": 0, "host": 101, "ui": 101, "browser": 0},
                                    "red_lanes": ["host", "ui"]})

    def test_a_recovered_issue_lists_no_red_lanes(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(sentinel, "github", return_value=""):
            state = Path(directory)
            sentinel.report_tests(state, {"tests_failing": True, "test_issue": 3839},
                                  {"sha": SHA, "passed": True, "lanes": {}})
            body = (state / "test-issue.md").read_text()
        snapshot = reader.issue(3839)({"number": 3839, "title": sentinel.TEST_TITLE, "state": "closed",
                                       "body": body})
        self.assertEqual(snapshot, {"state": "closed", "sha": SHA, "lanes": {}, "red_lanes": []})

    def test_refuses_an_issue_that_is_not_the_sentinels(self):
        parse = reader.issue(3839)
        for body in [{"number": 3839, "title": "Something else"},
                     {"number": 12, "title": sentinel.TEST_TITLE}]:
            with self.subTest(body=body), self.assertRaisesRegex(ValueError, "no longer the test sentinel"):
                parse(body)

    def test_discovery_takes_the_newest_issue_with_exactly_the_title(self):
        items = [{"number": 10, "title": sentinel.TEST_TITLE},
                 {"number": 99, "title": sentinel.TEST_TITLE + " (old)"},
                 {"number": 3839, "title": sentinel.TEST_TITLE}]
        self.assertEqual(reader.found({"items": items}), {"number": 3839})
        self.assertEqual(reader.found({"items": []}), {"number": None})


class ReadTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.reads, self.answers = [], {}
        for name, value in [("status_root", lambda: self.root), ("credentials", lambda: "fixture"),
                            ("shared_read", self.shared_read)]:
            patcher = patch.object(reader.status, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def shared_read(self, kind, host, parts, endpoint, parse):
        self.reads.append(endpoint)
        answer = self.answers[kind]
        if "error" in answer:
            return {"snapshot": None, "fetched_at": None, "error": answer["error"], "next_attempt": 60}
        return {"snapshot": parse(answer["body"]), "fetched_at": 5, "error": None, "next_attempt": 125}

    def test_finds_the_issue_once_and_then_reads_only_it(self):
        self.answers = {
            "test-sentinel-search-v1": {"body": {"items": [{"number": 3839, "title": sentinel.TEST_TITLE}]}},
            "test-sentinel-v1": {"body": {"number": 3839, "title": sentinel.TEST_TITLE, "state": "closed",
                                          "body": ""}}}
        first = reader.read("O", "R", "github.com")
        second = reader.read("O", "R", "github.com")
        self.assertEqual(first["issue"], 3839)
        self.assertEqual(second["snapshot"]["state"], "closed")
        self.assertEqual(len([read for read in self.reads if read.startswith("search/")]), 1)
        self.assertIn("repo%3AO/R", self.reads[0])
        self.assertEqual(self.reads[1:], ["repos/O/R/issues/3839"] * 2)
        # Each use keeps the remembered number from looking idle to retention.
        [record] = self.root.iterdir()
        os.utime(record, (0, 0))
        reader.read("O", "R", "github.com")
        self.assertGreater(record.stat().st_mtime, 0)

    def test_a_repository_without_the_issue_reports_none(self):
        self.answers = {"test-sentinel-search-v1": {"body": {"items": []}}}
        self.assertEqual(reader.read("o", "r", "github.com"),
                         {"issue": None, "snapshot": None, "fetched_at": 5, "error": None, "retry_at": 125})

    def test_a_missing_issue_is_searched_for_again(self):
        self.answers = {
            "test-sentinel-search-v1": {"body": {"items": [{"number": 3839, "title": sentinel.TEST_TITLE}]}},
            "test-sentinel-v1": {"error": "gh: Not Found (HTTP 404)"}}
        self.assertEqual(reader.read("o", "r", "github.com")["error"], "gh: Not Found (HTTP 404)")
        reader.read("o", "r", "github.com")
        self.assertEqual(len([read for read in self.reads if read.startswith("search/")]), 2)
        self.assertEqual([path.name for path in self.root.iterdir()], [])

    def test_prints_one_json_report(self):
        self.answers = {"test-sentinel-search-v1": {"body": {"items": []}}}
        with patch("builtins.print") as printed:
            self.assertEqual(reader.main(["-R", "o/r"]), 0)
        self.assertIsNone(json.loads(printed.call_args.args[0])["issue"])


if __name__ == "__main__":
    unittest.main()
