#!/usr/bin/python3
"""Contracts of tests/fixtures/conversation-work.py, run in a stand-in fixture.

The daemon's reading of its frames is checked in Rust, beside the transcript
reader: host::work::transcript::tests.
"""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
HELPER = ROOT / "tests" / "fixtures" / "conversation-work.py"
FORGE = ROOT / "tests" / "fixtures" / "fixture-gh.sh"
REVIEW_QUERY = ROOT / "crates" / "cagents-repository" / "src" / "github" / "review_refresh.rs"
BASE_QUERY = REVIEW_QUERY.with_name("base_checks.rs")
STATUS_QUERY = REVIEW_QUERY.with_name("issue_status.rs")
COMMAND_CONTEXT = REVIEW_QUERY.with_name("command_context.rs")
QUIET_GIT = {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}


class ConversationWork(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="conversation-work-", dir="/var/tmp")
        self.fixture = Path(self.directory.name).resolve() / "fixture"
        for name in ("bin", "home/.claude", "home/.config", "project"):
            (self.fixture / name).mkdir(parents=True)
        (self.fixture / ".cagents-fixture-root").touch()
        shutil.copy(FORGE, self.fixture / "bin" / "gh")
        shutil.copytree(FORGE.parent / "lib", self.fixture / "bin" / "lib")
        project = self.fixture / "project"
        # As native-evidence makes it: one empty commit on main.
        self.git(project, "init", "--quiet", "--initial-branch=main")
        self.git(project, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "commit", "--quiet", "--allow-empty", "--message", "Fixture project")

    def tearDown(self):
        self.directory.cleanup()

    def git(self, directory, *arguments):
        return subprocess.run(["git", "-C", str(directory), *arguments], check=True, text=True,
                              stdout=subprocess.PIPE, env={**os.environ, **QUIET_GIT}).stdout.strip()

    def environment(self, **extra):
        return {"PATH": f"{self.fixture / 'bin'}:/usr/bin:/bin", "HOME": str(self.fixture / "home"),
                "CAGENTS_EVIDENCE_FIXTURE": str(self.fixture),
                "CLAUDE_CONFIG_DIR": str(self.fixture / "home/.claude"), **extra}

    def helper(self, environment=None, check=True, arguments=()):
        return subprocess.run(["/usr/bin/python3", "-I", str(HELPER), *arguments], text=True,
                              capture_output=True, check=check,
                              env=self.environment() if environment is None else environment)

    def gh(self, *arguments):
        return json.loads(subprocess.run(["gh", *arguments], cwd=self.fixture / "project", check=True,
                                         text=True, capture_output=True, env=self.environment()).stdout)

    def test_it_refuses_outside_a_native_evidence_fixture(self):
        missing = self.helper({"PATH": "/usr/bin:/bin", "HOME": str(self.fixture / "home")}, check=False)
        self.assertEqual(missing.returncode, 2)
        self.assertIn("run it in a native-evidence fixture", missing.stderr)
        # Another HOME would put the provider files outside the fixture.
        elsewhere = self.helper(self.environment(HOME=self.directory.name), check=False)
        self.assertNotEqual(elsewhere.returncode, 0)
        self.assertIn(f"fixture-home: refusing HOME={Path(self.directory.name).resolve()}", elsewhere.stderr)
        self.assertFalse((self.fixture / "home" / ".claude" / "fixture-frames.jsonl").exists())

    def test_a_survey_names_pull_requests_on_both_sides_of_the_window_s_listing(self):
        self.helper(arguments=("--survey",))
        frames = [json.loads(line) for line in
                  (self.fixture / "home/.claude/fixture-frames.jsonl").read_text().splitlines()]
        self.assertEqual(frames[-1], {"_end": True})
        text = frames[0]["message"]["content"][0]["text"]
        named = {int(number) for number in re.findall(r"#(\d+)", text)}
        listed = [row["number"] for row in self.gh("pr", "list", "--state", "all", "--limit", "100",
                                                 "--json", "number")]
        self.assertLessEqual(named, set(listed))
        # The window lists the fifty newest.
        newest = set(listed[:50])
        self.assertEqual(len(named), 20)
        self.assertTrue(named & newest and named - newest)

    def test_it_refuses_a_project_it_cannot_prepare(self):
        project = self.fixture / "project"
        (project / "notes.txt").write_text("someone's work\n")
        dirty = self.helper(check=False)
        self.assertEqual(dirty.returncode, 2)
        self.assertIn("has uncommitted changes", dirty.stderr)
        (project / "notes.txt").unlink()
        # A worktree without the rest, as an interrupted run leaves it.
        self.git(project, "worktree", "add", "--quiet", "-b", "fix/cache-key", str(project / ".worktrees/cache-key"))
        half = self.helper(check=False)
        self.assertEqual(half.returncode, 2)
        self.assertIn("half made", half.stderr)
        self.assertFalse((self.fixture / "home" / ".claude" / "fixture-frames.jsonl").exists())

    def test_the_project_gets_five_worktrees_the_forge_knows(self):
        self.helper()
        project = self.fixture / "project"
        listed = self.git(project, "worktree", "list", "--porcelain")
        for name, branch in (("cache-key", "fix/cache-key"), ("retry-budget", "feat/retry-budget"),
                             ("locale-notes", "docs/locale-notes"), ("cache-metrics", "feat/cache-metrics"),
                             ("page-rework", "pr-47-rework")):
            self.assertRegex(listed, f"(?m)^worktree {re.escape(str(project / '.worktrees' / name))}\n"
                                     f"HEAD [0-9a-f]+\nbranch refs/heads/{re.escape(branch)}$")
        # The main checkout stays clean; the edited worktrees hold uncommitted work.
        self.assertEqual(self.git(project, "status", "--porcelain"), "")
        self.assertEqual(self.git(project / ".worktrees/cache-key", "status", "--porcelain"), "M src/cache.rs")
        self.assertEqual(self.git(project / ".worktrees/locale-notes", "status", "--porcelain"),
                         "M docs/locales.md")
        self.assertEqual(self.git(project / ".worktrees/retry-budget", "status", "--porcelain"), "")
        self.assertEqual(self.git(project / ".worktrees/cache-metrics", "status", "--porcelain"), "")
        self.assertEqual(self.git(project / ".worktrees/page-rework", "status", "--porcelain"), "")
        self.assertEqual(self.git(project, "rev-parse", "--abbrev-ref", "fix/cache-key@{upstream}"),
                         "origin/fix/cache-key")

        # The forge's own validation accepts the seeds, and each lookup answers.
        self.assertEqual(self.gh("repo", "view", "--json", "nameWithOwner,url")["nameWithOwner"],
                         "octo-org/fixture-app")
        listed = self.gh("pr", "list", "--state", "all", "--json", "number,state,headRefName,headRefOid,mergedAt")
        self.assertEqual([(row["number"], row["state"]) for row in listed],
                         [(41, "OPEN"), (38, "OPEN"), (44, "MERGED"), (35, "MERGED"), (29, "CLOSED"),
                          (12, "MERGED"), (47, "OPEN")])
        heads = {row["number"]: row["headRefOid"] for row in listed}
        self.assertEqual(heads[41], self.git(project, "rev-parse", "fix/cache-key"))
        self.assertEqual(heads[38], self.git(project, "rev-parse", "feat/retry-budget"))
        # The rework holds #47's head and one commit of its own not pushed to it.
        self.assertEqual(heads[47], self.git(project, "rev-parse", "pr-47-rework~1"))
        self.assertEqual(heads[47], self.git(project, "rev-parse", "origin/octo/numbered-pages"))
        # #44 merged after its worktree's commit, at a head GitHub moved past it.
        metrics = self.git(project, "rev-parse", "feat/cache-metrics")
        self.assertNotEqual(heads[44], metrics)
        merged_at = next(row["mergedAt"] for row in listed if row["number"] == 44)
        self.assertLess(self.git(project, "log", "-1", "--format=%cI", metrics).replace("+00:00", "Z"), merged_at)
        checks = self.gh("pr", "view", "41", "--json", "statusCheckRollup")["statusCheckRollup"]
        self.assertEqual(sorted((check["name"], check["status"], check["conclusion"]) for check in checks),
                         [("build", "COMPLETED", "SUCCESS"), ("lint", "COMPLETED", "FAILURE"),
                          ("test", "IN_PROGRESS", "")])
        # The Work board lists only the viewer's own.
        authored = self.gh("pr", "list", "--state", "all", "--author", "@me", "--json", "number")
        self.assertEqual([row["number"] for row in authored], [41, 38, 44, 35])

    def fetched(self, project, number):
        """The head Git gets for a pull request, fetched as a review does."""
        reference = f"refs/cagents/pull/{number}/head"
        self.git(project, "fetch", "--quiet", "--refmap=", "origin", f"+refs/pull/{number}/head:{reference}")
        return self.git(project, "rev-parse", reference)

    def has(self, project, oid):
        return subprocess.run(["git", "-C", str(project), "cat-file", "-e", oid], capture_output=True,
                              env={**os.environ, **QUIET_GIT}).returncode == 0

    def review(self, number):
        """What the forge answers the app's own query for a review."""
        query = re.search(r'let query = "([^"]+)";', REVIEW_QUERY.read_text())[1]
        answer = subprocess.run(["gh", "api", "graphql", "-f", f"query={query}", "-f", "owner=octo-org",
                                 "-f", "name=fixture-app", "-F", f"number={number}"],
                                text=True, capture_output=True, env=self.environment())
        return answer.returncode, json.loads(answer.stdout)["data"]["repository"]["pullRequest"]

    def test_the_open_and_merged_pull_requests_can_be_reviewed(self):
        self.helper()
        project = self.fixture / "project"
        listed = {row["number"]: row for row in self.gh(
            "pr", "list", "--state", "all", "--json", "number,state,body,changedFiles,additions,deletions")}
        served = self.git(project, "ls-remote", "origin", "refs/heads/main").split()[0]
        self.assertFalse(self.has(project, served), "main has moved on since the project fetched it")
        for number, moved in ((41, False), (38, True), (44, True), (35, True), (47, True)):
            with self.subTest(number=number):
                row = listed[number]
                status, review = self.review(number)
                self.assertEqual(status, 0)
                base, head = review["baseRefOid"], review["headRefOid"]
                self.assertEqual(self.has(project, head), row["state"] == "OPEN")
                # The commits the forge names are the ones Git fetches, the
                # base by its own ID since its branch may be past it.
                self.assertEqual(self.fetched(project, number), head)
                self.git(project, "fetch", "--quiet", "origin", base)
                self.assertEqual(base != served, moved)
                # The files it lists are the ones the head changes.
                files = [(node["path"], node["additions"], node["deletions"]) for node in review["files"]["nodes"]]
                counted = [line.split("\t") for line in
                           self.git(project, "diff", "--no-renames", "--numstat", f"{base}...{head}").splitlines()]
                self.assertTrue(files)
                self.assertEqual(files, [(path, int(added), int(removed)) for added, removed, path in counted])
                self.assertEqual((row["changedFiles"], row["additions"], row["deletions"]),
                                 (len(files), sum(file[1] for file in files), sum(file[2] for file in files)))
                self.assertTrue(row["body"])
        # #44 merged with its worktree's commit in it, and main taken in.
        self.git(project, "merge-base", "--is-ancestor", "feat/cache-metrics", "refs/cagents/pull/44/head")
        # The forge keeps nothing of the mentioned ones but their listing.
        for number in (29, 12):
            self.assertEqual(self.review(number), (1, None))

    def test_the_base_branch_has_the_checks_the_scene_gives_it(self):
        self.helper()
        source = BASE_QUERY.read_text()
        query = re.search(r'"(query CagentsBaseChecks\([^"]*)"', source)[1]

        def commits():
            answer = self.gh("api", "graphql", "-f", "query=" + query, "-f", "owner=octo-org",
                             "-f", "name=lantern", "-F", "number=41", "-f", "base=refs/heads/main",
                             "-F", "commits=20")
            repository = answer["data"]["repository"]
            self.assertEqual(repository["pullRequest"], {"commits": {"nodes": []}})
            return repository["ref"]["target"]["history"]["nodes"]

        self.assertEqual(commits(), [{"statusCheckRollup": None}])
        (self.fixture / "home/.config/fixture-forge-base-checks.json").write_text(json.dumps([{
            "__typename": "CheckRun", "name": "lint", "status": "COMPLETED",
            "conclusion": "FAILURE", "workflowName": "CI"}]))
        [commit] = commits()
        contexts = commit["statusCheckRollup"]["contexts"]
        self.assertEqual(contexts["totalCount"], 1)
        self.assertEqual(contexts["nodes"], [{
            "__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE",
            "checkSuite": {"workflowRun": {"workflow": {"name": "CI"}}}}])

    def test_a_saved_command_reads_the_pull_request_or_issue_it_runs_on(self):
        config = self.fixture / "home/.config"
        (config / "fixture-forge").touch()
        repository = "https://github.com/octo-org/atlas"

        def pull_request(number, owner):
            return {"number": number, "url": f"{repository}/pull/{number}", "title": f"Change {number}",
                    "body": "Why", "state": "OPEN", "headRefName": f"feat/{number}", "baseRefName": "main",
                    "updatedAt": "2026-11-01T00:00:00Z", "headRepositoryOwner": {"login": owner},
                    "headRepository": {"name": "atlas"}}

        (config / "fixture-forge-prs.json").write_text(json.dumps([
            pull_request(7, "octo-org"), pull_request(8, "someone-else")]))
        (config / "fixture-forge-issues.json").write_text(json.dumps([
            {"number": 9, "url": f"{repository}/issues/9", "title": "Bug", "state": "OPEN",
             "updatedAt": "2026-11-01T00:00:00Z"}]))
        # The app's own projection, with Rust's line continuations joined.
        [projection] = re.findall(r'"(\{number, url: \.html_url.*?\)\})"', COMMAND_CONTEXT.read_text(), re.S)
        projection = re.sub(r"\\\n\s*", "", projection)

        def read(resource):
            return self.gh("api", "--hostname", "github.com", "--method", "GET",
                           f"repos/octo-org/atlas/{resource}", "--jq", projection)

        self.assertEqual(read("pulls/7"), {
            "number": 7, "url": f"{repository}/pull/7", "title": "Change 7", "body": "Why",
            "branch": "feat/7", "own_branch": True})
        self.assertFalse(read("pulls/8")["own_branch"])
        self.assertEqual(read("issues/9"), {
            "number": 9, "url": f"{repository}/issues/9", "title": "Bug", "body": None,
            "branch": None, "own_branch": False})
        # GitHub's issues endpoint answers for pull requests as well.
        self.assertEqual(read("issues/7")["url"], f"{repository}/pull/7")
        for missing in ("pulls/9", "pulls/10", "issues/10", "pulls/7/files"):
            with self.assertRaises(subprocess.CalledProcessError) as refused:
                read(missing)
            self.assertIn("gh: Not Found (HTTP 404)", refused.exception.stderr)

    def test_an_issue_says_what_closed_it_and_what_would(self):
        config = self.fixture / "home" / ".config"
        (config / "fixture-forge").touch()
        repository = "https://github.com/octo-org/fixture-app"

        def pull(number, state, body, base="main"):
            return {"id": f"PR_{number}", "number": number, "url": f"{repository}/pull/{number}",
                    "title": f"Change {number}", "state": state, "body": body, "headRefName": f"topic-{number}",
                    "headRefOid": "a" * 40, "baseRefName": base, "updatedAt": "2026-11-01T00:00:00Z",
                    "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "fixture-app"}}

        def issue(number, state, **extra):
            return {"number": number, "url": f"{repository}/issues/{number}", "title": f"Bug {number}",
                    "state": state, "updatedAt": "2026-11-01T00:00:00Z", **extra}

        (config / "fixture-forge-prs.json").write_text(json.dumps([
            pull(1, "OPEN", "Closes #10, fixes: #11. Prefixes #12; see #13."),
            pull(2, "OPEN", "Closes #10", base="release"),
            pull(3, "CLOSED", "Closes #10")]))
        (config / "fixture-forge-issues.json").write_text(json.dumps([
            issue(10, "OPEN"), issue(11, "OPEN"), issue(12, "OPEN"), issue(13, "CLOSED"),
            issue(14, "CLOSED", fixtureClosedBy="b" * 40), issue(15, "CLOSED", fixtureClosedBy=3)]))
        source = STATUS_QUERY.read_text()
        operation = re.search(r'"(query CagentsIssueStatus\()', source)[1]

        def standing(*numbers):
            answer = subprocess.run(
                ["gh", "api", "graphql", "-f", f"query={operation}", "-f", "owner=octo-org", "-f", "name=fixture-app",
                 *(part for number in numbers for part in ("-F", f"p{number}={number}"))],
                text=True, capture_output=True, env=self.environment())
            self.assertTrue(answer.stdout, answer.stderr)
            body = json.loads(answer.stdout)
            self.assertEqual(answer.returncode, 1 if "errors" in body else 0, answer.stderr)
            return body

        def closer(node):
            [event] = node["timelineItems"]["nodes"]
            self.assertEqual(event["__typename"], "ClosedEvent")
            return event["closer"]

        def would_close(node):
            return [found["number"] for found in node["closedByPullRequestsReferences"]["nodes"]]

        body = standing(1, 10, 11, 12, 13, 14, 15, 99)
        self.assertEqual([error["path"] for error in body["errors"]], [["repository", "p99"]])
        found = body["data"]["repository"]
        self.assertEqual((found["p1"]["__typename"], found["p1"]["state"], found["p99"]), ("PullRequest", "OPEN", None))
        self.assertEqual([would_close(found[f"p{number}"]) for number in (10, 11, 12)], [[1], [1], []])
        self.assertEqual((found["p1"]["baseRefName"], found["p1"]["repository"]["defaultBranchRef"]),
                         ("main", {"name": "main"}))
        self.assertEqual(found["p10"]["timelineItems"]["nodes"], [])
        self.assertIsNone(closer(found["p13"]))
        self.assertEqual(closer(found["p14"])["oid"], "b" * 40)
        self.assertEqual(closer(found["p15"])["state"], "CLOSED")

        mutation = ("mutation($pr:ID!,$head:GitObjectID!,$method:PullRequestMergeMethod!)"
                    "{mergePullRequest(input:{})}")
        self.gh("api", "graphql", "-f", f"query={mutation}", "-f", "pr=PR_1", "-f", "head=" + "a" * 40,
                "-f", "method=SQUASH")
        found = standing(10, 11, 12)["data"]["repository"]
        for name in ("p10", "p11"):
            self.assertEqual((found[name]["state"], closer(found[name])["number"], closer(found[name])["state"]),
                             ("CLOSED", 1, "MERGED"))
        self.assertEqual(found["p12"]["state"], "OPEN")

    def test_spent_graphql_quota_preserves_rest_and_expires(self):
        self.helper()
        marker = self.fixture / "home" / ".config" / "fixture-forge-graphql-reset"
        reset = int(time.time()) + 3600
        marker.write_text(f"{reset}\n")
        for arguments, output in (
            (("api", "--include", "graphql", "-f", "query=query Test { viewer { login } }"), "stdout"),
            (("pr", "view", "41", "-R", "octo-org/fixture-app", "--json", "number"), "stderr"),
            (("repo", "view", "octo-org/fixture-app", "--json", "nameWithOwner,url"), "stderr"),
        ):
            with self.subTest(arguments=arguments):
                refused = subprocess.run(["gh", *arguments], text=True, capture_output=True,
                                         env=self.environment())
                self.assertEqual(refused.returncode, 1)
                self.assertIn("GraphQL: API rate limit already exceeded", refused.stderr)
                headers = getattr(refused, output)
                self.assertIn("X-Ratelimit-Remaining: 0", headers)
                self.assertIn("X-Ratelimit-Resource: graphql", headers)
                self.assertIn(f"X-Ratelimit-Reset: {reset}", headers)
        self.assertEqual(self.gh("api", "repos/octo-org/fixture-app/releases"), [])
        marker.write_text("1\n")
        self.assertEqual(self.gh("pr", "view", "41", "--json", "number"), {"number": 41})

    def test_a_failing_listing_leaves_other_reads_answering(self):
        self.helper()
        marker = self.fixture / "home" / ".config" / "fixture-forge-listing-error"
        listing = ("gh", "api", "--include", "graphql", "-f", "query=query Test { viewer { login } }",
                   "-f", "open=repo:octo-org/fixture-app author:@me is:open",
                   "-f", "all=repo:octo-org/fixture-app author:@me")
        def read():
            return subprocess.run(listing, text=True, capture_output=True, env=self.environment())
        self.assertEqual(read().returncode, 0)
        marker.write_text("gh: HTTP 502\n")
        failed = read()
        self.assertEqual((failed.returncode, failed.stdout, failed.stderr), (1, "", "gh: HTTP 502\n"))
        self.assertEqual(self.gh("pr", "view", "41", "-R", "octo-org/fixture-app", "--json", "number"),
                         {"number": 41})
        marker.unlink()
        self.assertEqual(read().returncode, 0)

    def test_the_frames_name_this_fixture_s_paths_and_commits(self):
        self.helper()
        project = self.fixture / "project"
        text = (self.fixture / "home" / ".claude" / "fixture-frames.jsonl").read_text()
        frames = [json.loads(line) for line in text.splitlines()]
        self.assertNotIn("@PROJECT@", text)
        self.assertNotIn("@RETRY_", text)
        self.assertNotIn("@METRICS_", text)
        self.assertNotIn("@PAGES_", text)
        self.assertEqual(frames[-1], {"_end": True})
        self.assertEqual(frames[-2]["type"], "result")
        calls = [block for frame in frames if frame.get("type") == "assistant"
                 for block in frame["message"]["content"] if block["type"] == "tool_use"]
        results = {block["tool_use_id"] for frame in frames if frame.get("type") == "user"
                   for block in frame["message"]["content"]}
        self.assertEqual({call["id"] for call in calls}, results, "every call has its result")
        for call in calls:
            if call["name"] == "Edit":
                path = Path(call["input"]["file_path"])
                self.assertTrue(path.is_relative_to(project / ".worktrees"), path)
                # The edit is what the worktree holds now.
                self.assertIn(call["input"]["new_string"], path.read_text())
        retry = (self.git(project, "rev-parse", "--short=7", "feat/retry-budget~1"),
                 self.git(project, "rev-parse", "--short=7", "feat/retry-budget"))
        self.assertIn(f"{retry[0]}..{retry[1]}  feat/retry-budget -> feat/retry-budget", text)

    def test_with_a_prompt_only_its_turn_replays_the_work(self):
        self.helper()
        claude = self.fixture / "home" / ".claude"
        frames = (claude / "fixture-frames.jsonl").read_text()
        self.helper(arguments=("--prompt", "the cache's locale"))
        self.assertFalse((claude / "fixture-frames.jsonl").exists())

        def played(prompt, step=1):
            return subprocess.run([claude / "fixture-work", "history", "1", str(step)], input=prompt, text=True,
                                  capture_output=True, check=True, env=self.environment()).stdout
        self.assertEqual(played("Prepare the release"), "")
        self.assertEqual(played("Fix the cache's locale, then stop"), frames)
        self.assertEqual(played("Fix the cache's locale, then stop", step=2), "", "once a turn")
        # Every turn replays it again without one.
        self.helper()
        self.assertFalse((claude / "fixture-work").exists())
        self.assertEqual((claude / "fixture-frames.jsonl").read_text(), frames)
        for arguments in (("--prompt",), ("--prompt", " ")):
            self.assertEqual(self.helper(check=False, arguments=arguments).returncode, 2)

    def test_the_merged_ones_are_opened_then_merged(self):
        self.helper(arguments=("--merged", "110"))
        frames = [json.loads(line) for line in
                  (self.fixture / "home/.claude/fixture-frames.jsonl").read_text().splitlines()]
        printed = [block["content"] for frame in frames if frame.get("type") == "user"
                   for block in frame["message"]["content"]]
        for number in (100, 209):
            opened = printed.index(f"https://github.com/octo-org/fixture-app/pull/{number}")
            self.assertIn(f"merged pull request octo-org/fixture-app#{number}", printed[opened + 1])
            self.assertEqual(self.gh("pr", "view", str(number), "--json", "state")["state"], "MERGED")

    def test_a_fixture_device_gets_the_work_in_its_own_home(self):
        home = self.fixture / "devices" / "fixture-device" / "home"
        absent = self.helper(check=False, arguments=("--device", "fixture-device"))
        self.assertEqual(absent.returncode, 2)
        self.assertIn("is not a fixture device's home", absent.stderr)
        home.mkdir(parents=True)
        self.helper(arguments=("--device", "fixture-device"))
        project = home / "project"
        listed = self.git(project, "worktree", "list", "--porcelain")
        self.assertIn(f"worktree {project / '.worktrees' / 'locale-notes'}\n", listed)
        # This computer's project and provider are left as they were.
        self.assertEqual(self.git(self.fixture / "project", "worktree", "list", "--porcelain").count("worktree "), 1)
        self.assertFalse((self.fixture / "home" / ".claude" / "fixture-frames.jsonl").exists())
        text = (home / ".claude" / "fixture-frames.jsonl").read_text()
        self.assertIn(json.dumps(str(project / ".worktrees"))[1:-1], text)
        # The one forge answers for the device's project too, and Git there
        # fetches what it lists from beside that project.
        self.assertTrue((self.fixture / "home" / ".config" / "fixture-forge").exists())
        self.assertEqual(self.git(project, "config", "remote.origin.url"), "https://github.com/octo-org/fixture-app")
        self.assertEqual(self.fetched(project, 41), self.git(project, "rev-parse", "fix/cache-key"))
        for name in ("../elsewhere", "..", "."):
            refused = self.helper(check=False, arguments=("--device", name))
            self.assertEqual(refused.returncode, 2, name)
            self.assertIn("takes only --device NAME", refused.stderr)

    def test_running_it_again_keeps_the_worktrees(self):
        self.helper()
        project = self.fixture / "project"
        before = self.git(project, "rev-parse", "main", "fix/cache-key", "feat/retry-budget")
        (self.fixture / "home" / ".config" / "fixture-forge-prs.json").write_text("[]\n")
        frames = self.fixture / "home" / ".claude" / "fixture-frames.jsonl"
        written = frames.read_text()
        frames.write_text("")
        on_github = self.git(project, "ls-remote", "origin")
        self.helper()
        self.assertEqual(frames.read_text(), written)
        self.assertEqual(self.git(project, "ls-remote", "origin"), on_github)
        self.assertEqual(self.git(project, "rev-parse", "main", "fix/cache-key", "feat/retry-budget"), before)
        self.assertEqual(len(self.gh("pr", "list", "--state", "all", "--json", "number")), 7)
        self.assertEqual(self.git(project, "config", "remote.origin.url"),
                         "https://github.com/octo-org/fixture-app")

    def test_octocat_pushing_to_47_moves_its_head_somewhere_not_fetched(self):
        self.helper()
        project = self.fixture / "project"
        self.helper(arguments=("--author-pushed",))
        listed = self.gh("pr", "list", "--state", "all", "--json", "number,headRefOid")
        head = next(row["headRefOid"] for row in listed if row["number"] == 47)
        self.assertNotEqual(head, self.git(project, "rev-parse", "origin/octo/numbered-pages"))
        self.assertFalse(self.has(project, head), "the new head is not fetched here")
        # The rest of the forge is as it was.
        self.assertEqual(len(listed), 7)

if __name__ == "__main__":
    unittest.main()
