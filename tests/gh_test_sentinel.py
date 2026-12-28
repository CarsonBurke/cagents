#!/usr/bin/python3
"""Reading main's test sentinel issue: its format, discovery and remembered number; no network."""
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader


def script(name, file):
    return script_loader.load_repo_script(ROOT, f"scripts/{file}", name=name)


reader = script("gh_test_sentinel", "gh-test-sentinel")
sentinel = script("main_build_sentinel", "main-build-sentinel")
SHA = "c" * 40
LIKELY = "```text\nLikely (changed a file or test named below):\n  abcdef1 feat: a change\n  and 2 more\n```\n"


class ParseTests(unittest.TestCase):
    def test_reads_the_lanes_the_sentinel_writes(self):
        # The contract: whatever report_tests writes, this reads back.
        with tempfile.TemporaryDirectory() as directory, patch.object(sentinel, "github"):
            state = Path(directory)
            verdict = {"sha": SHA, "passed": False, "lanes": {
                "cli": {"status": 0, "seconds": 3}, "host": {"status": 101, "seconds": 679},
                "ui": {"status": 101, "seconds": 12}, "browser": {"status": 0, "seconds": 4}}}
            sentinel.report_tests(state, {"test_issue": 3839}, verdict, LIKELY)
            body = (state / "test-issue.md").read_text()
        snapshot = reader.issue(3839)({"number": 3839, "title": sentinel.TEST_TITLE, "state": "open",
                                       "body": body})
        self.assertEqual(snapshot, {"state": "open", "sha": SHA,
                                    "lanes": {"cli": 0, "host": 101, "ui": 101, "browser": 0},
                                    "red_lanes": ["host", "ui"], "failed_at": {}, "unbuilt": [], "likely": ["abcdef1"]})

    def test_a_recovered_issue_lists_no_red_lanes(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(sentinel, "github", return_value={}):
            state = Path(directory)
            sentinel.report_tests(state, {"tests_failing": True, "test_issue": 3839},
                                  {"sha": SHA, "passed": True, "lanes": {}})
            body = (state / "test-issue.md").read_text()
        snapshot = reader.issue(3839)({"number": 3839, "title": sentinel.TEST_TITLE, "state": "closed",
                                       "body": body})
        self.assertEqual(snapshot, {"state": "closed", "sha": SHA, "lanes": {}, "red_lanes": [], "failed_at": {},
                                    "unbuilt": [], "likely": []})

    def test_refuses_an_issue_that_is_not_the_sentinels(self):
        parse = reader.issue(3839)
        for body in [{"number": 3839, "title": "Something else"},
                     {"number": 12, "title": sentinel.TEST_TITLE}]:
            with self.subTest(body=body), self.assertRaisesRegex(ValueError, "no longer the test sentinel"):
                parse(body)

    def test_discovery_takes_the_newest_issue_with_exactly_the_title(self):
        items = [{"number": 10, "title": sentinel.TEST_TITLE, "author_association": "OWNER"},
                 {"number": 4000, "title": sentinel.TEST_TITLE, "author_association": "NONE"},
                 {"number": 99, "author_association": "OWNER", "title": sentinel.TEST_TITLE + " (old)"},
                 {"number": 3839, "title": sentinel.TEST_TITLE, "author_association": "OWNER"}]
        self.assertEqual(reader.found()({"items": items}), {"number": 3839})
        self.assertEqual(reader.found()({"items": []}), {"number": None})

    def test_reads_the_lanes_of_githubs_failed_run(self):
        # The contract again, with what report_github_runs writes. The commit
        # subjects in its code block can read like a lane.
        run = {"opening": f"GitHub's [Rust run 9](https://github.example/9) of main failed at `{SHA}`.",
               "detail": "Run 9\n\nRust host: failed in Test\n\nCommits:\n- cli: failed\n- ui: exit 1 in 3 s",
               "sha": SHA, "lanes": ["host"], "failed_at": {"host": SHA}, "recovery": f"GitHub's Rust run 10 passed at `{SHA}`."}
        # A lane this run has yet to judge comes with the commit it failed at, where that is known.
        earlier = run | {"lanes": ["cli", "host", "ui"], "failed_at": {"cli": "d" * 40, "host": SHA, "ui": None}}
        # One that only warns is listed and not red, alone or beside another; one whose tests did not compile says so.
        warned = run | {"lanes": [], "failed_at": {}, "warned": ["host"]}
        unbuilt = earlier | {"unbuilt": ["cli", "host"], "warned": ["editor"]}
        for said, red, failed_at in ((run, {"host": 1}, {}), (run | {"detail": None}, {}, {}), (warned, {}, {}),
                                     (earlier, {"cli": 1, "host": 1, "ui": 1}, {"cli": "d" * 40}),
                                     (unbuilt, {"cli": 1, "host": 1, "ui": 1}, {"cli": "d" * 40})):
            with self.subTest(said=said), tempfile.TemporaryDirectory() as directory:
                (Path(directory) / f"github-run-{Path(sentinel.github_runs.RUST).stem}.json").write_text(
                    json.dumps({"error": "Run 8", "reported": False, "github_repository": "o/r", "issue": 9098}
                               if said["detail"] else {"error": run["detail"], "reported": True, "github_repository": "o/r", "issue": 9098}))
                with patch.object(sentinel.github_runs, "read", return_value={sentinel.github_runs.RUST: said}), \
                        patch.object(sentinel, "github", return_value={}) as sent:
                    sentinel.report_github_runs(Path(directory), Path(directory), "o/r")
                [body] = [call.kwargs["body"] for call in sent.call_args_list if call.args[2:] == ("PATCH", "issues/9098") and "body" in call.kwargs]
                snapshot = reader.issue(9098, reader.GITHUB_TITLE)(
                    {"number": 9098, "title": reader.GITHUB_TITLE, "state": "open", "body": body})
                self.assertEqual(snapshot, {"state": "open", "sha": SHA, "lanes": red, "red_lanes": sorted(red), "failed_at": failed_at,
                                            "unbuilt": said.get("unbuilt", []), "likely": []})
                for lane in said.get("warned", []):
                    self.assertIn(f"\n- {lane}: warnings only\n", body)


    def read_body(self, body):
        return reader.issue(9098, reader.GITHUB_TITLE)({"number": 9098, "title": reader.GITHUB_TITLE, "state": "open", "body": body})

    def test_an_issue_edited_by_hand_lists_the_same_lanes(self):
        body = (f"GitHub's run of main failed at `{SHA}`.\n\n- cli: failed\n  at `{'d' * 40}`; no finished run has judged it since\n"
                f"  its tests did not compile\n- host: failed\n\n{LIKELY}")
        as_written = self.read_body(body)
        self.assertEqual((as_written["red_lanes"], as_written["unbuilt"], as_written["likely"]), (["cli", "host"], ["cli"], ["abcdef1"]))
        self.assertEqual(self.read_body(body.replace("\n", " \r\n")), as_written)

    def test_reads_the_likely_commits_each_way_they_were_written(self):
        # One a line, as an older issue has them; two runs in one issue; and one a test's output quotes.
        body = ("```text\nRun 9\n\nLikely: abcdef1 feat: one\nLikely: abcdef2 feat: two\n\nCommits since 1234567, which passed:\n"
                "  abcdef3 feat: three\n\nRust host: failed\n  Likely: abcdef4 quoted\n\nRun 8\n\n"
                "Likely (changed a file or test named below):\n  abcdef2 feat: two\n  abcdef5 feat: five\n\n  abcdef6 later\n```")
        self.assertEqual(self.read_body(body)["likely"], ["abcdef1", "abcdef2", "abcdef5"])
        self.assertEqual(self.read_body("- host: failed\n")["likely"], [])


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
            "test-sentinel-search-v1": {"body": {"items": [{"number": 3839, "title": sentinel.TEST_TITLE, "author_association": "OWNER"}]}},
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
            "test-sentinel-search-v1": {"body": {"items": [{"number": 3839, "title": sentinel.TEST_TITLE, "author_association": "OWNER"}]}},
            "test-sentinel-v1": {"error": "gh: Not Found (HTTP 404)"}}
        self.assertEqual(reader.read("o", "r", "github.com")["error"], "gh: Not Found (HTTP 404)")
        reader.read("o", "r", "github.com")
        self.assertEqual(len([read for read in self.reads if read.startswith("search/")]), 2)
        self.assertEqual([path.name for path in self.root.iterdir()], [])

    def test_prints_one_json_report(self):
        self.answers = {
            "test-sentinel-search-v1": {"body": {"items": []}},
            "github-rust-sentinel-search-v1": {"body": {"items": [{"number": 9098, "title": reader.GITHUB_TITLE, "author_association": "OWNER"}]}},
            "github-rust-sentinel-v1": {"body": {"number": 9098, "title": reader.GITHUB_TITLE, "state": "open",
                                                 "body": "- host: failed\n"}},
            "github-compile-sentinel-search-v1": {"body": {"items": [{"number": 9099, "title": reader.COMPILE_TITLE, "author_association": "OWNER"}]}},
            "github-compile-sentinel-v1": {"body": {"number": 9099, "title": reader.COMPILE_TITLE, "state": "open",
                                                    "body": "- ui: failed\n"}}}
        with patch("builtins.print") as printed:
            self.assertEqual(reader.main(["-R", "o/r"]), 0)
        report = json.loads(printed.call_args.args[0])
        self.assertIsNone(report["issue"])
        self.assertEqual((report["github"]["issue"], report["github"]["snapshot"]["red_lanes"]), (9098, ["host"]))
        self.assertEqual((report["github_compile"]["issue"], report["github_compile"]["snapshot"]["red_lanes"]), (9099, ["ui"]))

    def test_reads_only_the_script_suites_issue_when_asked_for_it(self):
        self.answers = {
            "github-scripts-sentinel-search-v1": {"body": {"items": [
                {"number": 9099, "title": "Main GitHub sentinel: Script contracts failed", "author_association": "OWNER"}]}},
            "github-scripts-sentinel-v1": {"body": {"number": 9099, "title": reader.SCRIPTS_TITLE, "state": "open",
                                                    "body": f"GitHub's run of main failed at `{'a' * 40}`.\n\nLikely: {'b' * 12} x"}}}
        with patch("builtins.print") as printed:
            self.assertEqual(reader.main(["-R", "o/r", "--script-contracts"]), 0)
        report = json.loads(printed.call_args.args[0])
        self.assertEqual((report["issue"], report["snapshot"]["sha"], report["snapshot"]["likely"]), (9099, "a" * 40, ["b" * 12]))


if __name__ == "__main__":
    unittest.main()
