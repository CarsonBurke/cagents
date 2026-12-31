#!/usr/bin/python3
"""Contracts for the cached and live pull request review fixtures.

The stand-in store has the review cache tables exactly as the window store
creates them. Whether the app reads the record back is shown natively: the
review opens with the cached files and the restored draft.
"""
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
GITHUB_SOURCE = ROOT / "crates/cagents-repository/src"
HELPER = ROOT / "tests" / "fixtures" / "offline-review-cache.py"
FORGE = ROOT / "tests" / "fixtures" / "fixture-gh.sh"
QUIET_GIT = {"GIT_CONFIG_GLOBAL": "/dev/null", "GIT_CONFIG_NOSYSTEM": "1"}
SELECTOR = "github.com/octo-org/fixture-app"


def review_cache_schema():
    """The CREATE TABLE statements for review_cache and review_cache_files."""
    source = (ROOT / "crates/cagents-window-store/src/persistence/schema.rs").read_text()
    match = re.search(r'"(CREATE TABLE review_cache \(.*?\) STRICT;\s*CREATE TABLE review_cache_files \(.*?\) STRICT;)"',
                      source, re.DOTALL)
    assert match, "the window store no longer creates the review cache tables in one batch"
    return match.group(1)


class OfflineReviewCache(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="offline-review-cache-")
        self.fixture = Path(self.directory.name).resolve() / "fixture"
        for name in ("bin", "home/.config", "project", "data/cagents-development"):
            (self.fixture / name).mkdir(parents=True)
        (self.fixture / ".cagents-fixture-root").touch()
        (self.fixture / "bin/lib").mkdir()
        shutil.copy(FORGE.parent / "lib/fixture-home.sh", self.fixture / "bin/lib/fixture-home.sh")
        shutil.copy(FORGE, self.fixture / "bin" / "gh")
        project = self.fixture / "project"
        # As native-evidence makes it: one empty commit on main.
        self.git(project, "init", "--quiet", "--initial-branch=main")
        self.git(project, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
                 "commit", "--quiet", "--allow-empty", "--message", "Fixture project")
        self.store = self.fixture / "data" / "cagents-development" / "sessions.sqlite3"

    def tearDown(self):
        self.directory.cleanup()

    def make_store(self):
        connection = sqlite3.connect(self.store)
        connection.execute("PRAGMA journal_mode = WAL")
        connection.executescript(review_cache_schema())
        connection.close()

    def git(self, directory, *arguments):
        return subprocess.run(["git", "-C", str(directory), *arguments], check=True, text=True,
                              stdout=subprocess.PIPE, env={**os.environ, **QUIET_GIT, "GIT_ALLOW_PROTOCOL": "file"}).stdout.strip()

    def environment(self, **extra):
        return {"PATH": f"{self.fixture / 'bin'}:/usr/bin:/bin", "HOME": str(self.fixture / "home"),
                "XDG_DATA_HOME": str(self.fixture / "data"), "CAGENTS_EVIDENCE_FIXTURE": str(self.fixture),
                "CAGENTS_DEVELOPMENT_INSTANCE": "", **extra}

    def helper(self, *arguments, environment=None, check=True):
        return subprocess.run(["/usr/bin/python3", "-I", str(HELPER), *arguments], text=True, capture_output=True,
                              check=check, env=self.environment() if environment is None else environment)

    def gh_run(self, *arguments, check=True):
        return subprocess.run(["gh", *arguments], cwd=self.fixture / "project", check=check,
                              text=True, capture_output=True, env=self.environment())

    def gh(self, *arguments):
        return json.loads(self.gh_run(*arguments).stdout)

    def graphql(self, query, *, check=True):
        return self.gh_run("api", "--include", "graphql", "-f", f"query={query}",
                           "-f", "owner=OCTO-ORG", "-f", "name=Fixture-App", "-F", "number=57",
                           check=check)

    def refresh_query(self):
        source = (GITHUB_SOURCE / "github" / "review_refresh.rs").read_text()
        return re.search(r'let query = "([^"]+)";', source)[1]

    def rows(self):
        connection = sqlite3.connect(self.store)
        try:
            reviews = connection.execute(
                "SELECT repository, number, head, viewer, record, byte_size, write_epoch FROM review_cache").fetchall()
            files = connection.execute(
                "SELECT path, position, entry, viewed, unverified, head FROM review_cache_files"
                " WHERE repository = ? AND number = 57 ORDER BY position", (SELECTOR,)).fetchall()
        finally:
            connection.close()
        return reviews, files

    def test_it_refuses_outside_a_fixture_or_before_the_app_made_its_store(self):
        missing = self.helper(environment={"PATH": "/usr/bin:/bin", "HOME": str(self.fixture / "home")}, check=False)
        self.assertEqual(missing.returncode, 2)
        self.assertIn("run it in a native-evidence fixture", missing.stderr)
        elsewhere = self.helper(environment=self.environment(HOME=self.directory.name), check=False)
        self.assertEqual(elsewhere.returncode, 2)
        self.assertIn("not a native-evidence fixture", elsewhere.stderr)
        early = self.helper(check=False)
        self.assertEqual(early.returncode, 2)
        self.assertIn("start a session", early.stderr)
        # Nothing was committed or seeded before the refusal.
        self.assertEqual(self.git(self.fixture / "project", "rev-list", "--count", "HEAD"), "1")
        self.assertFalse((self.fixture / "home" / ".config" / "fixture-forge-prs.json").exists())

    def test_the_cached_review_names_local_objects_and_the_forge_s_pull_request(self):
        self.make_store()
        printed = json.loads(self.helper().stdout)
        project = self.fixture / "project"
        worktree = project / ".worktrees" / "cache-key"
        self.assertEqual(self.git(worktree, "rev-parse", "--abbrev-ref", "HEAD"), "fix/cache-key")
        self.assertEqual(self.git(project, "status", "--porcelain"), "")
        for oid in (printed["head"], printed["base"], printed["merge_base"]):
            self.assertEqual(self.git(project, "cat-file", "-t", oid), "commit")
        self.assertEqual(self.git(project, "rev-parse", "refs/cagents/pull/57/head"), printed["head"])

        # The forge lists it as the worktree's pull request, at the cached head.
        self.assertEqual(self.gh("repo", "view", "--json", "nameWithOwner,url")["nameWithOwner"],
                         "octo-org/fixture-app")
        listed = self.gh("pr", "list", "--json", "number,headRefName,headRefOid")
        self.assertEqual(listed, [{"number": 57, "headRefName": "fix/cache-key", "headRefOid": printed["head"]}])

        reviews, files = self.rows()
        self.assertEqual(len(reviews), 1)
        repository, number, head, viewer, record, byte_size, epoch = reviews[0]
        self.assertEqual((repository, number, head, viewer), (SELECTOR, 57, printed["head"], "fixture"))
        self.assertFalse(epoch.startswith("boottime-v1:"), "the app's next save must supersede the seed")
        snapshot = json.loads(record)
        self.assertEqual(snapshot["files"], [])
        self.assertEqual(snapshot["pull_request"]["headRefOid"], snapshot["range"]["head"])
        self.assertEqual(bytes(snapshot["selected"]).decode(), "src/cache.rs")
        composer = snapshot["drafts"]["composer"]
        anchor = composer["destination"]["Line"]
        self.assertEqual(anchor["path"], "src/cache.rs")
        shown = self.git(project, "show", f"{printed['head']}:src/cache.rs").splitlines()
        self.assertIn("{locale}:{path}", shown[anchor["line"] - 1])
        self.assertTrue(composer["body"])
        self.assertEqual(byte_size, len(record.encode()) + sum(len(row[2].encode()) for row in files))
        self.assertEqual([(row[0], row[1], row[3], row[5]) for row in files],
                         [("docs/caching.md", 0, 1, printed["head"]), ("src/cache.rs", 1, 0, printed["head"])])
        entries = [json.loads(row[2]) for row in files]
        self.assertEqual([(bytes(entry["path"]).decode(), entry["kind"]) for entry in entries],
                         [("docs/caching.md", "added"), ("src/cache.rs", "modified")])

    def test_live_review_loads_the_canonical_repository_and_local_refs_without_a_cache(self):
        printed = json.loads(self.helper("--live").stdout)
        self.assertFalse(self.store.exists())
        project = self.fixture / "project"
        self.assertEqual(self.git(project, "config", "--get", "remote.origin.url"),
                         "https://github.com/Octo-Org/Fixture-App")
        self.assertEqual(self.gh("repo", "view", "--json", "nameWithOwner,url"),
                         {"nameWithOwner": "octo-org/fixture-app", "url": "https://github.com/octo-org/fixture-app"})
        self.assertEqual(self.gh("repo", "view", "OCTO-ORG/another", "--json", "nameWithOwner,url")["nameWithOwner"],
                         "OCTO-ORG/another")
        self.assertEqual(self.gh("pr", "view", "57", "-R", SELECTOR, "--json", "headRefOid,baseRefOid"),
                         {"headRefOid": printed["head"], "baseRefOid": printed["base"]})
        output = self.graphql(self.refresh_query())
        headers, body = output.stdout.split("\n\n", 1)
        self.assertIn("HTTP/2.0 200 OK", headers)
        data = json.loads(body)["data"]
        self.assertEqual(data["viewer"]["login"], "fixture")
        review = data["repository"]["pullRequest"]
        self.assertEqual(review["id"], "PR_fixture57")
        self.assertIn("\n## Testing\n", review["body"], "the review opens on its description")
        self.assertEqual((review["headRefOid"], review["baseRefOid"]), (printed["head"], printed["base"]))
        self.assertFalse(review["viewerDidAuthor"])
        self.assertEqual([(node["path"], node["viewerViewedState"]) for node in review["files"]["nodes"]],
                         [("docs/caching.md", "UNVIEWED"), ("src/cache.rs", "UNVIEWED")])
        self.assertEqual(review["reviews"]["nodes"], [])
        for section in ("reviewThreads", "reviews", "comments"):
            query = f"query($number:Int!){{pullRequest(number:$number){{{section}(first:50,after:$cursor){{nodes{{id}}}}}}}}"
            discussion = json.loads(self.graphql(query).stdout.split("\n\n", 1)[1])
            connection = discussion["data"]["repository"]["pullRequest"][section]
            self.assertEqual(connection["pageInfo"], {"hasNextPage": False, "endCursor": None})
            if section == "reviewThreads":
                thread, = connection["nodes"]
                self.assertEqual((thread["id"], thread["path"], thread["line"]),
                                 ("PRRT_fixture57", "src/cache.rs", None))
                comment, = thread["comments"]["nodes"]
                self.assertEqual(comment["id"], "PRRC_fixture57")
            else:
                self.assertEqual(connection["nodes"], [])

        for name, remote_ref, oid in (("head", "refs/pull/57/head", printed["head"]),
                                      ("base", "refs/heads/main", printed["base"])):
            local_ref = f"refs/cagents/pull/57/{name}"
            self.git(project, "update-ref", "-d", local_ref)
            self.git(project, "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--refmap=",
                     "--end-of-options", "origin", f"+{remote_ref}:{local_ref}")
            self.assertEqual(self.git(project, "rev-parse", local_ref), oid)
        self.assertEqual(json.loads(self.helper("--live").stdout), printed)

    def test_discussion_failure_retains_stderr_while_review_context_still_loads(self):
        self.helper("--live")
        error = self.fixture / "home" / ".config" / "fixture-forge-discussion-error"
        error.write_text("gh: Could not resolve host: api.github.com\n")
        query = "query($number:Int!){pullRequest(number:$number){reviewThreads(first:50,after:$cursor){nodes{id}}}}"
        output = self.graphql(query, check=False)
        self.assertEqual(output.returncode, 1)
        self.assertEqual(output.stderr, error.read_text())
        context = self.graphql(self.refresh_query())
        self.assertIn("PR_fixture57", context.stdout)

    def test_a_discussed_review_has_a_conversation_checks_and_links(self):
        self.helper("--live", "--discussed")
        reply = self.graphql("query CagentsPullRequestActivity($owner:String!){repository{pullRequest(number:$number)}}")
        pr = json.loads(reply.stdout[reply.stdout.index("{"):])["data"]["repository"]["pullRequest"]
        # The timeline is in the order it happened.
        self.assertEqual([node["__typename"] for node in pr["timelineItems"]["nodes"]],
                         ["PullRequestCommit"] * 2 + ["ReviewRequestedEvent"] * 2 + ["IssueComment"] * 2
                         + ["PullRequestReview", "HeadRefForcePushedEvent"])
        checks = pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"]
        self.assertEqual((checks["totalCount"], len(checks["nodes"])), (5, 5))
        self.assertEqual([issue["number"] for issue in pr["closingIssuesReferences"]["nodes"]], [41])
        self.assertEqual(pr["latestOpinionatedReviews"]["nodes"][0]["state"], "CHANGES_REQUESTED")

    def test_a_failed_job_has_a_log_and_runs_again_as_another_job(self):
        self.helper("--live", "--discussed")
        job = "repos/octo-org/fixture-app/actions/jobs/"
        log = self.gh_run("api", "--allow-escape-sequences", job + "1/logs").stdout
        self.assertIn("2026-11-18T10:17:02.1234567Z thread 'cache::", log)
        self.assertIn("terminal escape sequences", self.gh_run("api", job + "1/logs", check=False).stderr)
        failed = [step for step in self.gh("api", job + "1")["steps"] if step["conclusion"] == "failure"]
        self.assertEqual([(step["name"], step["started_at"]) for step in failed], [("Run tests", "2026-11-18T10:17:02Z")])
        self.assertIn("(HTTP 404)", self.gh_run("api", job + "3/logs", check=False).stderr)
        again = ("api", "--method", "POST", "repos/octo-org/fixture-app/actions/runs/570/rerun-failed-jobs")
        config = self.fixture / "home" / ".config"
        refusal = config / "fixture-forge-rerun-error"
        refusal.write_text("This workflow run cannot be retried")
        refused = self.gh_run(*again, check=False)
        self.assertEqual((refused.returncode, refused.stderr),
                         (1, "gh: This workflow run cannot be retried (HTTP 403)\n"))
        refusal.unlink()
        self.gh_run(*again)
        checks = json.loads((config / "fixture-forge-prs.json").read_text())[0]["statusCheckRollup"]
        again = next(check for check in checks if check["name"] == "test (ubuntu-latest)")
        self.assertEqual((again["status"], again["detailsUrl"].rsplit("/", 1)[1]), ("IN_PROGRESS", "1001"))
        self.assertFalse([check for check in checks if check["conclusion"] == "FAILURE"])

    def test_issues_are_listed_read_answered_closed_and_reopened(self):
        self.helper("--live", "--discussed")

        def ask(query, *fields, check=True):
            fields = [part for field in ("owner=OCTO-ORG", "name=Fixture-App", *fields) for part in ("-f", field)]
            return self.gh_run("api", "graphql", "-f", f"query={query}", *fields, check=check)

        def numbers(reply, connection):
            return [node["number"] for node in connection(json.loads(reply.stdout)["data"])["nodes"]]

        def read(number):
            reply = ask("query CagentsIssue($owner:String!)", f"number={number}")
            return json.loads(reply.stdout)["data"]["repository"]["issueOrPullRequest"]

        def issues(data):
            return data["repository"]["issues"]

        self.assertEqual(numbers(ask("query CagentsIssues($owner:String!){states:OPEN}"), issues), [46, 44, 41])
        self.assertEqual(numbers(ask("query CagentsIssues($owner:String!){states:CLOSED}"), issues), [38, 35])
        for terms, found in (('is:open sort:created-desc "FRENCH" in:title', [41]),
                             ("is:closed sort:created-desc author:sam-w", [35])):
            reply = ask("query CagentsIssueSearch($searchText:String!){search(type:ISSUE,query:$searchText,",
                        f"searchText=repo:octo-org/fixture-app is:issue {terms}")
            self.assertEqual(numbers(reply, lambda data: data["search"]), found)
        self.assertEqual(read(57), {"__typename": "PullRequest"})
        self.assertEqual(ask("query CagentsIssue($owner:String!)", "number=999", check=False).returncode, 1)

        ask("mutation($pullRequest:ID!,$body:String!){addComment(", "pullRequest=I_fixture41", "body=On it.")
        ask("mutation($issue:ID!){closeIssue(input:{stateReason:NOT_PLANNED", "issue=I_fixture41")
        issue = read(41)
        self.assertEqual((issue["state"], issue["stateReason"], issue["comments"]["totalCount"]),
                         ("CLOSED", "NOT_PLANNED", 3))
        self.assertEqual([node["__typename"] for node in issue["timelineItems"]["nodes"]][-2:],
                         ["IssueComment", "ClosedEvent"])
        ask("mutation($issue:ID!){reopenIssue(", "issue=I_fixture41")
        self.assertEqual((read(41)["state"], read(41)["stateReason"]), ("OPEN", None))

    def test_live_checkout_query_matches_the_existing_worktree_and_remote_branch(self):
        seed = json.loads(self.helper("--live").stdout)
        source = (GITHUB_SOURCE / "github/checkout.rs").read_text()
        query = re.search(r'"(query\(\$owner:[^"]+)"', source)[1]
        response = json.loads(self.graphql(query).stdout.split("\n\n", 1)[1])
        repository = response["data"]["repository"]
        self.assertEqual(repository["viewerPermission"], "WRITE")
        head = repository["pullRequest"]
        branch = head["headRefName"]
        self.assertEqual(head["headRepository"], {
            "name": "fixture-app", "owner": {"login": "octo-org"}, "viewerPermission": "WRITE",
            "url": "https://github.com/octo-org/fixture-app", "sshUrl": "git@github.com:octo-org/fixture-app.git",
        })
        self.assertEqual(self.git(seed["worktree"], "symbolic-ref", "--short", "HEAD"), branch)
        self.assertEqual(self.git(seed["worktree"], "rev-parse", "HEAD"), head["headRefOid"])
        self.assertEqual(self.git(seed["worktree"], "rev-parse", "--abbrev-ref", "@{upstream}"), f"origin/{branch}")
        ref = f"refs/heads/{branch}"
        self.assertEqual(self.git(seed["project"], "ls-remote", "--refs", "origin", ref), f"{head['headRefOid']}\t{ref}")

    def test_website_review_has_four_files_two_already_viewed(self):
        printed = json.loads(self.helper("--live", "--website").stdout)
        review = json.loads(self.graphql(self.refresh_query()).stdout.split("\n\n", 1)[1])
        review = review["data"]["repository"]["pullRequest"]
        self.assertEqual([(node["path"], node["viewerViewedState"]) for node in review["files"]["nodes"]],
                         [("docs/caching.md", "VIEWED"), ("src/cache.rs", "UNVIEWED"),
                          ("src/handler.rs", "VIEWED"), ("tests/cache.rs", "UNVIEWED")])
        self.assertEqual(review["changedFiles"], 4)
        self.assertEqual(json.loads(self.helper("--live", "--website").stdout), printed)

    def test_marking_a_file_viewed_is_what_the_next_review_read_reports(self):
        self.helper("--live")
        source = (GITHUB_SOURCE / "github.rs").read_text()

        def mark(name, node="PR_fixture57", path="src/cache.rs"):
            mutation = re.search(r'"(mutation\(\$pullRequest:ID!,\$path:String!\)\{' + name + r'\(.*?)"', source)[1]
            return self.gh_run("api", "graphql", "--include", "--hostname", "github.com",
                               "-f", f"query={mutation}", "-f", f"pullRequest={node}", "-f", f"path={path}",
                               check=False)

        def states():
            review = json.loads(self.graphql(self.refresh_query()).stdout.split("\n\n", 1)[1])
            return {node["path"]: node["viewerViewedState"]
                    for node in review["data"]["repository"]["pullRequest"]["files"]["nodes"]}

        marked = mark("markFileAsViewed")
        self.assertEqual(marked.returncode, 0, marked.stderr)
        self.assertEqual(json.loads(marked.stdout.split("\n\n", 1)[1]),
                         {"data": {"markFileAsViewed": {"clientMutationId": None}}})
        self.assertEqual(states(), {"docs/caching.md": "UNVIEWED", "src/cache.rs": "VIEWED"})
        self.assertEqual(mark("unmarkFileAsViewed").returncode, 0)
        self.assertEqual(states()["src/cache.rs"], "UNVIEWED")
        missing = mark("markFileAsViewed", node="PR_elsewhere")
        self.assertEqual(missing.returncode, 1)
        self.assertEqual(json.loads(missing.stdout.split("\n\n", 1)[1])["errors"][0]["type"], "NOT_FOUND")

        # Several files go as aliases of one mutation, as the review batches them.
        batches = (GITHUB_SOURCE / "github" / "review_batches.rs").read_text()
        self.assertIn('"f{i}:{operation}(input:{{pullRequestId:$pr,path:{}}}){{clientMutationId}}"', batches)
        self.assertIn('"mutation($pr:ID!){{{fields}}}"', batches)

        def batch(operation, paths):
            fields = "".join(f"f{i}:{operation}(input:{{pullRequestId:$pr,path:{json.dumps(path)}}}){{clientMutationId}}"
                             for i, path in enumerate(paths))
            run = self.gh_run("api", "graphql", "--include", "--hostname", "github.com",
                              "-f", f"query=mutation($pr:ID!){{{fields}}}", "-f", "pr=PR_fixture57", check=False)
            return run.returncode, json.loads(run.stdout.split("\n\n", 1)[1])

        self.assertEqual(batch("markFileAsViewed", ["docs/caching.md", "src/cache.rs"]),
                         (0, {"data": {"f0": {"clientMutationId": None}, "f1": {"clientMutationId": None}}}))
        self.assertEqual(states(), {"docs/caching.md": "VIEWED", "src/cache.rs": "VIEWED"})
        status, answer = batch("unmarkFileAsViewed", ["src/cache.rs", "src/gone.rs"])
        self.assertEqual((status, answer["data"]), (1, {"f0": {"clientMutationId": None}, "f1": None}))
        self.assertEqual([error["path"] for error in answer["errors"]], [["f1"]])
        self.assertEqual(states(), {"docs/caching.md": "VIEWED", "src/cache.rs": "UNVIEWED"})

        # While GitHub refuses, nothing changes and each file has the reason.
        refusal = self.fixture / "home" / ".config" / "fixture-forge-viewed-error"
        refusal.write_text("Marks are locked.\n")
        status, answer = batch("markFileAsViewed", ["docs/caching.md", "src/cache.rs"])
        self.assertEqual((status, answer["data"]), (1, {"f0": None, "f1": None}))
        self.assertEqual([(error["path"], error["message"]) for error in answer["errors"]],
                         [(["f0"], "Marks are locked."), (["f1"], "Marks are locked.")])
        refused = mark("markFileAsViewed")
        self.assertEqual((refused.returncode, refused.stderr), (1, "gh: Marks are locked.\n"))
        self.assertEqual(states(), {"docs/caching.md": "VIEWED", "src/cache.rs": "UNVIEWED"})
        refusal.unlink()
        self.assertEqual(mark("markFileAsViewed").returncode, 0)
        self.assertEqual(states()["src/cache.rs"], "VIEWED")

    def test_a_merge_is_refused_until_it_is_ready_and_then_shows_in_the_review(self):
        printed = json.loads(self.helper("--live").stdout)
        source = (GITHUB_SOURCE / "github" / "merging" / "acting.rs").read_text()
        mutation = re.search(r'"(mutation\(.*?)"', source)[1]
        query = re.search(r'"(query\(.*?)"', source)[1]
        seeds = self.fixture / "home" / ".config" / "fixture-forge-prs.json"

        def refresh():
            answer = json.loads(self.graphql(self.refresh_query()).stdout.split("\n\n", 1)[1])
            return answer["data"]["repository"]

        def message():
            run = self.gh_run("api", "graphql", "--include", "--hostname", "github.com",
                              "-f", f"query={query}", "-f", "pullRequest=PR_fixture57", "-f", "method=SQUASH")
            return json.loads(run.stdout.split("\n\n", 1)[1])["data"]["node"]

        def merge(head):
            run = self.gh_run("api", "graphql", "--include", "--hostname", "github.com",
                              "-f", f"query={mutation}", "-f", "pullRequest=PR_fixture57", "-f", f"head={head}",
                              "-f", "method=SQUASH", "-f", "headline=Mine", "-f", "body=One\n\nTwo", check=False)
            return run.returncode, json.loads(run.stdout.split("\n\n", 1)[1])

        def seed(**changes):
            rows = json.loads(seeds.read_text())
            for row in rows:
                if row["id"] == "PR_fixture57":
                    row.update(changes)
            seeds.write_text(json.dumps(rows))

        seed(mergeStateStatus="BLOCKED", fixtureViewerPermission="READ")
        repository = refresh()
        self.assertEqual((repository["viewerPermission"], repository["viewerDefaultMergeMethod"]), ("READ", "SQUASH"))
        self.assertEqual(repository["pullRequest"]["mergeStateStatus"], "BLOCKED")
        self.assertIn("statusCheckRollup", repository["pullRequest"]["commits"]["nodes"][0]["commit"])
        status, answer = merge(printed["head"])
        self.assertEqual((status, answer["errors"][0]["type"]), (1, "UNPROCESSABLE"))
        self.assertRegex(message()["mergeHeadline"], r" \(#57\)$")
        proposed = {"title": "Proposed (#57)", "body": "* one\n\n* two"}
        seed(mergeStateStatus="CLEAN", fixtureMergeMessage=proposed)
        self.assertEqual(message(), {"mergeHeadline": proposed["title"], "mergeBody": proposed["body"]})
        self.assertEqual(merge("0" * 40)[0], 1, "another commit than the one it is at")
        self.assertEqual(refresh()["pullRequest"]["state"], "OPEN")
        status, answer = merge(printed["head"])
        merged = answer["data"]["mergePullRequest"]["pullRequest"]
        self.assertEqual((status, merged["id"], merged["state"]), (0, "PR_fixture57", "MERGED"))
        self.assertEqual(refresh()["pullRequest"]["state"], "MERGED")
        row = next(row for row in json.loads(seeds.read_text()) if row["id"] == "PR_fixture57")
        self.assertEqual(row["mergedAt"], merged["mergedAt"])
        self.assertEqual(row["fixtureMergeMessage"], {"title": "Mine", "body": "One\n\nTwo"})

    def test_a_comment_is_kept_and_a_refused_one_is_not(self):
        printed = json.loads(self.helper("--live", "--pictures").stdout)
        config = self.fixture / "home" / ".config"

        def comment(body):
            answer = self.gh_run(
                "api", "--include", "graphql", "-f",
                "query=mutation($pull:ID!,$body:String!){addComment(input:{subjectId:$pull,body:$body}){clientMutationId}}",
                "-f", "pull=PR_fixture57", "-f", f"body={body}", check=False)
            return answer.returncode, json.loads(answer.stdout.split("\n\n", 1)[1])

        def comments():
            answer = self.graphql("query($number:Int!){repository{pullRequest(number:$number){comments(first:50,")
            return json.loads(answer.stdout.split("\n\n", 1)[1])[
                "data"]["repository"]["pullRequest"]["comments"]["nodes"]

        self.assertEqual(comments(), [])
        self.assertEqual(comment("Reads well"), (0, {"data": {"addComment": {"clientMutationId": None}}}))
        (config / "fixture-forge-comment-error").write_text("Comments are locked.\n")
        status, refused = comment("Once more")
        self.assertEqual((status, refused["errors"][0]["message"]), (1, "Comments are locked."))
        self.assertEqual([(row["author"]["login"], row["body"]) for row in comments()], [("fixture", "Reads well")])

        # The description's pictures are the project's own, on no branch checked out.
        seed = json.loads((config / "fixture-forge-prs.json").read_text())[0]
        pictures = re.findall(r"/blob/([0-9a-f]+)/(pr-screenshots/[a-z-]+\.png)\?raw=true", seed["body"])
        self.assertEqual([path for _, path in pictures],
                         ["pr-screenshots/invoices-before.png", "pr-screenshots/invoices-after.png"])
        for oid, path in pictures:
            self.assertEqual(self.git(self.fixture / "project", "cat-file", "-t", f"{oid}:{path}"), "blob")
        self.assertEqual(json.loads(self.helper("--live", "--pictures").stdout), printed)

    def write(self, name, **fields):
        """The app's own mutation NAME, answered by the forge: gh's status and GitHub's body."""
        source = (GITHUB_SOURCE / "github.rs").read_text()
        query = re.search(r'"(mutation\([^"{]*\{\{?' + name + r'\([^"]*)"', source)[1].replace("{{", "{").replace("}}", "}")
        arguments = [part for field, value in fields.items()
                     for part in ("-F" if isinstance(value, int) else "-f", f"{field}={value}")]
        run = self.gh_run("api", "graphql", "--include", "--hostname", "github.com", "-f", f"query={query}",
                          *arguments, check=False)
        self.assertRegex(run.stdout, r"\AHTTP/2\.0 200 OK\n", run.stderr)
        answer = json.loads(run.stdout.split("\n\n", 1)[1])
        self.assertEqual("errors" in answer, run.returncode == 1, run.stderr)
        return answer["errors"][0] if "errors" in answer else answer["data"][name]

    def discussion(self, section):
        answer = self.graphql(f"query($number:Int!){{repository{{pullRequest(number:$number){{{section}(first:50,")
        return json.loads(answer.stdout.split("\n\n", 1)[1])["data"]["repository"]["pullRequest"][section]["nodes"]

    def pending_reviews(self):
        review = json.loads(self.graphql(self.refresh_query()).stdout.split("\n\n", 1)[1])
        return review["data"]["repository"]["pullRequest"]["reviews"]["nodes"]

    def review_writes(self):
        log = (self.fixture / "home/.config/fixture-review-writes.tsv").read_text()
        return [line.split("\t")[1:] for line in log.splitlines()]

    def last_comment(self):
        return self.discussion("reviewThreads")[-1]["comments"]["nodes"][-1]

    def test_a_pending_review_s_comment_is_added_edited_submitted_and_edited_again(self):
        head = json.loads(self.helper("--live").stdout)["head"]
        review = self.write("addPullRequestReview", pullRequest="PR_fixture57", commit=head)["pullRequestReview"]
        self.assertEqual((review["commit"], review["comments"]), ({"oid": head}, {"totalCount": 0}))
        self.assertEqual(self.write("addPullRequestReview", pullRequest="PR_fixture57", commit=head)["type"],
                         "UNPROCESSABLE", "one pending review at a time")
        thread = self.write("addPullRequestReviewThread", review=review["id"], path="src/cache.rs", line=23,
                            side="RIGHT", startLine=21, startSide="RIGHT", body="First\n\n= second")["thread"]
        self.assertEqual((thread["line"], thread["startLine"], thread["diffSide"]), (23, 21, "RIGHT"))
        self.assertEqual(self.discussion("reviewThreads")[-1], thread)
        comment = self.last_comment()
        self.assertEqual((comment["author"], comment["body"], comment["commentState"]),
                         ({"login": "fixture"}, "First\n\n= second", "PENDING"))
        self.assertTrue(comment["viewerDidAuthor"] and comment["viewerCanUpdate"] and comment["viewerCanDelete"])
        [pending] = self.pending_reviews()
        self.assertEqual((pending["id"], pending["comments"]), (review["id"], {"totalCount": 1}))

        edited = self.write("updatePullRequestReviewComment", comment=comment["id"], body="Clearer")
        self.assertEqual(edited, {"pullRequestReviewComment": {**comment, "body": "Clearer"}})
        self.assertEqual(self.last_comment(), {**comment, "body": "Clearer"})

        submitted = self.write("submitPullRequestReview", review=review["id"], event="REQUEST_CHANGES", body="Two things")
        self.assertEqual((submitted["pullRequestReview"]["id"], submitted["pullRequestReview"]["state"]),
                         (review["id"], "CHANGES_REQUESTED"))
        self.assertEqual(self.pending_reviews(), [])
        [read] = self.discussion("reviews")
        self.assertEqual((read["body"], read["state"], read["viewerDidAuthor"]), ("Two things", "CHANGES_REQUESTED", True))
        published = {**comment, "body": "Clearer", "commentState": "SUBMITTED"}
        self.assertEqual(self.last_comment(), published)
        self.assertEqual(self.write("submitPullRequestReview", review=review["id"], event="COMMENT")["type"],
                         "UNPROCESSABLE")
        self.write("updatePullRequestReviewComment", comment=comment["id"], body="Clearest")
        self.assertEqual(self.last_comment(), {**published, "body": "Clearest"})
        self.assertEqual([line[0] for line in self.review_writes()], [
            "addPullRequestReview", "refused", "addPullRequestReviewThread", "updatePullRequestReviewComment",
            "submitPullRequestReview", "refused", "updatePullRequestReviewComment"])
        self.assertEqual(self.review_writes()[2], ["addPullRequestReviewThread", "src/cache.rs", "23", "First  = second"])

        # One verdict per reviewer holds: the last.
        self.write("addPullRequestReview", pullRequest="PR_fixture57", commit=head, event="APPROVE")
        answer = json.loads(self.graphql(self.refresh_query()).stdout.split("\n\n", 1)[1])
        opinions = answer["data"]["repository"]["pullRequest"]["latestOpinionatedReviews"]["nodes"]
        self.assertEqual([opinion["state"] for opinion in opinions], ["APPROVED"])

    def test_only_the_viewer_s_own_comments_that_are_still_there_change(self):
        self.helper("--live")
        [thread] = self.discussion("reviewThreads")
        [theirs] = thread["comments"]["nodes"]
        self.assertEqual((theirs["viewerDidAuthor"], theirs["viewerCanUpdate"], theirs["commentState"]),
                         (False, False, "SUBMITTED"))
        for name, fields in (("updatePullRequestReviewComment", {"body": "Mine now"}),
                             ("deletePullRequestReviewComment", {})):
            refused = self.write(name, comment=theirs["id"], **fields)
            self.assertEqual((refused["type"], refused["path"]), ("FORBIDDEN", [name]))
            self.assertEqual(self.write(name, comment="PRRC_gone", **fields)["type"], "NOT_FOUND")
        self.assertEqual(self.discussion("reviewThreads"), [thread])

        reply = self.write("addPullRequestReviewThreadReply", thread=thread["id"], body="It does")["comment"]
        self.assertEqual((reply["commentState"], reply["viewerCanDelete"]), ("SUBMITTED", True))
        self.assertEqual(self.discussion("reviewThreads")[0]["comments"]["nodes"], [theirs, reply])
        self.assertTrue(self.write("resolveReviewThread", thread=thread["id"])["thread"]["isResolved"])
        self.assertTrue(self.discussion("reviewThreads")[0]["isResolved"])
        self.assertFalse(self.write("unresolveReviewThread", thread=thread["id"])["thread"]["isResolved"])
        self.write("deletePullRequestReviewComment", comment=reply["id"])
        self.assertEqual(self.discussion("reviewThreads")[0]["comments"]["nodes"], [theirs])

    def test_discarding_a_pending_review_takes_its_comments_with_it(self):
        head = json.loads(self.helper("--live").stdout)["head"]
        before = self.discussion("reviewThreads")
        review = self.write("addPullRequestReview", pullRequest="PR_fixture57", commit=head)["pullRequestReview"]["id"]
        self.write("addPullRequestReviewThread", review=review, path="src/cache.rs", body="On the file")
        reply = self.write("addPullRequestReviewThreadReply", thread=before[0]["id"], body="Later", review=review)
        self.assertEqual(reply["comment"]["commentState"], "PENDING")
        self.assertEqual(self.pending_reviews()[0]["comments"], {"totalCount": 2})
        self.write("deletePullRequestReview", review=review)
        self.assertEqual((self.pending_reviews(), self.discussion("reviewThreads")), ([], before))
        self.assertEqual(self.write("deletePullRequestReview", review=review)["type"], "NOT_FOUND")

    def test_a_comment_posted_alone_is_published_and_needs_no_graphql_quota(self):
        head = json.loads(self.helper("--live").stdout)["head"]
        config = self.fixture / "home" / ".config"

        def post(number):
            run = self.gh_run("api", "--include", "--hostname", "github.com", "--method", "POST",
                              f"repos/Octo-Org/Fixture-App/pulls/{number}/comments", "--raw-field", "body=Alone",
                              "--raw-field", f"commit_id={head}", "--raw-field", "path=src/cache.rs",
                              "--field", "line=9", "--raw-field", "side=LEFT",
                              "--field", "start_line=8", "--raw-field", "start_side=LEFT", check=False)
            return run.returncode, run.stdout.split("\n", 1)[0], json.loads(run.stdout.split("\n\n", 1)[1])

        # The pending comment is taken, and then the quota is spent.
        review = self.write("addPullRequestReview", pullRequest="PR_fixture57", commit=head)["pullRequestReview"]["id"]
        (config / "fixture-review-limit-after").write_text("60\n")
        thread = self.write("addPullRequestReviewThread", review=review, path="src/cache.rs", line=3, side="RIGHT",
                            body="Taken")["thread"]
        self.assertEqual(self.write("submitPullRequestReview", review=review, event="COMMENT")["type"], "RATE_LIMITED")
        self.assertEqual(self.review_writes()[-1], ["limited", "submitPullRequestReview"])
        self.assertFalse((config / "fixture-review-limit-after").exists())

        status, line, answer = post(57)
        self.assertEqual((status, line), (0, "HTTP/2.0 201 Created"))
        self.assertEqual(post(58)[:2], (1, "HTTP/2.0 404 Not Found"))
        (config / "fixture-forge-graphql-reset").unlink()
        taken, alone = self.discussion("reviewThreads")[-2:]
        self.assertEqual(taken, thread)
        self.assertEqual((alone["line"], alone["startLine"], alone["diffSide"], alone["startDiffSide"]), (9, 8, "LEFT", "LEFT"))
        self.assertEqual((alone["comments"]["nodes"][0]["id"], alone["comments"]["nodes"][0]["commentState"]),
                         (answer["node_id"], "SUBMITTED"))

    def test_a_device_review_is_seeded_in_the_device_s_project(self):
        device = self.fixture / "devices" / "fixture-device" / "home"
        refused = self.helper("--live", "--device", "fixture-device", check=False)
        self.assertEqual(refused.returncode, 2)
        self.assertIn("not a fixture device's home", refused.stderr)
        for arguments in (["--device", "fixture-device"], ["--live", "--device", "../x"], ["--live", "--device"]):
            self.assertEqual(self.helper(*arguments, check=False).returncode, 2, arguments)
        device.mkdir(parents=True)
        printed = json.loads(self.helper("--live", "--device", "fixture-device").stdout)
        project = device / "project"
        self.assertEqual(printed["project"], str(project))
        self.assertEqual(self.git(project, "config", "--get", "remote.origin.url"),
                         "https://github.com/Octo-Org/Fixture-App")
        self.assertEqual(self.git(project / ".worktrees" / "cache-key", "rev-parse", "HEAD"), printed["head"])
        # This computer's project is left as it was.
        self.assertEqual(self.git(self.fixture / "project", "remote"), "")
        self.assertEqual(self.gh("pr", "view", "57", "-R", SELECTOR, "--json", "headRefOid"),
                         {"headRefOid": printed["head"]})
        # The device's Git reaches the forge's refs through the project's own configuration.
        self.git(project, "update-ref", "-d", "refs/cagents/pull/57/head")
        self.git(project, "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--refmap=",
                 "--end-of-options", "origin", "+refs/pull/57/head:refs/cagents/pull/57/head")
        self.assertEqual(self.git(project, "rev-parse", "refs/cagents/pull/57/head"), printed["head"])
        self.assertEqual(json.loads(self.helper("--live", "--device", "fixture-device").stdout), printed)

    def test_cached_review_still_gets_a_not_found_response(self):
        self.make_store()
        self.helper()
        output = self.graphql(self.refresh_query(), check=False)
        self.assertEqual(output.returncode, 1)
        self.assertIn("Could not resolve to a PullRequest", output.stderr)
        self.assertEqual(json.loads(output.stdout.split("\n\n", 1)[1])["errors"][0]["type"], "NOT_FOUND")

    def test_running_it_again_replaces_the_cache_and_keeps_other_seeds(self):
        self.make_store()
        other = {"number": 12, "url": "https://github.com/octo-org/fixture-app/pull/12", "title": "Other",
                 "state": "OPEN", "headRefName": "other", "baseRefName": "main", "updatedAt": "2026-11-01T00:00:00Z",
                 "headRepositoryOwner": {"login": "octo-org"}, "headRepository": {"name": "fixture-app"}}
        (self.fixture / "home" / ".config" / "fixture-forge-prs.json").write_text(json.dumps([other]))
        first = json.loads(self.helper().stdout)
        second = json.loads(self.helper().stdout)
        self.assertEqual(first["head"], second["head"])
        reviews, files = self.rows()
        self.assertEqual(len(reviews), 1)
        self.assertEqual(len(files), 2)
        seeds = json.loads((self.fixture / "home" / ".config" / "fixture-forge-prs.json").read_text())
        self.assertEqual([seed["number"] for seed in seeds], [12, 57])


if __name__ == "__main__":
    unittest.main()
