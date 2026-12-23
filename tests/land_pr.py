#!/usr/bin/python3
"""Land pull requests against disposable Git history with fake GitHub reads; no network or Rust."""
import contextlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

land = script_loader.load_repo_script(ROOT, "scripts/land-pr", name="land_pr")
rust_ci = script_loader.load_repo_script(ROOT, "scripts/rust-ci", name="rust_ci")
script_contracts = script_loader.load_repo_script(ROOT, land.SCRIPT_PLANNER)

# Answers `gh api` from the fixture's bare origin and records every call.
FAKE_GH = r'''#!/usr/bin/python3
import json, os, subprocess, sys
from pathlib import Path
root = Path(os.environ["FIXTURE_ROOT"])
args = sys.argv[1:]
with (root / "gh-calls").open("a") as out:
    out.write(json.dumps(args) + "\n")
def origin(*command):
    return subprocess.check_output(["git", "-C", str(root / "origin.git"), *command], text=True)
pr = json.loads((root / "pr.json").read_text())
branch = pr["head"]["ref"]
head = origin("rev-parse", "refs/heads/" + branch).strip()
if args[:3] == ["api", "-X", "PUT"]:
    fields = dict(value.split("=", 1) for value in args[5::2])
    queued = root / "merge-errors.json"  # One refusal per merge attempt, then success.
    errors = json.loads(queued.read_text()) if queued.exists() else []
    if errors:
        error = errors.pop(0)
        queued.write_text(json.dumps(errors))
        if error.get("dirty"):  # GitHub sees the moved main conflict from now on.
            (root / "pr.json").write_text(json.dumps({**pr, "mergeable_state": "dirty"}))
        print(error["error"], file=sys.stderr)
        sys.exit(1)
    if (root / "merge-error").exists():
        print((root / "merge-error").read_text(), file=sys.stderr)
        sys.exit(1)
    (root / "merged.json").write_text(json.dumps(fields))
    if fields["sha"] != head:
        print("gh: Head branch was modified. Review and try the merge again. (HTTP 409)", file=sys.stderr)
        sys.exit(1)
    print(json.dumps({"sha": "f" * 40, "merged": True}))
elif args[:3] == ["api", "-X", "PATCH"]:
    if (root / "edit-error").exists():
        print((root / "edit-error").read_text(), file=sys.stderr)
        sys.exit(1)
    fields = dict(value.split("=", 1) for value in args[5::2])
    (root / "pr.json").write_text(json.dumps({**pr, **fields}))
elif "/issues/" in args[1]:
    issues = json.loads((root / "issues.json").read_text()) if (root / "issues.json").exists() else {}
    issue = issues.get(args[1].rsplit("/", 1)[1])
    if issue is None:
        print("gh: Not Found (HTTP 404)", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(issue))
elif args[1].endswith("/commits?per_page=100&page=1"):
    log = origin("log", "--reverse", "--format=%P%x00%B%x01", "refs/heads/main.." + head)
    commits = [entry.lstrip("\n").split("\0", 1) for entry in log.split("\1") if entry.strip()]
    print(json.dumps([{"commit": {"message": message.rstrip("\n")},
                       "parents": [{"sha": sha} for sha in parents.split()]}
                      for parents, message in commits]))
elif args[1] == "--include" and "/actions/runs/" in args[2]:  # The jobs of one run.
    jobs = root / "jobs.json"  # The lanes each run built and tested, where that is not both.
    ran = json.loads(jobs.read_text()) if jobs.exists() else {}
    ran = ran.get(args[2].split("/actions/runs/")[1].split("/")[0], ["cli", "editor"])
    if isinstance(ran, dict):  # Or its jobs themselves.
        print("HTTP/2.0 200 OK\r\n\r")
        print(json.dumps(ran))
        sys.exit()
    print("HTTP/2.0 200 OK\r\n\r")
    print(json.dumps({"jobs": [{"name": "Rust " + lane, "conclusion": "success",
                                "started_at": "2026-01-01T00:00:00Z", "steps": [
        {"name": "Decide whether the lane has to run", "conclusion": "success"},
        *({"name": step, "conclusion": "success" if lane in ran else "skipped"} for step in ("Build and lint", "Test"))]}
        for lane in ("cli", "editor")]}))
elif args[1] == "--include":
    queued = root / "runs.json"  # One answer per read, then the last one.
    rust = {"id": 1, "workflow_id": 1, "name": "Rust", "path": ".github/workflows/rust.yml", "run_number": 1,
            "updated_at": "2026-01-01T00:10:00Z", "head_branch": branch, "display_title": "Rust", "status": "completed", "conclusion": "success"}
    answers = json.loads(queued.read_text()) if queued.exists() else [[rust]]
    answer = answers.pop(0) if len(answers) > 1 else answers[0]
    queued.write_text(json.dumps(answers))
    if f"/actions/runs?head_sha={head}&event=pull_request&" not in args[2]:
        sys.exit("unexpected read " + args[2])
    if isinstance(answer, str):
        print("HTTP/2.0 200 OK\r\n\r\n" + answer)
        sys.exit()
    if isinstance(answer, dict):  # The headers of a refusal.
        print("HTTP/2.0 403 Forbidden\r")
        print("".join(f"{name}: {value}\r\n" for name, value in answer.items()) + "\r")
        print(json.dumps({"message": "refused"}))
        print("gh: refused (HTTP 403)", file=sys.stderr)
        sys.exit(1)
    print("HTTP/2.0 200 OK\r\n\r")
    print(json.dumps({"workflow_runs": answer}))
elif "/commits?" in args[1]:
    print("[]")
else:
    pr["head"]["sha"] = head
    print(json.dumps(pr))
'''

# Stands in for scripts/gh-pr-status: the next queued answer, or the last one.
FAKE_STATUS = r'''#!/usr/bin/python3
import json, os, subprocess, sys, time
from pathlib import Path
root = Path(os.environ["FIXTURE_ROOT"])
queue = json.loads((root / "status.json").read_text())
answer = queue.pop(0) if len(queue) > 1 else queue[0]
(root / "status.json").write_text(json.dumps(queue))
with (root / "status-calls").open("a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\n")
if answer.get("dirty"):  # GitHub's REST view agrees from now on.
    pr = json.loads((root / "pr.json").read_text())
    (root / "pr.json").write_text(json.dumps({**pr, "mergeable_state": "dirty"}))
if answer.get("fail"):
    print(answer["fail"], file=sys.stderr)
    sys.exit(4)
branch = json.loads((root / "pr.json").read_text())["head"]["ref"]
head = subprocess.check_output(["git", "-C", str(root / "origin.git"), "rev-parse",
                                "refs/heads/" + branch], text=True).strip()
pr = {"state": answer.get("state", "OPEN"), "isDraft": answer.get("draft", False), "headRefOid": answer.get("head", head),
      "mergeable": answer.get("mergeable", "MERGEABLE")}
# As gh-pr-status reports them: passing checks counted, the rest listed.
checks = answer.get("checks", [])
print(json.dumps({"ok": True, "data": {
    "snapshot": {"pull_request": pr, "checks_state": answer.get("ci", "SUCCESS"), "checks": checks,
                 "checks_passed": answer.get("passed", 1),
                 "checks_complete": answer.get("complete", True),
                 "transport": answer.get("transport", "graphql")},
    "fetched_at": int(os.environ.get("FAKE_STATUS_NOW") or time.time()) + answer.get("age", 0), "retry_at": answer.get("retry_at"),
    "error": answer.get("error"), "stale": answer.get("stale", bool(answer.get("error"))),
    "limitations": answer.get("data_limitations", [])},
    "limitations": answer.get("limitations", [])}))
'''

# Stands in for scripts/gh-test-sentinel: sentinel.json's report, or a failure.
FAKE_SENTINEL = r'''#!/usr/bin/python3
import json, os, sys
from pathlib import Path
root = Path(os.environ["FIXTURE_ROOT"])
with (root / "sentinel-calls").open("a") as out:
    out.write(json.dumps(sys.argv[1:]) + "\n")
answer = json.loads((root / "sentinel.json").read_text())
if answer.get("fail"):
    print(answer["fail"], file=sys.stderr)
    sys.exit(4)
print(json.dumps(answer))
'''


class LandTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="land-pr-", dir="/var/tmp")
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        self.origin = self.root / "origin.git"
        self.repo = self.root / "repo"
        bin_dir = self.root / "bin"
        bin_dir.mkdir()
        (bin_dir / "gh").write_text(FAKE_GH)
        (bin_dir / "gh").chmod(0o755)
        environment = {"PATH": f"{bin_dir}:/usr/bin:/bin", "FIXTURE_ROOT": str(self.root),
                       "HOME": str(self.root), "GIT_CONFIG_NOSYSTEM": "1",
                       "GIT_CONFIG_GLOBAL": str(self.root / "gitconfig"),
                       "GIT_AUTHOR_NAME": "Fixture", "GIT_AUTHOR_EMAIL": "fixture@example.invalid",
                       "GIT_COMMITTER_NAME": "Fixture", "GIT_COMMITTER_EMAIL": "fixture@example.invalid"}
        # Nothing from an enclosing Git hook or session reaches the fixture's repositories.
        inherited = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
        environ = patch.dict(os.environ, {**inherited, **environment}, clear=True)
        environ.start()
        self.addCleanup(environ.stop)
        self.sleeps = []
        sleeper = patch.object(land, "sleep", self.sleeps.append)
        sleeper.start()
        self.addCleanup(sleeper.stop)

        self.git(self.root, "init", "-q", "--bare", "-b", "main", str(self.origin))
        self.git(self.root, "clone", "-q", str(self.origin), str(self.repo))
        (self.repo / ".gitignore").write_text("/.worktrees/\n")
        (self.repo / "scripts").mkdir()
        status = self.repo / "scripts/gh-pr-status"
        status.write_text(FAKE_STATUS)
        status.chmod(0o755)
        (self.repo / "shared.txt").write_text("one\n")
        self.commit("baseline")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "-c", "feature")
        (self.repo / "feature.txt").write_text("feature\n")
        self.commit("feat: add a feature\n\nWhy it matters.\n\n"
                    "Co-Authored-By: Claude Opus <noreply@anthropic.com>")
        self.git(self.repo, "push", "-q", "-u", "origin", "feature")
        self.pr()
        self.status({})

    def git(self, where, *args):
        return subprocess.run(["git", "-C", str(where), *args], check=True, capture_output=True,
                              text=True).stdout.strip()

    def commit(self, message, where=None):
        where = where or self.repo
        self.git(where, "add", "-A")
        self.git(where, "commit", "-q", "--allow-empty", "-m", message)
        return self.git(where, "rev-parse", "HEAD")

    def pr(self, **changes):
        pr = {"number": 7, "title": "Add a feature", "state": "open", "merged": False, "draft": False,
              "mergeable_state": "clean", "head": {"ref": "feature", "repo": {"full_name": "o/r"}},
              "base": {"ref": "main", "repo": {"full_name": "o/r"}}}
        pr.update(changes)
        (self.root / "pr.json").write_text(json.dumps(pr))

    def status(self, *answers):
        (self.root / "status.json").write_text(json.dumps(list(answers)))

    def issues(self, **issues):
        """GitHub's issues: issues(i12="its title")."""
        (self.root / "issues.json").write_text(json.dumps({
            number[1:]: {"number": int(number[1:]), "title": title} if isinstance(title, str) else title
            for number, title in issues.items()}))

    def gh_calls(self, text):
        return [call for line in (self.root / "gh-calls").read_text().splitlines()
                if text in " ".join(call := json.loads(line))]

    def write_protocol(self, where, protocol, proven, recordings):
        (where / "src/terminal/ipc").mkdir(parents=True, exist_ok=True)
        (where / "src/terminal/ipc.rs").write_text(
            f"pub const PROTOCOL_VERSION: u16 = {protocol};\n")
        clients = [f"const C{index}: OlderClient = OlderClient {{\n    proven_at: {value},\n}};\n"
                   for index, value in enumerate(proven)]
        # Leave stable context between the proof main updates and an added client.
        separator = "\nconst OTHER_VERSIONS: &[u16] = &[\n" + "".join(
            f"    {version},\n" for version in range(8)) + "];\n\n"
        (where / "src/terminal/ipc/older_clients.rs").write_text(
            clients[0] + separator + "".join(clients[1:]))
        (where / "tests/fixtures/wire-formats").mkdir(parents=True, exist_ok=True)
        for recording in recordings:
            (where / f"tests/fixtures/wire-formats/{recording}.json").write_text("")
        self.commit(f"test: record protocol {protocol} and older-client proofs", where)

    def protocol_feature(self):
        self.git(self.repo, "switch", "-q", "main")
        self.write_protocol(self.repo, 5, [5], [5])
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "merge", "-q", "--no-edit", "main")
        self.write_protocol(self.repo, 5, [5, 5], [5])
        self.git(self.repo, "push", "-q", "origin", "feature")

    def advance_main(self, path="shared.txt", text="two\n", protocol=None):
        """Land an unrelated or conflicting change on origin's main."""
        other = self.root / "other"
        if not other.exists():
            self.git(self.root, "clone", "-q", str(self.origin), str(other))
        self.git(other, "pull", "-q", "origin", "main")
        if protocol is None:
            (other / path).write_text(text)
            self.commit("chore: move main", other)
        else:
            self.write_protocol(other, *protocol)
        self.git(other, "push", "-q", "origin", "main")

    def run_land(self, *args):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            status = land.main(["7", "-R", "o/r", *args], root=self.repo)
        self.output = out.getvalue() + err.getvalue()
        return status

    def merged(self):
        path = self.root / "merged.json"
        return json.loads(path.read_text()) if path.exists() else None

    def remote_head(self):
        return self.git(self.origin, "rev-parse", "refs/heads/feature")

    def test_green_head_lands_pinned_with_clean_message_and_no_push(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")  # Behind main, but no conflict: not re-synced.
        self.assertEqual(self.run_land(), 0, self.output)
        merged = self.merged()
        self.assertEqual(merged["sha"], head)
        self.assertEqual(merged["merge_method"], "squash")
        self.assertEqual(merged["commit_title"], "Add a feature (#7)")
        self.assertEqual(merged["commit_message"], "* feat: add a feature\n\nWhy it matters.")
        self.assertEqual(self.remote_head(), head)
        self.assertIn("landed #7", self.output)

    def runs(self, *answers):
        """What each read of the head's workflow runs returns, the last repeated."""
        (self.root / "runs.json").write_text(json.dumps(list(answers)))

    @staticmethod
    def workflow_run(name, status="completed", conclusion="success", number=1, branch="feature", title="A change (into main)",
                     repository=1):
        return {"id": number, "workflow_id": sum(map(ord, name)), "name": title, "run_number": number, "status": status,
                "updated_at": "2026-01-01T00:10:00Z",
                "conclusion": conclusion, "head_branch": branch, "display_title": title,
                "head_repository": repository and {"id": repository},
                "path": f".github/workflows/{name.lower().replace(' ', '-')}.yml"}

    def test_a_workflow_with_no_check_yet_is_waited_for(self):
        # Its run stays pending while the push it supersedes is still ending,
        # and until it starts a job GitHub lists no check for it.
        scripts = self.workflow_run("Script contracts", number=2)
        self.runs([scripts, self.workflow_run("Rust", "pending", None)], {},
                  [scripts, self.workflow_run("Rust", "in_progress", None)],
                  [scripts, self.workflow_run("Rust", "completed", None)], [scripts, self.workflow_run("Rust")])
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(len(self.sleeps), 4)
        self.assertIn("waiting for .github/workflows/rust.yml", self.output)
        self.assertIsNotNone(self.merged())

    def test_a_workflow_that_ended_without_passing_or_a_check_is_refused(self):
        for conclusion in ("failure", "cancelled", "startup_failure", "timed_out"):
            with self.subTest(conclusion=conclusion):
                self.runs([self.workflow_run("Script contracts", number=2), self.workflow_run("Rust", conclusion=conclusion)])
                self.assertEqual(self.run_land(), land.CI_FAILED, self.output)
                self.assertIn(".github/workflows/rust.yml", self.output)
                self.assertIsNone(self.merged())

    def cancelled_check(self, run, name="Rust cli", conclusion="CANCELLED", status="COMPLETED", repository="o/r"):
        return {"__typename": "CheckRun", "name": name, "status": status, "conclusion": conclusion,
                "detailsUrl": f"https://github.com/{repository}/actions/runs/{run}/job/{run}0"}

    def jobs(self, **runs):
        """The jobs of runs, by `run_ID`: each (name, conclusion, the minute it started)."""
        (self.root / "jobs.json").write_text(json.dumps({key.removeprefix("run_"): {"jobs": [
            {"name": name, "conclusion": conclusion, "started_at": f"2026-01-01T00:{minute:02}:00Z",
             "steps": [{"name": step, "conclusion": "success"} for step in ("Build and lint", "Test")]}
            for name, conclusion, minute in jobs]} for key, jobs in runs.items()}))

    def cancelled(self, *newer, checks=(), number=1, **answer):
        """A Rust run cancelled ten minutes past, listed beside the runs NEWER."""
        self.status({"ci": "FAILURE", "checks": [self.cancelled_check(number), *checks], **answer})
        self.runs([self.workflow_run("Rust", conclusion="cancelled", number=number), *newer])

    def assert_refused(self, *args):
        self.assertEqual(self.run_land(*args), land.CI_FAILED, self.output)
        self.assertIsNone(self.merged())

    def assert_waits(self, why):
        clock = iter(range(0, 100000, 1000))
        with patch.object(land.time, "time", lambda: next(clock)):
            self.assertEqual(self.run_land("--timeout", "1"), land.TIMED_OUT, self.output)
        self.assertIn(why, self.output)
        self.assertIsNone(self.merged())

    def test_a_cancelled_check_is_ignored_once_a_newer_run_passed(self):
        self.jobs(run_1=[("Rust cli", "cancelled", 9), ("Rust editor", "success", 1)],
                  run_2=[("Rust cli", "success", 10), ("Rust editor", "success", 11)])
        self.cancelled(self.workflow_run("Rust", number=2), checks=[self.cancelled_check(1, "Rust editor", "SUCCESS")])
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIsNotNone(self.merged())

    def test_of_two_runs_started_at_once_either_may_be_the_cancelled_one(self):
        # The passing run has the lower number, and began once the other ended.
        self.jobs(run_1=[("Rust cli", "success", 10), ("Rust editor", "skipped", 9)])
        self.cancelled(self.workflow_run("Rust"), number=2)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_two_runs_started_at_once_are_told_apart_without_a_check_too(self):
        self.jobs(run_1=[("Rust cli", "success", 10)])
        self.runs([self.workflow_run("Rust"), self.workflow_run("Rust", conclusion="cancelled", number=2)])
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_run_that_passed_before_the_cancelled_one_ended_is_not_newer(self):
        for number, other in ((1, 2), (2, 1)):
            with self.subTest(cancelled=number):
                self.jobs(**{f"run_{other}": [("Rust cli", "success", 9), ("Rust editor", "success", 11)]})
                self.cancelled(self.workflow_run("Rust", number=other), number=number)
                self.assert_refused()

    def test_a_cancelled_check_without_a_newer_run_that_passed_is_refused(self):
        passes = [("Rust cli", "success", 10)]
        self.jobs(run_2=passes, run_3=passes)
        for newer in ([], [self.workflow_run("Script contracts", number=2)],
                      [self.workflow_run("Rust", number=2, branch="another")],
                      [self.workflow_run("Rust", number=2, repository=2)],
                      [self.workflow_run("Rust", number=2, repository=None)],
                      [self.workflow_run("Rust", number=2, title="A change (into dev)")],
                      [self.workflow_run("Rust", number=2, title="A change (into main) (into dev)")],
                      [self.workflow_run("Rust", number=2, title="A change")],
                      *([self.workflow_run("Rust", number=2, conclusion=conclusion)] for conclusion in (
                          "failure", "cancelled", "timed_out", "skipped", "neutral", "action_required")),
                      # A failure counts whatever ran after it.
                      [self.workflow_run("Rust", number=2, conclusion="failure"), self.workflow_run("Rust", number=3)]):
            with self.subTest(newer=[(run["path"], run["conclusion"], run["display_title"]) for run in newer]):
                self.cancelled(*newer)
                self.assert_refused()

    def test_a_newer_run_that_has_not_ended_is_waited_for(self):
        self.jobs(run_2=[("Rust cli", "success", 10)])
        for status in ("queued", "in_progress", "pending"):
            with self.subTest(status=status):
                self.cancelled(self.workflow_run("Rust", status, None, number=2))
                self.assert_waits("waiting for .github/workflows/rust.yml")
        # A check still listed as running outlasts a run that reads as passed.
        self.cancelled(self.workflow_run("Rust", number=2),
                       checks=[self.cancelled_check(2, conclusion=None, status="IN_PROGRESS")])
        self.assert_waits("checks running")

    def failed_run(self, *newer, failures=("Rust cli",), checks=(), **run):
        """A Rust run whose jobs FAILURES failed ten minutes past, listed beside the runs NEWER."""
        self.status({"ci": "FAILURE", "checks": [*(self.cancelled_check(1, name, "FAILURE") for name in failures), *checks]})
        self.runs([self.workflow_run("Rust", conclusion="failure", **run), *newer])

    def test_a_failed_check_is_set_aside_once_its_job_passed_in_a_newer_run(self):
        # As when main is repaired and the pull request is closed and reopened.
        newer = self.workflow_run("Rust", number=2)
        for others in ([("Rust editor", "success", 1)], [("Rust editor", "cancelled", 1)]):
            with self.subTest(others=others):
                self.jobs(run_1=[("Rust cli", "failure", 1), *others],
                          run_2=[("Rust cli", "success", 10), ("Rust editor", "success", 11)])
                self.failed_run(newer)
                for args in (("--dry-run",), ()):
                    self.assertEqual(self.run_land(*args), 0, self.output)
                    self.assertIn("Rust cli failed in run 1 and passed in the newer run 2, so the failure is set aside",
                                  self.output)
                self.assertIsNotNone(self.merged())
                (self.root / "merged.json").unlink()

    def test_a_failure_stays_in_force_without_a_newer_run_of_its_workflow_that_ended_well(self):
        passes = [("Rust cli", "success", 10)]
        self.jobs(run_1=[("Rust cli", "failure", 1)], run_2=passes, run_3=passes)
        for newer in ([], [self.workflow_run("Script contracts", number=2)],
                      [self.workflow_run("Rust", number=2, branch="another")],
                      [self.workflow_run("Rust", number=2, repository=2)],
                      [self.workflow_run("Rust", number=2, title="A change (into dev)")],
                      [self.workflow_run("Rust", number=2, title="A change")],
                      *([self.workflow_run("Rust", status, None, number=2)] for status in ("queued", "in_progress", "pending")),
                      *([self.workflow_run("Rust", number=2, conclusion=conclusion)] for conclusion in (
                          "failure", "cancelled", "timed_out", "skipped", "neutral", "action_required"))):
            with self.subTest(newer=[(run["path"], run["status"], run["conclusion"], run["display_title"]) for run in newer]):
                self.failed_run(*newer)
                self.assert_refused()
                self.assertIn("Rust cli; .github/workflows/rust.yml (failed, and no newer run into main", self.output)
        for title in ("A change (into dev)", "A change"):  # The failure was of a merge into another branch.
            with self.subTest(failed=title):
                self.failed_run(self.workflow_run("Rust", number=2), title=title)
                self.assert_refused()

    def test_a_failure_stays_in_force_unless_the_job_of_its_name_passed_after_it(self):
        failure = ("Rust cli", "failure", 1)
        for listed, newer in (([failure], [("Rust cli", "skipped", 10), ("Rust editor", "success", 10)]),
                              ([failure], [("Rust cli", "neutral", 10), ("Rust editor", "success", 10)]),
                              ([failure], [("Rust all", "success", 10)]), ([failure], []),
                              ([failure], [("Rust cli", "success", 9)]),  # It began before the other had ended.
                              ([failure, ("Rust editor", "failure", 1)], [("Rust cli", "success", 10)]),
                              ([failure, ("Rust editor", "timed_out", 1)],
                               [("Rust cli", "success", 10), ("Rust editor", "success", 10)]),
                              ([failure], [("Rust cli", "success", 10)] * 100)):
            with self.subTest(listed=listed, newer=newer[:2]):
                self.jobs(run_1=listed, run_2=newer)
                self.failed_run(self.workflow_run("Rust", number=2))
                self.assert_refused()

    def test_each_failed_check_needs_its_own_job_to_have_passed(self):
        passing = self.workflow_run("Rust", number=2)
        self.jobs(run_1=[("Rust cli", "failure", 1), ("Rust editor", "failure", 1)],
                  run_2=[("Rust cli", "success", 10), ("Rust editor", "success", 10)])
        self.failed_run(passing, failures=("Rust editor", "Rust cli"))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("Rust cli and Rust editor failed in run 1", self.output)
        # A check that failed counts though its run no longer lists the job as failed.
        self.jobs(run_1=[("Rust cli", "failure", 1)], run_2=[("Rust cli", "success", 10)])
        self.failed_run(passing, failures=("Rust editor", "Rust cli"))
        self.assert_refused()

    def test_a_failure_set_aside_hides_no_other_run(self):
        self.jobs(run_1=[("Rust cli", "failure", 1)], run_2=[("Rust cli", "success", 10)], run_3=[("Rust cli", "failure", 20)],
                  run_4=[("Suites", "failure", 1)])
        newer = self.workflow_run("Rust", number=2)
        failed = self.workflow_run("Rust", number=3, conclusion="failure")
        for other, why in ((failed | {"updated_at": "2026-01-01T00:30:00Z"}, None),
                           (failed, None),  # It ended before the older run began its jobs.
                           (self.workflow_run("Script contracts", number=4, conclusion="failure"), None),
                           (self.workflow_run("Rust", "queued", None, number=3), "waiting for .github/workflows/rust.yml"),
                           (self.workflow_run("Pages", "queued", None, number=4), "waiting for .github/workflows/pages.yml")):
            with self.subTest(other=(other["path"], other["conclusion"])):
                self.failed_run(newer, other)
                self.assert_waits(why) if why else self.assert_refused()

    def test_a_failed_run_started_again_is_judged_by_how_it_ends(self):
        # The checks may still show the failure when the run no longer does.
        self.jobs(run_1=[("Rust cli", "failure", 1)], run_2=[("Rust cli", "success", 10)])
        for conclusion, why in ((None, "waiting for .github/workflows/rust.yml"), ("success", "checks running")):
            with self.subTest(conclusion=conclusion):
                self.failed_run()
                self.runs([self.workflow_run("Rust", conclusion=conclusion), self.workflow_run("Rust", number=2)])
                self.assert_waits(why)

    def test_a_check_that_ended_otherwise_is_never_ignored(self):
        self.jobs(run_2=[("Rust cli", "success", 10)])
        passing = self.workflow_run("Rust", number=2)
        for check in (*(self.cancelled_check(1, "Rust editor", conclusion) for conclusion in (
                          "FAILURE", "TIMED_OUT", "ACTION_REQUIRED", "STARTUP_FAILURE", "STALE", "UNHEARD_OF")),
                      {"__typename": "StatusContext", "context": "outside", "state": "FAILURE"}):
            with self.subTest(check=check):
                self.cancelled(passing, checks=[check])
                self.assert_refused()

    def test_a_cancelled_run_in_which_a_job_failed_needs_that_job_to_have_passed(self):
        self.jobs(run_1=[("Rust cli", "cancelled", 1), ("Rust editor", "failure", 1)],
                  run_2=[("Rust cli", "success", 10), ("Rust editor", "success", 10)])
        self.cancelled(self.workflow_run("Rust", number=2), checks=[self.cancelled_check(1, "Rust editor", "FAILURE")])
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("Rust editor failed in run 1", self.output)
        # The checks listed may be from before it was started again.
        for conclusion in ("failure", "timed_out", None):
            with self.subTest(conclusion=conclusion):
                self.jobs(run_1=[("Rust cli", "cancelled", 1), ("Rust editor", conclusion, 1)],
                          run_2=[("Rust cli", "success", 10)])
                self.cancelled(self.workflow_run("Rust", number=2))
                self.assert_refused()

    def test_every_workflow_of_pull_requests_names_the_base_of_its_runs(self):
        for path in sorted((ROOT / ".github/workflows").glob("*.yml")):
            text = path.read_text()
            if re.search(r"^  pull_request:", text, re.MULTILINE):
                with self.subTest(workflow=path.name):
                    self.assertIn("\nrun-name: ${{ github.base_ref && format('{0} (into {1})', "
                                  "github.event.pull_request.title, github.base_ref) }}\n", text)

    def test_a_job_name_two_workflows_share_is_judged_in_each(self):
        self.jobs(run_3=[("Suites", "success", 10)], run_4=[("Suites", "success", 10)])
        more = self.workflow_run("Script contracts more", conclusion="cancelled", number=2)
        rerun = self.workflow_run("Script contracts more", number=4)
        for runs, status in (([more], land.CI_FAILED), ([more, rerun], 0)):
            with self.subTest(runs=len(runs)):
                self.status({"ci": "FAILURE", "checks": [self.cancelled_check(2, "Suites"), self.cancelled_check(1, "Suites")]})
                self.runs([self.workflow_run("Script contracts", conclusion="cancelled"),
                           self.workflow_run("Script contracts", number=3), self.workflow_run("Rust", number=5), *runs])
                self.assertEqual(self.run_land(), status, self.output)

    def test_a_cancelled_job_the_newer_run_left_out_counts_only_if_all_of_it_passed(self):
        for jobs in ([("Rust all", "success", 10)], [("Rust cli", "skipped", 10), ("Rust editor", "success", 10)]):
            for conclusion, status in (("failure", land.CI_FAILED), ("cancelled", land.CI_FAILED), ("success", 0)):
                with self.subTest(jobs=jobs, conclusion=conclusion):
                    self.jobs(run_2=jobs)
                    self.cancelled(self.workflow_run("Rust", number=2, conclusion=conclusion))
                    self.assertEqual(self.run_land("--dry-run"), status, self.output)
        self.jobs(run_2=[("Rust cli", "skipped", 10)])  # It ran nothing at all.
        self.cancelled(self.workflow_run("Rust", number=2))
        self.assert_refused()

    def test_a_cancelled_check_is_refused_where_the_lists_cannot_be_trusted(self):
        job, passing = ("Rust cli", "success", 10), self.workflow_run("Rust", number=2)
        self.jobs(run_2=[job] * 100)
        self.cancelled(passing)
        self.assert_refused()
        self.jobs(run_2=[job])
        for answer in ({"complete": False}, {"ci": "ERROR"}):
            with self.subTest(answer=answer):
                self.cancelled(passing, **answer)
                self.assert_refused()
        for run in (9, "1/attempts/1"):  # Of no run listed for the head.
            with self.subTest(run=run):
                self.cancelled(passing, checks=[self.cancelled_check(run)])
                self.assert_refused()
        self.cancelled(passing, checks=[self.cancelled_check(1, repository="else/where")])
        self.assert_refused()
        self.cancelled(passing, *(self.workflow_run("Rust", number=number) for number in range(3, 101)))
        self.assert_refused()
        self.cancelled(passing)
        for unread in ({"Retry-After": "60"}, "not JSON"):
            with self.subTest(unread=unread):
                self.runs(unread)
                self.assert_refused()
                self.assertIn("could not be read", self.output)

    def test_a_cancelled_run_started_again_is_judged_by_how_it_ends(self):
        # The checks may still show it cancelled when the runs no longer do.
        self.jobs(run_2=[("Rust cli", "success", 10)])
        for conclusion, why in ((None, "waiting for .github/workflows/rust.yml"), ("success", "checks running"), ("failure", None)):
            with self.subTest(conclusion=conclusion):
                self.cancelled()
                self.runs([self.workflow_run("Rust", conclusion=conclusion), self.workflow_run("Rust", number=2)])
                self.assert_waits(why) if why else self.assert_refused()

    def test_a_later_run_of_a_workflow_on_the_head_supersedes_an_earlier_one(self):
        self.runs([self.workflow_run("Rust", number=2), self.workflow_run("Rust", conclusion="cancelled")])
        self.assertEqual(self.run_land(), 0, self.output)

    def test_another_branch_at_the_head_hides_no_run(self):
        self.runs([self.workflow_run("Rust", conclusion="failure"), self.workflow_run("Rust", number=2, branch="other")])
        self.assertEqual(self.run_land(), land.CI_FAILED, self.output)

    def test_a_refused_read_of_the_runs_is_repeated_no_sooner_than_github_allows(self):
        now = int(time.time())
        for headers, wait in (({}, land.REFRESH), ({"Retry-After": 900}, 900),
                              ({"X-RateLimit-Remaining": 0, "X-RateLimit-Reset": now + 1500}, 1500)):
            with self.subTest(headers=headers):
                self.sleeps.clear()
                self.runs(headers, [])
                self.assertEqual(self.run_land(), 0, self.output)
                self.assertIn("could not be read", self.output)
                self.assertEqual(len(self.sleeps), 1)
                self.assertAlmostEqual(self.sleeps[0], wait, delta=60)

    def test_an_answer_without_the_runs_is_asked_for_again(self):
        self.runs("not JSON", '{"workflow_runs": null}', "{}", [])
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(len(self.sleeps), 3)

    def test_a_read_github_holds_past_the_deadline_is_left_for_another_run(self):
        for hold in (7200, 3660):
            self.runs({"Retry-After": hold}, [])
            self.assertEqual(self.run_land(), land.TIMED_OUT, self.output)
            self.assertEqual(self.sleeps, [])

    def test_the_deadline_gets_a_last_look(self):
        with patch.object(land.time, "time", lambda now=time.time: now() + sum(self.sleeps)):
            self.runs([self.workflow_run("Rust", "in_progress", None)], [])
            self.assertEqual(self.run_land("--timeout", "1"), 0, self.output)
            self.assertEqual(len(self.sleeps), 1)
            self.assertLess(self.sleeps[0], 65)

    def test_a_dry_run_says_which_workflow_is_still_to_finish(self):
        self.runs([self.workflow_run("Rust", "queued", None)])
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("waiting for .github/workflows/rust.yml", self.output)

    def evidence_task(self, name, sides, host="buildhost", built=None):
        """sides: each side's checkout HEAD; built: the commit a side was
        built from where it differs, a snapshot of uncommitted changes."""
        task = self.root / ".local/state/cev" / name
        (task / "shots").mkdir(parents=True)
        (task / "sources.tsv").write_text("".join(
            f"{side}\t/checkout/{side}\t{head}\t{(built or {}).get(side, head)}\n"
            for side, head in sides.items()))
        if host:
            (task / "host").write_text(host + "\n")
        return task

    def test_landing_cleans_the_prs_native_evidence_tasks_and_no_others(self):
        base = self.git(self.repo, "rev-parse", "main")
        head = self.remote_head()
        self.git(self.repo, "switch", "-q", "-c", "follow-up")
        follow_up = self.commit("feat: build on the feature")
        self.git(self.repo, "switch", "-q", "feature")
        script = self.repo / "scripts/native-evidence-remote"
        script.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >> "$FIXTURE_ROOT/evidence-calls"\n'
                          'case $4 in */busy) echo "task busy has a session running" >&2; exit 75 ;; esac\n')
        script.chmod(0o755)
        landed = self.evidence_task("landed", {"before": base, "after": head})
        busy = self.evidence_task("busy", {"after": head})
        # A comparison with a branch still in progress, one never built from
        # the PR, and one that does not say its host.
        self.evidence_task("stacked", {"before": head, "after": follow_up})
        self.evidence_task("other", {"before": base, "after": base})
        self.evidence_task("hostless", {"after": head}, host=None)
        # Built from uncommitted changes on the PR's head, which never land.
        snapshot = self.git(self.repo, "commit-tree", f"{head}^{{tree}}", "-p", head, "-m", "snapshot")
        self.evidence_task("dirty", {"before": base, "after": head}, built={"after": snapshot})
        self.assertEqual(self.run_land(), 0, self.output)
        calls = (self.root / "evidence-calls").read_text().splitlines()
        self.assertEqual(calls, [f"--remote buildhost --task {busy} clean --if-idle",
                                 f"--remote buildhost --task {landed} clean --if-idle"])
        self.assertIn("cleaned native-evidence task landed from buildhost", self.output)
        self.assertIn("left native-evidence task busy on buildhost: task busy has a session running",
                      self.output)

    def test_expected_head_refuses_a_push_since_review_before_checking_ci(self):
        reviewed = self.remote_head()
        current = self.commit("follow-up after review")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land("--expect-head", reviewed), land.HEAD_MOVED, self.output)
        self.assertIn(reviewed[:12], self.output)
        self.assertIn(current[:12], self.output)
        self.assertFalse((self.root / "status-calls").exists())
        self.assertIsNone(self.merged())

    def test_expected_head_stays_fixed_when_github_reports_a_conflict(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        self.status({"mergeable": "CONFLICTING", "dirty": True}, {})
        self.assertEqual(self.run_land("--expect-head", head), 0, self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertEqual(self.merge_attempts(), [head])

    def test_expected_head_stays_fixed_when_main_moves_during_the_merge(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED, "dirty": True}]))
        self.assertEqual(self.run_land("--expect-head", head), 0, self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertEqual(self.merge_attempts(), [head, head])

    def squash_onto_moved_main(self):
        """Squash with `reset --soft` onto a main that moved since the branch began.

        The index keeps the branch's older tree, so the one commit also carries
        the older copy of everything main changed meanwhile (#3875).
        """
        self.advance_main("shared.txt", "two\n")
        self.advance_main("added.txt", "main's new file\n")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "reset", "-q", "--soft", "origin/main")
        self.commit("feat: add a feature")
        self.git(self.repo, "push", "-q", "-f", "origin", "feature")

    def test_a_branch_squashed_onto_a_moved_main_is_refused_for_what_it_reverts(self):
        self.squash_onto_moved_main()
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("would undo work already on main", self.output)
        self.assertIn("shared.txt returns to its content before", self.output)
        self.assertIn("(chore: move main)", self.output)
        self.assertIn("added.txt is deleted", self.output)
        self.assertNotIn("feature.txt", self.output)
        self.assertIsNone(self.merged())
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)

    def test_an_intended_revert_lands_with_allow_restore(self):
        self.squash_onto_moved_main()
        head = self.remote_head()
        self.assertEqual(self.run_land("--allow-restore"), 0, self.output)
        self.assertEqual(self.merged()["sha"], head)

    def lines(self, changed=None):
        return "".join(changed.get(n, f"line {n}\n") if changed else f"line {n}\n" for n in range(1, 13))

    def test_a_stale_squash_that_also_edits_a_file_main_changed_is_refused(self):
        # The branch starts after a long file exists, then main edits its top.
        self.advance_main("long.txt", self.lines())
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.advance_main("long.txt", self.lines({2: "main's line 2\n"}))
        # The PR edits the bottom of its older copy, then squashes onto the moved main.
        (self.repo / "long.txt").write_text(self.lines({11: "feature's line 11\n"}))
        self.commit("feat: edit the bottom")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "reset", "-q", "--soft", "origin/main")
        self.commit("feat: edit the bottom")
        self.git(self.repo, "push", "-q", "-f", "origin", "feature")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_a_change_main_took_out_again_is_not_missing(self):
        self.advance_main("long.txt", self.lines())
        self.advance_main("long.txt", self.lines({6: "line 6\nadded then removed\n"}))
        self.advance_main("long.txt", self.lines())
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        (self.repo / "long.txt").write_text(self.lines({11: "feature's line 11\n"}))
        self.commit("feat: edit the bottom")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_restoring_an_old_replacement_after_main_edits_it_again_is_refused(self):
        self.squash_stale("long.txt", self.lines(), self.lines({2: "first replacement\n"}),
                          self.lines({11: "feature's line 11\n"}),
                          later=self.lines({2: "second replacement\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_a_single_replacement_is_detected_after_main_changes_its_context(self):
        self.squash_stale("long.txt", self.lines(), self.lines({2: "main's line 2\n"}),
                          self.lines({1: "feature heading\n", 3: "main's line 3\n"}),
                          later=self.lines({2: "main's line 2\n", 3: "main's line 3\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)
        self.assertIsNone(self.merged())

    def test_removing_a_single_replacement_and_reusing_its_old_text_elsewhere_lands(self):
        before = self.lines()
        after = self.lines({2: "main's line 2\n"})
        later = self.lines({2: "main's line 2\n", 3: "main's line 3\n"})
        branch = self.lines({2: "feature's line 2\n", 3: "main's line 3\n",
                             10: "line 2\n"})
        self.squash_stale("long.txt", before, after, branch, later=later)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_later_edit_does_not_hide_a_dropped_replacement_hunk(self):
        self.squash_stale("long.txt", self.lines(), self.lines({2: "first replacement\n", 11: "retained\n"}),
                          self.lines({10: "feature edit\n", 11: "retained\n"}),
                          later=self.lines({2: "second replacement\n", 11: "retained\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_restoring_a_hunk_and_a_later_adjacent_edit_is_refused(self):
        self.squash_stale("long.txt", self.lines(), self.lines({2: "first replacement\n", 11: "retained\n"}),
                          self.lines({10: "feature edit\n", 11: "retained\n"}),
                          later=self.lines({2: "second replacement\n", 3: "new line 3\n", 11: "retained\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def squash_stale(self, path, before, after, branch, *, later=None):
        """Main writes BEFORE, AFTER and optionally LATER to PATH.

        The branch starts at BEFORE and writes BRANCH, then squashes onto main.
        """
        self.advance_main(path, before)
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.advance_main(path, after)
        if later is not None:
            self.advance_main(path, later)
        (self.repo / path).write_text(branch)
        self.commit("feat: edit the file")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "reset", "-q", "--soft", "origin/main")
        self.commit("feat: edit the file")
        self.git(self.repo, "push", "-q", "-f", "origin", "feature")

    TOP = "fn a() {\n    if x {\n    }\n}\n\n"
    B = "fn b() {\n    done()\n}\n\n"
    C = "fn c() {\n    if y {\n    }\n}\n\n"
    BOTTOM = "/// The end.\nfn z() {}\n"

    def test_an_addition_whose_context_recurs_below_it_is_not_missing(self):
        # Main adds `b` between `a` and the doc comment (#6934). The branch then
        # adds `c` below it, which ends as `a` does, so main's addition would
        # apply again under `c` though the branch keeps every line of it.
        self.advance_main("code.rs", self.TOP + self.BOTTOM)
        self.advance_main("code.rs", self.TOP + self.B + self.BOTTOM)
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        (self.repo / "code.rs").write_text(self.TOP + self.B + self.C + self.BOTTOM)
        self.commit("feat: add c")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_dropped_addition_whose_context_recurs_is_still_refused(self):
        self.squash_stale("code.rs", self.TOP + self.BOTTOM, self.TOP + self.B + self.BOTTOM,
                          self.TOP + self.C + self.BOTTOM)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("code.rs lacks", self.output)

    def test_a_branch_that_keeps_one_hunk_and_drops_another_is_refused(self):
        self.squash_stale("long.txt", self.lines(),
                          self.lines({2: "line 2\nmain's addition\n", 11: "main's line 11\n"}),
                          self.lines({10: "feature's line 10\n", 11: "main's line 11\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)
        self.assertIsNone(self.merged())

    def test_removing_lines_from_another_hunk_does_not_implicate_a_retained_addition(self):
        before = self.TOP + self.BOTTOM + self.lines()
        after = self.TOP + self.B + self.BOTTOM + self.lines({11: "main's line 11\n"})
        branch = self.TOP + self.B + self.C + self.BOTTOM + self.lines({11: "feature's line 11\n"})
        self.squash_stale("code.rs", before, after, branch)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_branch_that_restores_a_deletion_but_keeps_another_hunk_is_refused(self):
        self.squash_stale("long.txt", self.lines(),
                          self.lines({2: "", 11: "main's line 11\n"}),
                          self.lines({10: "feature's line 10\n", 11: "main's line 11\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_reusing_deleted_text_in_a_new_block_is_not_a_restore(self):
        tail = "tail 1\ntail 2\ntail 3\n"
        after = self.lines({5: ""}) + tail + "main's last line\n"
        new_block = "".join(f"line {n}\n" for n in range(2, 9))
        self.squash_stale("long.txt", self.lines() + tail + "last line\n", after, after + new_block)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_new_block_at_the_deletion_gap_can_reuse_old_text(self):
        left = "shared a\nshared b\nshared c\n"
        right = "shared d\nshared e\nshared f\n"
        block = left + "old\n" + right
        after = ("first site\n" + left + right + self.lines({5: "retained\n"})
                 + "second site\n" + block + "end\n")
        before = after.replace(left + right, block, 1).replace("retained\n", "line 5\n")
        branch = after.replace(left + right, left + "new block\nold\nend new block\n" + right, 1)
        self.squash_stale("long.txt", before, after, branch)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_replacement_and_a_new_block_with_the_old_text_can_land_together(self):
        tail = "tail 1\ntail 2\ntail 3\n"
        after = self.lines({5: "main's line 5\n"}) + tail + "main's last line\n"
        branch = after.replace("main's line 5\n", "feature's line 5\n")
        new_block = "".join(f"line {n}\n" for n in range(2, 9))
        self.squash_stale("long.txt", self.lines() + tail + "last line\n", after, branch + new_block)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_an_adjacent_new_block_can_reuse_old_text(self):
        block = "shared a\nshared b\nshared c\nold\nshared d\nshared e\nshared f\n"
        before = "heading\noriginal block\n" + block + "end of block\n" + self.lines()
        after = before.replace("old\n", "current\n", 1).replace("line 5\n", "retained\n")
        branch = after.replace("original block\n", "new block\n" + block + "end of new block\noriginal block\n")
        self.squash_stale("long.txt", before, after, branch)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_an_adjacent_block_can_reuse_old_text_after_main_changes_its_context(self):
        block = "shared a\nshared b\nshared c\nold\nshared d\nshared e\nshared f\n"
        before = "heading\noriginal block\n" + block + "end of block\n" + self.lines()
        current = before.replace("old\n", "current\n").replace("line 5\n", "retained\n")
        later = current.replace("original block\nshared a\nshared b\nshared c\n",
                                "main heading\nmain a\nmain b\nmain c\n")
        branch = later.replace("main heading\n", "new block\n" + block + "end of new block\nfeature heading\n")
        self.squash_stale("long.txt", before, current, branch, later=later)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_repeated_old_block_on_main_does_not_hide_a_partial_restore(self):
        block = "shared a\nshared b\nshared c\nold\nshared d\nshared e\nshared f\n"
        before = "first block\n" + block + "second block\n" + block + self.lines()
        after = before.replace("old\n", "current\n", 1).replace("line 5\n", "retained\n")
        self.squash_stale("long.txt", before, after, after.replace("current\n", "old\n", 1))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_moving_the_stale_copy_of_a_replacement_is_refused(self):
        other = "".join(f"other line {n}\n" for n in range(30))
        self.squash_stale("long.txt", self.lines() + other,
                          self.lines({5: "main's line 5\n"}) + other, other + self.lines())
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_a_dropped_addition_repeated_elsewhere_in_the_file_is_still_refused(self):
        # `two` already logs as main's change makes `one` do, so the added line
        # with its context still appears in the stale copy, inside `two`.
        one = "fn one(v) {\n    check(v);\n    return v;\n}\n\n"
        logged = one.replace("check(v);\n", "check(v);\n    log(v);\n")
        two = logged.replace("one", "two")
        self.squash_stale("code.rs", self.lines() + one + two, self.lines() + logged + two,
                          self.lines({1: "feature's line 1\n"}) + one + two)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("code.rs lacks", self.output)

    def test_removing_one_file_of_a_recent_larger_change_lands(self):
        other = self.root / "other"
        self.git(self.root, "clone", "-q", str(self.origin), str(other))
        (other / "recent.txt").write_text("recent\n")
        (other / "shared.txt").write_text("two\n")
        self.commit("feat: add two things", other)
        self.git(other, "push", "-q", "origin", "main")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        (self.repo / "recent.txt").unlink()
        self.commit("chore: drop the recent file")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_refused_branch_is_not_pushed_even_when_asked_to_update(self):
        self.squash_onto_moved_main()
        self.advance_main("later.txt", "x\n")  # --update would otherwise merge this in and push.
        head = self.remote_head()
        self.assertEqual(self.run_land("--update"), land.REFUSED, self.output)
        self.assertEqual(self.remote_head(), head)

    def test_moving_a_file_main_recently_added_is_not_a_deletion(self):
        self.advance_main("added.txt", "main's new file\nwith enough lines\nto be recognised\n")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        (self.repo / "moved").mkdir()
        self.git(self.repo, "mv", "added.txt", "moved/added.txt")
        self.commit("refactor: move the new file")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_new_content_for_a_file_main_changed_is_not_a_restore(self):
        self.advance_main("shared.txt", "two\n")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        (self.repo / "shared.txt").write_text("three\n")
        (self.repo / "obsolete.txt").write_text("x\n")
        self.commit("feat: change shared")
        (self.repo / "obsolete.txt").unlink()
        self.commit("chore: drop a file this branch added")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_protocol_bump_on_main_after_ci_refuses_the_landing(self):
        self.protocol_feature()
        head = self.remote_head()
        original = land.wait_for_ci

        def main_moves_after_ci(*args):
            verdict = original(*args)
            self.advance_main(protocol=(6, [6], [5, 6]))
            return verdict

        with patch.object(land, "wait_for_ci", main_moves_after_ci):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fails the older-client check", self.output)
        self.assertIn("proven at protocol 5, not 6", self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertIsNone(self.merged())

    def test_a_current_protocol_lands(self):
        self.protocol_feature()
        head = self.remote_head()
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["sha"], head)
        self.assertEqual(self.remote_head(), head)

    def test_a_dry_run_reports_the_older_client_refusal(self):
        self.protocol_feature()
        self.advance_main(protocol=(6, [6], [5, 6]))
        head = self.remote_head()
        main = self.git(self.origin, "rev-parse", "refs/heads/main")
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.assertIn("fails the older-client check", self.output)
        self.assertIn("proven at protocol 5, not 6", self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertEqual(self.git(self.origin, "rev-parse", "refs/heads/main"), main)
        self.assertIsNone(self.merged())

    def test_waits_through_pending_and_unknown_checks(self):
        # One clock for the fake's reads and land-pr's waits, so each wait is
        # measured from the read it follows, however slowly the fake answers.
        now = 1_800_000_000
        self.enterContext(patch.dict(os.environ, {"FAKE_STATUS_NOW": str(now)}))
        self.enterContext(patch.object(land.time, "time", lambda: now))
        self.status({"ci": "PENDING"}, {"ci": None, "limitations": ["CI unknown"]},
                    {"ci": "SUCCESS", "checks": [{"__typename": "CheckRun", "name": "a",
                                                  "status": "IN_PROGRESS", "conclusion": None}]},
                    {"ci": "SUCCESS"})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(len(self.sleeps), 3)
        self.assertEqual(self.sleeps, [land.REFRESH + 1] * 3)

    def test_ci_failure_names_the_check_and_does_not_merge(self):
        self.status({"ci": "FAILURE", "checks": [{"__typename": "CheckRun", "name": "contracts",
                                                  "status": "COMPLETED", "conclusion": "FAILURE"}]})
        self.assertEqual(self.run_land(), land.CI_FAILED)
        self.assertIn("contracts", self.output)
        self.assertIsNone(self.merged())

    def test_timeout_when_ci_never_finishes(self):
        self.status({"ci": "PENDING"})
        clock = iter(range(0, 100000, 1000))
        with patch.object(land.time, "time", lambda: next(clock)):
            self.assertEqual(self.run_land("--timeout", "1"), land.TIMED_OUT)
        self.assertIsNone(self.merged())

    def test_head_moving_while_waiting_stops(self):
        self.status({"head": "a" * 40, "age": -1000}, {"head": "b" * 40, "age": 5})
        self.assertEqual(self.run_land(), land.HEAD_MOVED)
        self.assertEqual(len(self.sleeps), 1)  # The read from before this run was not trusted.
        self.assertIsNone(self.merged())

    def test_merge_refused_when_head_changed_under_it(self):
        original = land.merge

        def racing_merge(*args):
            (self.repo / "late.txt").write_text("late\n")
            self.git(self.repo, "switch", "-q", "--detach")
            other = self.commit("late push")
            self.git(self.repo, "push", "-q", "origin", f"{other}:refs/heads/feature")
            return original(*args)

        with patch.object(land, "merge", racing_merge):
            self.assertEqual(self.run_land(), land.HEAD_MOVED)

    def test_local_conflict_is_reported_without_pushing(self):
        (self.repo / "shared.txt").write_text("branch\n")
        self.commit("change shared")
        self.git(self.repo, "push", "-q", "origin", "feature")
        head = self.remote_head()
        self.advance_main()
        self.assertEqual(self.run_land(), land.CONFLICT)
        self.assertIn("shared.txt", self.output)
        self.assertEqual(self.remote_head(), head)

    def test_github_conflict_merges_main_in_privately_and_lands_that_head(self):
        old = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        self.pr(mergeable_state="dirty")
        self.assertEqual(self.run_land(), 0, self.output)
        new = self.remote_head()
        self.assertNotEqual(new, old)
        self.assertEqual(self.git(self.origin, "rev-parse", f"{new}^1"), old)  # A merge, not a rebase.
        self.assertEqual(self.merged()["sha"], new)
        self.assertNotIn("Merge origin/main", self.merged()["commit_message"])
        self.assertFalse((self.repo / ".worktrees/land-pr-7").exists())
        self.assertEqual(self.git(self.repo, "status", "--porcelain"), "")
        self.assertEqual(self.git(self.repo, "branch", "--show-current"), "feature")

    def test_update_on_request_and_plain_push_does_not_overwrite(self):
        self.advance_main("unrelated.txt", "x\n")
        original = land.push

        def raced(root, branch, commit):
            other = self.root / "racer"
            self.git(self.root, "clone", "-q", "-b", "feature", str(self.origin), str(other))
            self.commit("someone else's push", other)
            self.git(other, "push", "-q", "origin", "feature")
            return original(root, branch, commit)

        with patch.object(land, "push", raced):
            self.assertEqual(self.run_land("--update"), land.HEAD_MOVED)
        self.assertEqual(self.git(self.origin, "log", "-1", "--format=%s", "refs/heads/feature"),
                         "someone else's push")
        self.assertIsNone(self.merged())

    def test_conflict_reported_while_waiting_merges_main_again(self):
        self.advance_main("unrelated.txt", "x\n")
        self.status({"mergeable": "CONFLICTING", "dirty": True}, {})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.sleeps[:1], [land.REFRESH], self.output)
        self.assertEqual(self.git(self.origin, "rev-list", "--count", "--merges", "refs/heads/feature"), "1")

    def test_refusals(self):
        cases = [({"draft": True}, "draft"), ({"state": "closed"}, "closed"),
                 ({"merged": True}, "already merged"),
                 ({"head": {"ref": "feature", "repo": {"full_name": "fork/r"}}}, "another repository"),
                 ({"base": {"ref": "release", "repo": {"full_name": "o/r"}}}, "targets release")]
        for change, message in cases:
            with self.subTest(message):
                self.pr(**change)
                self.assertEqual(self.run_land(), land.REFUSED)
                self.assertIn(message, self.output)
        self.assertIsNone(self.merged())

    def test_refuses_dirty_or_unpushed_local_branch(self):
        (self.repo / "feature.txt").write_text("edited\n")
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("uncommitted", self.output)
        self.git(self.repo, "checkout", "--", "feature.txt")
        self.commit("local only")
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("commits the PR does not", self.output)
        self.assertIsNone(self.merged())

    def test_refuses_surviving_attribution_and_strips_known_forms(self):
        title, body = land.squash_message(3, "Title", [
            ("fix: a\n\nBody\n\n\n\nCo-authored-by: GPT-5 <x@openai.com>\n"
             "\U0001f916 Generated with [Claude Code](https://claude.com/claude-code)\n"
             "Co-Authored-By: Codex <c@example.com>\nGenerated-by: Claude Opus\n"
             "Assisted-by: Claude Opus 4\nMade with [Claude Code](https://example.com)\n"
             "Signed-off-by: GPT-5 <bot@example.com>", 1),
            ("Merge remote-tracking branch 'origin/main' into fix/a", 2),
            ("Merge origin/main into fix/a", 2),
            ("Merge branch 'other' into fix/a", 2),
            ("Merge origin/main into fix/a\n\nResolved the parser conflict by keeping both.", 2),
            ("feat: support Codex and Claude providers\n\n"
             "The snapshot fixture is generated by the codex CLI.\n"
             "Fixture transcripts generated with `claude --print`.\n"
             "Strip Co-Authored-By: Claude trailers from squash messages.\n\n"
             "Co-authored-by: Bob <bob@gptzero.dev>\nCo-authored-by: Ada <ada@example.com>", 1)])
        self.assertEqual(title, "Title (#3)")
        self.assertEqual(body, "* fix: a\n\nBody\n\n* Merge branch 'other' into fix/a\n\n"
                               "* Merge origin/main into fix/a\n\nResolved the parser conflict by keeping both.\n\n"
                               "* feat: support Codex and Claude providers\n\n"
                               "The snapshot fixture is generated by the codex CLI.\n"
                               "Fixture transcripts generated with `claude --print`.\n"
                               "Strip Co-Authored-By: Claude trailers from squash messages.\n\n"
                               "Co-authored-by: Bob <bob@gptzero.dev>\nCo-authored-by: Ada <ada@example.com>")
        kept = ("fix: b\n\nThe rollout file is\nwritten by Codex after each turn, so we read it lazily.\n"
                "Built with Codex in mind, the adapter now batches events.\n"
                "Drop the 'Generated with Claude Code' footer from squash messages.\n\n"
                "Reviewed-by: Ada <ada@example.com>, after testing with Claude")
        self.assertEqual(land.squash_message(3, "fix: drop footers", [(kept, 1)])[1], "* " + kept)
        self.assertEqual(land.squash_message(3, "T", [(
            "fix: c\n\nAI-Assisted: Claude\nCo-authored-by: Copilot <copilot@github.com>\n"
            "Generated by Claude 4.5\nCreated with OpenAI Codex", 1)])[1], "* fix: c")
        for title, message in [("Generated with Claude Code", "fix: a"),
                               ("Title", "fix: a\n\n> Co-authored-by: Claude <bot@example.com>")]:
            with self.subTest(title), self.assertRaises(land.Stop) as refused:
                land.squash_message(3, title, [(message, 1)])
            self.assertEqual(refused.exception.status, land.REFUSED)

    def test_dry_run_pushes_and_merges_nothing(self):
        self.advance_main("unrelated.txt", "x\n")
        head = self.remote_head()
        self.assertEqual(self.run_land("--dry-run", "--update"), 0, self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertIsNone(self.merged())
        self.assertIn("would push", self.output)
        self.assertIn("Add a feature (#7)", self.output)
        self.assertNotIn("noreply@anthropic.com", self.output)
        self.assertFalse((self.repo / ".worktrees/land-pr-7").exists())

    def test_concurrent_landing_of_the_same_pr_is_refused(self):
        with land.landing_lock(self.repo, "o/r", 7):
            self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("another landing", self.output)

    def test_repository_comes_from_origin_and_must_match_it(self):
        self.git(self.repo, "remote", "set-url", "origin", "git@github.com:Owner/repo.name.git")
        self.assertEqual(land.origin_repository(self.repo), "Owner/repo.name")
        self.git(self.repo, "remote", "set-url", "origin", "https://github.com/Owner/repo")
        self.assertEqual(land.origin_repository(self.repo), "Owner/repo")
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("origin is Owner/repo", self.output)

    def test_refuses_a_rebase_of_the_branch_in_any_worktree(self):
        # A rebase stopped at an `edit` step: clean and detached, so no branch is listed.
        self.git(self.repo, "-c", "sequence.editor=sed -i 1s/^pick/edit/", "rebase", "-q", "-i", "HEAD~1")
        self.addCleanup(lambda: subprocess.run(["git", "-C", str(self.repo), "rebase", "--abort"],
                                               capture_output=True))
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("is rebasing feature", self.output)

    def test_refuses_a_deleted_fork_head(self):
        self.pr(head={"ref": "feature", "repo": None})
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("deleted", self.output)

    def test_closed_or_drafted_while_waiting_is_refused(self):
        self.status({"ci": "PENDING"}, {"state": "MERGED"})
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("is merged", self.output)

    def test_a_draft_from_a_read_older_than_the_ready_pr_waits_and_lands(self):
        self.status({"draft": True, "age": -1000}, {})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["sha"], self.remote_head())
        self.assertIn("waiting for GitHub to report it ready", self.output)
        self.assertEqual(len(self.sleeps), 1)

    def test_a_closed_state_from_an_older_read_waits_and_lands(self):
        self.status({"state": "CLOSED", "age": -1000}, {})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["sha"], self.remote_head())
        self.assertIn("waiting for GitHub to report it open", self.output)
        self.assertEqual(len(self.sleeps), 1)

    def test_a_current_draft_read_is_still_refused(self):
        self.status({"draft": True}, {})
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("converted to draft", self.output)
        self.assertIsNone(self.merged())

    def test_status_failures_and_fallback_wait_on_the_shared_cadence(self):
        self.retry_at = int(time.time()) + 50000
        self.status({"fail": "gh-pr-status: GitHub is unavailable"},
                    {"ci": None, "checks": [], "limitations": ["Single REST bootstrap read"]},
                    {"ci": "PENDING", "retry_at": self.retry_at}, {})
        clock = [time.time()]
        with patch.object(land.time, "time", lambda: clock[0]), \
                patch.object(land, "sleep", lambda seconds: (self.sleeps.append(seconds),
                                                             clock.__setitem__(0, clock[0] + seconds))):
            self.assertEqual(self.run_land("--timeout", "1000"), 0, self.output)
        self.assertIn("GitHub is unavailable", self.output)
        self.assertIn("checks unknown", self.output)
        self.assertGreaterEqual(self.sleeps[0], land.REFRESH)  # No fetched_at: still the shared cadence.
        self.assertGreaterEqual(clock[0], self.retry_at)  # retry_at was honoured.

    def test_a_failed_refresh_never_decides_from_the_snapshot_it_kept(self):
        head = "c" * 40
        kept = {"data": {"snapshot": {"pull_request": {"state": "OPEN", "isDraft": False, "headRefOid": head,
                                                       "mergeable": "MERGEABLE"},
                                      "checks_state": "SUCCESS", "checks": []},
                         "fetched_at": 1_000, "stale": True, "retry_at": 1_000_000_000,
                         "error": "GitHub GraphQL rate limit exceeded"}}
        verdict, detail = land.assess(kept, head, since=2_000)
        self.assertEqual(verdict, "wait")
        self.assertIn("GitHub GraphQL rate limit exceeded", detail)
        for snapshot in ({"checks_state": "FAILURE"}, {"pull_request": {**kept["data"]["snapshot"]["pull_request"],
                                                                         "state": "CLOSED"}}):
            changed = {"data": {**kept["data"], "snapshot": {**kept["data"]["snapshot"], **snapshot}}}
            self.assertEqual(land.assess(changed, head, since=0)[0], "wait")
        # A successful read that is past its refresh interval is no fresher.
        aged = {"data": {**kept["data"], "error": None}}
        self.assertEqual(land.assess(aged, head, since=0)[0], "wait")

    def test_checks_rerun_on_the_same_head_after_a_failed_refresh_are_read_before_landing(self):
        # The kept snapshot was green; the checks were rerun on the same head
        # and failed while status reads were paused.
        now = 1_800_000_000
        retry_at = now + 900
        self.enterContext(patch.dict(os.environ, {"FAKE_STATUS_NOW": str(now)}))
        self.enterContext(patch.object(land.time, "time", lambda: now))
        self.status({"age": -3_600, "error": "GitHub GraphQL rate limit exceeded", "retry_at": retry_at},
                    {"ci": "FAILURE", "checks": [{"__typename": "CheckRun", "name": "contracts",
                                                  "status": "COMPLETED", "conclusion": "FAILURE"}]})
        self.assertEqual(self.run_land(), land.CI_FAILED, self.output)
        self.assertIsNone(self.merged())
        self.assertIn("status refresh failed (GitHub GraphQL rate limit exceeded)", self.output)
        self.assertEqual(self.sleeps, [retry_at - now + 1])  # The advertised retry time was honoured.

    def test_dry_run_does_not_report_a_kept_snapshot_as_its_verdict(self):
        self.status({"age": -3_600, "error": "GitHub GraphQL rate limit exceeded",
                     "ci": "FAILURE", "checks": [{"__typename": "CheckRun", "name": "contracts",
                                                  "status": "COMPLETED", "conclusion": "FAILURE"}]})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("status refresh failed", self.output)

    def test_timeout_reports_why_it_was_still_waiting(self):
        self.status({"fail": "gh-pr-status: GitHub is unavailable"})
        clock = iter(range(0, 100000, 1000))
        with patch.object(land.time, "time", lambda: next(clock)):
            self.assertEqual(self.run_land("--timeout", "1"), land.TIMED_OUT)
        self.assertIn("GitHub is unavailable", self.output.splitlines()[-1])

    def test_a_status_read_lagging_behind_its_own_push_waits(self):
        old = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        self.status({"head": old, "age": 5}, {})
        self.assertEqual(self.run_land("--update"), 0, self.output)
        self.assertEqual(self.merged()["sha"], self.remote_head())
        self.assertNotEqual(self.remote_head(), old)

    def test_a_conflict_from_an_older_read_does_not_resync(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        self.status({"mergeable": "CONFLICTING", "age": -1000}, {})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["sha"], head)
        self.assertEqual(len(self.sleeps), 1)  # Its green checks were not trusted either.

    def test_dry_run_reports_the_status_the_landing_would_have(self):
        self.status({"ci": "FAILURE", "checks": [{"__typename": "CheckRun", "name": "contracts",
                                                  "status": "COMPLETED", "conclusion": "FAILURE"}]})
        self.assertEqual(self.run_land("--dry-run"), land.CI_FAILED)
        self.assertIsNone(self.merged())

    def test_dry_run_of_a_reviewed_head_says_when_it_cannot_land_yet(self):
        head = self.remote_head()
        self.assertEqual(self.run_land("--dry-run", "--expect-head", head), 0, self.output)
        self.status({"ci": "PENDING", "checks": [{"__typename": "CheckRun", "name": "contracts",
                                                  "status": "IN_PROGRESS", "conclusion": None}]})
        self.assertEqual(self.run_land("--dry-run", "--expect-head", head), land.TIMED_OUT, self.output)
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIsNone(self.merged())

    def test_dry_run_of_a_reviewed_head_says_when_github_holds_the_answer_back(self):
        self.runs({"Retry-After": 900}, [])
        self.assertEqual(self.run_land("--dry-run", "--expect-head", self.remote_head()), land.TIMED_OUT, self.output)
        self.assertIsNone(self.merged())

    def test_dry_run_of_an_update_github_needs_reports_the_push(self):
        self.advance_main("unrelated.txt", "x\n")
        self.pr(mergeable_state="dirty")
        self.status({"mergeable": "CONFLICTING"})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("would push it, then wait for CI", self.output)

    def test_dry_run_does_not_trust_a_read_of_an_earlier_head(self):
        self.status({"head": "a" * 40, "age": -100})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)

    def test_github_refusing_the_merge_is_a_refusal(self):
        (self.root / "merge-error").write_text("gh: Pull Request is not mergeable (HTTP 405)")
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("HTTP 405", self.output)

    def test_a_report_that_still_lists_passing_checks_lands(self):
        # An older gh-pr-status's REST fallback lists every check, passed or not.
        self.status({"passed": None, "checks": [
            {"__typename": "CheckRun", "name": "contracts", "status": "COMPLETED", "conclusion": "SUCCESS"},
            {"__typename": "StatusContext", "context": "deploy", "state": "SUCCESS"}]})
        self.assertEqual(self.run_land(), 0, self.output)

    def test_aggregate_success_lands_past_the_hundred_listed_checks(self):
        self.status({"complete": False})
        self.assertEqual(self.run_land(), 0, self.output)

    def test_ci_read_through_rest_while_graphql_is_limited_lands_on_green(self):
        # The CLI's REST read knows CI but not the review decision, which
        # land-pr does not use; only its aggregate decides.
        rest = {"transport": "rest", "data_limitations": [
            "Read through REST while GitHub GraphQL is rate limited; the review decision is unknown."]}
        self.status({**rest, "ci": "PENDING", "complete": False}, {**rest, "ci": "SUCCESS"})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(len(self.sleeps), 1)
        self.assertIn("landed #7", self.output)

    BASE_MOVED = "gh: Base branch was modified. Review and try the merge again. (HTTP 405)"

    def merge_attempts(self):
        calls = [json.loads(line) for line in (self.root / "gh-calls").read_text().splitlines()]
        return [dict(value.split("=", 1) for value in call[5::2])["sha"]
                for call in calls if call[:3] == ["api", "-X", "PUT"]]

    def test_main_moving_during_the_merge_retries_it_once_at_the_same_head(self):
        head = self.remote_head()
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merge_attempts(), [head, head])
        self.assertEqual(self.merged()["sha"], head)
        self.assertEqual(self.sleeps, [land.MINIMUM_WAIT])

    def test_main_moving_into_a_conflict_during_the_merge_takes_the_conflict_path(self):
        old = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED, "dirty": True}]))
        self.assertEqual(self.run_land(), 0, self.output)
        new = self.remote_head()
        self.assertEqual(self.git(self.origin, "rev-parse", f"{new}^1"), old)
        self.assertEqual(self.merge_attempts(), [old, new])
        self.assertIn("now conflicts with main", self.output)

    def test_a_protocol_bump_while_merging_is_checked_before_the_retry(self):
        self.protocol_feature()
        head = self.remote_head()
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        original = land.merge

        def main_moves_during_the_merge(*args):
            if not self.merge_attempts():
                self.advance_main(protocol=(6, [6], [5, 6]))
            return original(*args)

        with patch.object(land, "merge", main_moves_during_the_merge):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fails the older-client check", self.output)
        self.assertEqual(self.merge_attempts(), [head])
        self.assertIsNone(self.merged())

    def test_a_conflict_github_was_still_computing_takes_the_conflict_path(self):
        old = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        (self.root / "merge-errors.json").write_text(json.dumps([
            {"error": self.BASE_MOVED},
            {"error": "gh: Pull Request is not mergeable (HTTP 405)", "dirty": True}]))
        self.assertEqual(self.run_land(), 0, self.output)
        new = self.remote_head()
        self.assertEqual(self.merge_attempts(), [old, old, new])
        self.assertEqual(self.git(self.origin, "rev-parse", f"{new}^1"), old)

    def test_a_head_that_moved_with_main_is_not_merged_again(self):
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        original = land.read_pr
        reads = []

        def moved(repository, number):
            pr = original(repository, number)
            reads.append(pr)
            if len(reads) > 1:  # Someone pushed while the merge was refused.
                pr["head"]["sha"] = "e" * 40
            return pr

        with patch.object(land, "read_pr", moved):
            self.assertEqual(self.run_land(), land.HEAD_MOVED, self.output)
        self.assertEqual(len(self.merge_attempts()), 1)
        self.assertIsNone(self.merged())

    def test_main_moving_during_both_merges_is_refused_without_looping(self):
        head = self.remote_head()
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}] * 3))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertEqual(self.merge_attempts(), [head, head])
        self.assertIsNone(self.merged())
        self.assertIn("keeps moving", self.output)

    def test_an_empty_squash_message_is_refused(self):
        with self.assertRaises(land.Stop) as refused:
            land.squash_message(3, "Title", [("Merge origin/main into fix/a", 2),
                                             ("Co-authored-by: Claude <noreply@anthropic.com>", 1)])
        self.assertEqual(refused.exception.status, land.REFUSED)

    # ---- Main's test sentinel ------------------------------------------------

    def sentinel(self, state="open", red=("host",), sha="c" * 40, **report):
        (self.root / "sentinel.json").write_text(json.dumps({
            "issue": 3839, "snapshot": {"state": state, "sha": sha, "red_lanes": list(red)},
            "fetched_at": int(time.time()), "error": None, "retry_at": None, **report}))

    def sentinel_reads(self):
        path = self.root / "sentinel-calls"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def cargo_feature(self, *paths, message="fix: change a package"):
        """Give main a workspace, then make the PR edit PATHS in it."""
        script = self.repo / "scripts/gh-test-sentinel"
        script.write_text(FAKE_SENTINEL)
        script.chmod(0o755)
        self.git(self.repo, "switch", "-q", "main")
        manifests = {
            # The root package's `ui` feature alone builds the widgets.
            "Cargo.toml": '[package]\nname = "cagents"\n[features]\nui = ["dep:widgets"]\n'
                          '[dependencies]\nwidgets = { package = "cagents-widgets", path = "crates/widgets", '
                          'optional = true }\n[workspace.dependencies]\n'
                          'ids = { package = "cagents-ids", path = "crates/ids" }\n',
            "crates/widgets/Cargo.toml": '[package]\nname = "cagents-widgets"\n',
            "crates/host/Cargo.toml": '[package]\nname = "cagents-host"\n[dependencies]\n'
                                      'shared = { package = "cagents-os", path = "../os" }\nrusqlite = "0.37"\n',
            "crates/os/Cargo.toml": '[package]\nname = "cagents-os"\n',
            "crates/ids/Cargo.toml": '[package]\nname = "cagents-ids"\n',
            "crates/dictate/Cargo.toml": '[package]\nname = "cagents-dictate"\n'
                                         '[target.\'cfg(unix)\'.dependencies]\nids = { workspace = true }\n'
                                         '[target.\'cfg(windows)\'.dependencies]\nwin = { package = "cagents-os", '
                                         'path = "../os" }\n',
            # The cef lane builds no root package.
            "crates/browser/Cargo.toml": '[package]\nname = "cagents-browser"\n[dependencies]\n'
                                         'cef-dll-sys = { path = "../../vendor/cef-dll-sys" }\n',
            "vendor/cef-dll-sys/Cargo.toml": '[package]\nname = "cef-dll-sys"\n',
            "vendor/cef-dll-sys/build.rs": 'let script = root.join("scripts/cef-dist");\n',
            "src/probe.rs": 'include_str!("../scripts/fixture_home.py");\n',
            # Patched in under a registry crate, as vendor/libsqlite3-sys is under rusqlite.
            "vendor/libsqlite3-sys/Cargo.toml": '[package]\nname = "libsqlite3-sys"\n',
            land.RUST_WORKFLOW: "        lane: [cli, editor]\n",
            "Cargo.lock": "version = 4\n" + "".join(
                f'[[package]]\nname = "{name}"\nversion = "1.0.0"\n{source}dependencies = {json.dumps(needs)}\n'
                for name, source, needs in [
                    ("cagents-host", "", ["cagents-os", "rusqlite"]),
                    ("rusqlite", 'source = "registry+https://github.com/rust-lang/crates.io-index"\n',
                     ["libsqlite3-sys"]),
                    ("libsqlite3-sys", "", [])])}
        for path, text in manifests.items():
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text(text)
        self.commit("chore: add the workspace")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "merge", "-q", "--no-edit", "main")
        # Only PATHS differ from main: a root-level file is the root package's.
        (self.repo / "feature.txt").unlink()
        for path in paths:
            (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / path).write_text("changed\n")
        self.commit(message)
        self.git(self.repo, "push", "-q", "origin", "feature")

    def test_a_head_whose_lanes_ci_never_ran_is_refused_with_the_way_to_start_them(self):
        self.sentinel(red=())
        self.cargo_feature("crates/os/src/lib.rs", "src/lib.rs")
        old = self.workflow_run("Script contracts")
        self.runs([old])
        for arguments in ([], ["--dry-run"]):
            self.assertEqual(self.run_land(*arguments), land.REFUSED, self.output)
            self.assertIn("CI has not run the cli", self.output)
            self.assertIn("gh pr close 7 -R o/r && gh pr reopen 7 -R o/r", self.output)
        self.assertIsNone(self.merged())
        # The run that starts is waited for like any other.
        self.runs([old, self.workflow_run("Rust", "queued", None, number=5)], [old, self.workflow_run("Rust", number=5)])
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIsNotNone(self.merged())

    def test_a_job_that_did_not_run_its_lane_does_not_count(self):
        # As when the head was planned against another base, or an older main.
        self.sentinel(red=())
        self.cargo_feature("src/lib.rs")
        (self.root / "jobs.json").write_text(json.dumps({"1": ["editor"], "2": ["cli"], "3": ["cli"]}))
        # Another workflow's jobs, and another pull request's, are not this one's.
        self.runs([self.workflow_run("Rust"), self.workflow_run("Script contracts", number=2),
                   self.workflow_run("Rust", number=3, branch="other")])
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run the cli lane, which", self.output)

    def test_the_lanes_needed_are_those_of_the_merge_with_main_now(self):
        self.sentinel(red=())
        self.cargo_feature("crates/dictate/src/main.rs")
        (self.root / "jobs.json").write_text(json.dumps({"1": []}))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.runs([self.workflow_run("Rust", "in_progress", None)], [self.workflow_run("Rust")])
        with patch.object(land, "sleep", lambda _: self.main_needs_dictate()):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run the cli", self.output)

    def main_needs_dictate(self):
        """Main's root package comes to depend on what the pull request changes."""
        self.git(self.repo, "switch", "-q", "main")
        (self.repo / "Cargo.toml").write_text((self.repo / "Cargo.toml").read_text().replace(
            "[dependencies]\n", '[dependencies]\ndictate = { package = "cagents-dictate", path = "crates/dictate" }\n', 1))
        self.commit("feat: dictate")
        # Pushed without this checkout hearing of it, as another's landing is.
        self.git(self.repo, "push", "-q", str(self.origin), "main")
        self.git(self.repo, "update-ref", "refs/remotes/origin/main", "main^")
        self.git(self.repo, "switch", "-q", "feature")

    def test_a_workflow_whose_lanes_cannot_be_read_lands_nothing(self):
        self.sentinel(red=())
        self.cargo_feature("src/lib.rs")
        (self.repo / land.RUST_WORKFLOW).write_text("        lane: cli\n")
        self.commit("ci: change the lanes")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 1, self.output)
        self.assertIn("cannot tell", self.output)

    def test_the_lanes_covered_are_those_of_the_merged_workflow(self):
        self.sentinel(red=())
        self.cargo_feature("src/lib.rs")
        self.runs([])
        self.rust_workflow("editor")  # The pull request itself stops covering the other.
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run the editor lane, which", self.output)
        self.git(self.repo, "rm", "-q", land.RUST_WORKFLOW)
        self.commit("ci: run no Rust")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_change_to_the_workflow_needs_every_lane_it_covers(self):
        self.sentinel(red=())
        self.cargo_feature("crates/dictate/src/main.rs")
        self.rust_workflow("cli, editor", "# changed\n")
        self.runs([])
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run the cli and editor lanes, which", self.output)

    def test_a_change_to_what_runs_the_lanes_in_ci_needs_every_lane_it_covers(self):
        self.sentinel(red=())
        self.cargo_feature("scripts/rust-ci")
        self.runs([])
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run the cli and editor lanes, which", self.output)
        self.assertTrue(all((ROOT / path).is_file() for path in land.RUST_CI_FILES))

    def test_the_real_workflow_is_one_the_landing_can_read(self):
        workflow = (ROOT / land.RUST_WORKFLOW).read_text()
        self.assertEqual(land.RUST_LANES.findall(workflow), [", ".join(rust_ci.PULL_REQUEST_LANES)])
        self.assertIn("    name: Rust ${{ matrix.lane }}\n", workflow)
        for step in land.RUST_STEPS:
            self.assertIn(f"      - name: {step}\n        if: steps.plan.outputs.needed == 'true'\n", workflow)

    def rust_workflow(self, lanes, more=""):
        """Have the pull request push a workflow that covers LANES."""
        (self.repo / land.RUST_WORKFLOW).write_text(f"jobs:\n  lane:\n    strategy:\n        lane: [{lanes}]\n{more}")
        self.commit("ci: change the lanes")
        self.git(self.repo, "push", "-q", "origin", "feature")

    def script_feature(self, path, content="changed\n"):
        """Give main the script contract workflows and planner, and have the pull request change PATH."""
        self.git(self.repo, "switch", "-q", "main")
        for name in (land.SCRIPT_PLANNER, land.SCRIPT_DURATIONS, *land.SCRIPT_WORKFLOWS):
            (self.repo / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / name, self.repo / name)
        self.commit("ci: script contracts")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-qC", "feature")
        (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
        with (self.repo / path).open("a") as file:
            file.write(content)
        self.commit("feat: change it")
        self.git(self.repo, "push", "-qf", "origin", "feature")

    FIRST, MORE = "Script contracts", "Script contracts more"

    def test_a_head_whose_script_workflows_never_ran_is_refused(self):
        self.script_feature("scripts/new-tool")  # No suite declares it, so every suite runs.
        first, more = (self.workflow_run(name, number=number) for number, name in enumerate((self.FIRST, self.MORE), 1))
        self.runs([])
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run .github/workflows/script-contracts-more.yml and "
                      ".github/workflows/script-contracts.yml, which", self.output)
        self.runs([first])
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.assertIn("CI has not run .github/workflows/script-contracts-more.yml, which", self.output)
        self.assertIn("gh pr close 7 -R o/r && gh pr reopen 7 -R o/r", self.output)
        self.assertIsNone(self.merged())
        self.runs([first, more])
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_script_workflow_that_the_change_does_not_need_may_be_absent(self):
        for path, ran in (("src/lib.rs", [self.FIRST]), ("docs/guide.md", [])):
            with self.subTest(path=path):
                self.script_feature(path)
                self.runs([self.workflow_run(name) for name in ran])
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertNotIn("CI has not run", self.output)

    def test_a_script_run_planned_against_another_base_does_not_count(self):
        self.script_feature("src/lib.rs")
        for title, status in (("A change (into feature-below)", land.REFUSED), ("A change (into main)", 0),
                              ("A change (into main) (into feature-below)", land.REFUSED)):
            with self.subTest(title=title):
                self.runs([self.workflow_run(self.FIRST, title=title)])
                self.assertEqual(self.run_land("--dry-run"), status, self.output)

    def test_a_run_from_before_titles_named_a_base_ran_every_script_job(self):
        self.script_feature("scripts/new-tool")
        for name, status in ((self.FIRST, 0), (self.MORE, land.REFUSED)):
            with self.subTest(workflow=name):
                self.runs([self.workflow_run(name, title="A change")])
                self.assertEqual(self.run_land("--dry-run"), status, self.output)

    def test_a_change_to_the_planner_needs_every_script_workflow_without_running_it(self):
        self.script_feature(land.SCRIPT_PLANNER, "raise SystemExit('the pull request ran')\n")
        self.runs([self.workflow_run(self.FIRST)])
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("CI has not run .github/workflows/script-contracts-more.yml, which", self.output)

    def test_the_script_workflows_are_the_planners_and_name_the_base_they_merge_into(self):
        self.assertEqual(land.SCRIPT_WORKFLOWS, script_contracts.WORKFLOWS)
        self.assertEqual(ROOT / land.SCRIPT_DURATIONS, script_contracts.DURATIONS)
        for path in land.SCRIPT_WORKFLOWS:
            self.assertIn("\nrun-name: ${{ github.base_ref && format('{0} (into {1})', "
                          "github.event.pull_request.title, github.base_ref) }}\n", (ROOT / path).read_text())

    def test_a_head_that_needs_no_covered_lane_lands_without_one(self):
        self.sentinel(red=())
        self.cargo_feature("crates/dictate/src/main.rs")
        self.runs([self.workflow_run("Script contracts")])
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertFalse([call for call in (self.root / "gh-calls").read_text().splitlines() if "/jobs?" in call])

    def test_a_pr_into_a_lane_main_already_fails_is_refused_before_ci(self):
        self.sentinel(red=("host", "dictate"))
        # Reached through cagents-host's dependency on cagents-os, renamed.
        self.cargo_feature("crates/os/src/lib.rs")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("main's tests fail in the host lane at cccccccccccc (#3839)", self.output)
        self.assertIn('"Repairs #3839"', self.output)
        self.assertIn("--allow-red-main", self.output)
        self.assertIsNone(self.merged())
        self.assertEqual(self.sentinel_reads(), [["-R", "o/r"]])
        self.assertFalse((self.root / "status-calls").exists())

    def test_a_dry_run_reports_the_red_lane_refusal(self):
        self.sentinel(red=("host", "cli"))
        self.cargo_feature("crates/os/src/lib.rs")
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.assertIn("fail in the cli and host lanes", self.output)
        self.assertIn("--allow-red-main", self.output)

    def test_the_override_lands_into_a_red_lane(self):
        self.sentinel()
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land("--allow-red-main"), 0, self.output)
        self.assertIsNotNone(self.merged())
        self.assertEqual(self.sentinel_reads(), [])

    def test_a_pr_that_says_it_repairs_the_sentinel_issue_lands(self):
        self.sentinel()
        self.cargo_feature("crates/host/src/lib.rs")
        for word in ("Fixes", "Repairs"):
            with self.subTest(word=word):
                self.pr(body=f"Restores the host lane.\n\n{word} #3839")
                self.assertEqual(self.run_land(), 0, self.output)
                self.assertIn("which #7 says it repairs", self.output)

    def test_a_commit_that_closes_the_sentinel_issue_lands(self):
        self.sentinel()
        self.cargo_feature("crates/host/src/lib.rs",
                           message="fix: restore the host lane\n\nResolves o/r#3839")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_only_saying_it_repairs_that_issue_exempts(self):
        for text, fixes in [("Fixes #3839", True), ("closed: #3839.", True),
                            ("fixes https://github.com/o/r/issues/3839", True),
                            ("Repairs #3839", True), ("repair o/r#3839", True),
                            ("Refs #3839", False), ("Fixes #38390", False), ("Fixes x/y#3839", False),
                            ("prefixes #3839", False)]:
            with self.subTest(text=text):
                self.assertEqual(land.landing_checks.links_fix(text, "o/r", 3839), fixes)

    def test_a_pr_into_only_green_lanes_lands(self):
        self.sentinel(red=("host",))
        self.cargo_feature("crates/dictate/src/main.rs")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(len(self.sentinel_reads()), 1)

    def test_a_workspace_dependency_renamed_at_the_root_reaches_its_dependents(self):
        self.sentinel(red=("dictate",))
        self.cargo_feature("crates/ids/src/lib.rs")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fail in the dictate lane", self.output)

    def test_a_closed_issue_still_gates_the_lanes_its_body_lists(self):
        # Another lane's fix said "Fixes #3839" and closed it on merge.
        self.sentinel(state="closed", red=("host",))
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)

    def test_a_sentinel_whose_lanes_all_pass_is_green(self):
        self.sentinel(state="closed", red=())
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_link_in_code_or_to_another_issue_does_not_exempt(self):
        self.sentinel(red=("host",))
        self.cargo_feature("crates/host/src/lib.rs", message="fix: the host lane\n\nFixes #3838")
        self.pr(body="Fixes `#3839` in a code span, and\n```\nFixes #3839\n```\nin a block")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)

    def test_a_pr_outside_every_lane_does_not_read_the_sentinel(self):
        self.sentinel(red=tuple(land.TEST_LANES))
        self.cargo_feature("docs/guide.md", "website/index.html", "mobile/app.kt", ".github/workflows/ci.yml",
                           "tests/land_pr.py")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.sentinel_reads(), [])

    def touched(self):
        return land.touched_lanes(self.repo, self.git(self.repo, "rev-parse", "origin/main"), "HEAD")

    def root_lanes(self):
        return {lane for lane, selection in land.SENTINEL_LANES.items() if "cagents" in selection}

    def test_files_rust_reads_outside_the_crates_touch_the_root_packages_lanes(self):
        # Test fixtures, scripts the tests run, packaging read by include_str!.
        self.cargo_feature("scripts/fixture_home.py")
        self.assertEqual(self.touched(), self.root_lanes())
        for path in ["packaging/linux/app.desktop", "install.sh", "tests/fixtures/fake-agent.py", "README.md"]:
            with self.subTest(path=path):
                self.git(self.repo, "reset", "-q", "--hard", "origin/main")
                (self.repo / path).parent.mkdir(parents=True, exist_ok=True)
                (self.repo / path).write_text("changed\n")
                self.commit("chore: change a file the tests read")
                self.assertEqual(self.touched(), self.root_lanes())

    def test_files_a_build_script_reads_touch_lanes_without_the_root_package(self):
        self.cargo_feature("build/checkout_metadata.rs")
        # ceditor's and the CEF host's build scripts include it too, and the
        # editor and CEF lanes select them.
        self.assertEqual(self.touched(), self.root_lanes() | {"cef", "dictate", "editor"})
        self.git(self.repo, "reset", "-q", "--hard", "origin/main")
        (self.repo / "scripts/cef-dist").write_text("changed\n")
        self.commit("chore: change how CEF is prepared")
        self.assertEqual(self.touched(), {"cef"})

    def test_a_script_touches_the_lanes_only_of_the_rust_that_uses_it(self):
        self.cargo_feature("scripts/release", "scripts/cargo-gate")
        self.assertEqual(self.touched(), set())
        (self.repo / "scripts/cargo-lane").write_text("changed\n")
        self.commit("chore: change how every lane runs")
        self.assertEqual(self.touched(), set(land.TEST_LANES))

    def test_workspace_defaults_inherit_as_cargo_does(self):
        self.cargo_feature()
        (self.repo / "Cargo.toml").write_text(
            '[package]\nname = "cagents"\n[workspace.dependencies]\n'
            'off = { path = "a", default-features = false }\non = { path = "b" }\n'
            '[dependencies]\noff = { workspace = true }\non = { workspace = true, default-features = false }\n')
        (self.repo / "crates/os/Cargo.toml").write_text(
            '[package]\nname = "cagents-os"\n[dependencies]\noff = { workspace = true, default-features = true }\n')
        self.commit("chore: inherit defaults")
        packages, _ = land.workspace(self.repo, "HEAD")

        def defaults(name):
            return {dependency["key"]: dependency["default"] for dependency in packages[name]["dependencies"]}

        # Off at the root stays off unless a member turns it on; a member
        # cannot turn off defaults the root leaves on.
        self.assertEqual(defaults("cagents"), {"off": False, "on": True})
        self.assertEqual(defaults("cagents-os"), {"off": True})

    def land_fix_on_main(self, path, message):
        """Main's failing commit, then a fix to PATH landed after it."""
        failing = self.git(self.origin, "rev-parse", "main")
        other = self.root / "other"
        self.git(self.root, "clone", "-q", str(self.origin), str(other))
        (other / path).parent.mkdir(parents=True, exist_ok=True)
        (other / path).write_text("fixed\n")
        self.commit(message, other)
        self.git(other, "push", "-q", "origin", "main")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        self.git(self.repo, "push", "-q", "origin", "feature")
        return failing

    def test_a_fix_landed_since_the_red_verdict_lets_others_land_before_the_retest(self):
        self.cargo_feature("crates/host/src/lib.rs")
        failing = self.land_fix_on_main("crates/host/src/fix.rs", "fix: restore the host lane (#9)\n\n"
                                        "* fix: restore it\n\nFixes #3839")
        self.sentinel(red=("host",), sha=failing)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("a fix for the host lane (#3839) is on main, awaiting the sentinel's retest", self.output)

    def test_a_landed_fix_only_covers_the_lanes_it_touches(self):
        self.cargo_feature("crates/host/src/lib.rs")
        failing = self.land_fix_on_main("crates/dictate/src/fix.rs", "fix: the dictate lane\n\nFixes #3839")
        self.sentinel(red=("host", "dictate"), sha=failing)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fail in the host lane", self.output)

    def test_a_fix_from_before_the_red_verdict_does_not_count(self):
        self.cargo_feature("crates/host/src/lib.rs")
        self.land_fix_on_main("crates/host/src/fix.rs", "fix: an older attempt\n\nFixes #3839")
        self.sentinel(red=("host",), sha=self.git(self.origin, "rev-parse", "main"))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)

    def test_a_fix_linked_only_in_the_description_carries_the_link_into_main(self):
        self.sentinel()
        self.cargo_feature("crates/host/src/lib.rs")
        self.pr(body="Fixes #3839")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertTrue(self.merged()["commit_message"].endswith("\n\nRepairs #3839"), self.merged())

    def test_a_link_in_a_commit_needs_no_second_one(self):
        self.sentinel()
        self.issues(i3839=land.sentinel.TEST_TITLE)
        self.cargo_feature("crates/host/src/lib.rs", message="fix: the host lane\n\nFixes #3839")
        self.pr(body="Fixes #3839")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["commit_message"].count("#3839"), 1)

    def test_landing_a_fix_leaves_the_sentinels_issue_for_its_pass_to_close(self):
        for title in ("Main test sentinel: test failure", "Main Rust build sentinel: compilation failure",
                      "Main Rust build sentinel: watcher error", "Main Rust build sentinel: no release bundles"):
            with self.subTest(title=title):
                self.issues(i12="A crash", i3839=title)
                self.commit("fix: the lane\n\nIt closes: o/r#3839 and fixed #12.")
                self.git(self.repo, "push", "-q", "origin", "feature")
                self.pr(title="Fix #3839: the lane",
                        body="FIXES #3839\r\n\r\nCloses #12. `Fixes #3839` is quoted.")
                self.assertEqual(self.run_land(), 0, self.output)
                merged = self.merged()
                self.assertEqual(merged["commit_title"], "Repair #3839: the lane (#7)")
                self.assertIn("It repairs: o/r#3839 and fixed #12.", merged["commit_message"])
                self.assertEqual(json.loads((self.root / "pr.json").read_text())["body"],
                                 "Repairs #3839\r\n\r\nCloses #12. `Fixes #3839` is quoted.")
                self.assertIn("#3839 stays open until main's sentinel passes", self.output)
                # GitHub has dropped the old link before anything merges.
                self.assertEqual(self.sleeps.pop(), land.LINK_SETTLE)

    def test_a_link_only_in_a_commit_is_reworded_whatever_another_commit_leaves_open(self):
        self.issues(i3839=land.sentinel.TEST_TITLE)
        self.commit("fix: start\n\n```\nunfinished")
        self.commit("fix: the lane\n\nFixes #3839")
        self.commit("fix: more\n\n```\nunfinished")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("\nRepairs #3839", self.merged()["commit_message"])
        self.assertNotIn("Fixes", self.merged()["commit_message"])

    def test_a_description_edited_while_ci_runs_is_reworded_before_the_merge(self):
        self.issues(i3839=land.sentinel.TEST_TITLE)
        self.pr(body="Fixes #3839")
        self.status({"ci": "PENDING"}, {"ci": "SUCCESS"})
        with patch.object(land, "sleep", lambda _: self.pr(body="Shots added.\n\nFixes #3839")
                          if not self.gh_calls("PATCH") else None):
            self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(json.loads((self.root / "pr.json").read_text())["body"], "Shots added.\n\nRepairs #3839")

    def several(self, state="open", **fields):
        """GitHub's issue #12, which asks for two things after listing causes."""
        self.issues(i12={"number": 12, "title": "Stray folders", "state": state, "body":
                         "Git hides them:\r\n\r\n1. `shots/` is ignored\r\n2. empty folders are unlisted\r\n\r\n"
                         "### Goal\r\n- Prune merged worktrees.\r\n- Stop tools creating `shots/`\r\n"
                         "  at the root.\r\n", **fields})

    def test_closing_an_issue_that_lists_things_needs_a_line_for_each(self):
        self.several()
        self.pr(body="Prunes worktrees.\n\nFixes #12")
        for arguments in ((), ("--dry-run",)):
            self.assertEqual(self.run_land(*arguments), land.REFUSED, self.output)
            self.assertIn("## What #12 asked for", self.output)
            self.assertIn("\n- Prune merged worktrees:\n- Stop tools creating `shots/`:\n", self.output)
        self.assertFalse((self.root / "status-calls").exists())
        self.assertIsNone(self.merged())
        self.pr(body="Fixes #12\n\n## What #12 asked for\n\n- Prune merged worktrees: done, `tests/prune.py`\n"
                     "- Stop tools creating `shots/`\n  at the root: **not done**, #13\n\n## Other\n- A plain list\n")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("#7 closes #12: Stray folders", self.output)

    def test_a_line_without_an_outcome_or_anything_after_it_is_named(self):
        def problem(*lines, heading="### #12"):
            body = "\n".join((heading, *lines))
            return land.landing_checks.missing_account(body, 12, "Two things", "- one\n- two")
        for line in ("- One: done, `tests/x.py`", "* One — done: see the screenshot", "1. One - not done; #13 has it",
                     "- One: **Done** (tests/x.py)", "- One: not done, because nobody needs it",
                     "- One: done, ![after](https://x/y.webp)", "- One: not done, **#13**", "- One — **Done.** tests/x",
                     "- **One:** **Done:** tests/x", "- [x] One: done, <https://x>", "- One: _done_ — tests/x", "- One: done, --dry-run refuses"):
            with self.subTest(line=line):
                self.assertIsNone(problem(line))
        for line in ("- One", "- One: done", "- One: not done.", "- One: will be done later", "- Show done steps"):
            with self.subTest(line=line):
                self.assertIn(f"    {line}\n", problem("- Two: done, tests/y.py", line))
                self.assertNotIn("Two:", problem("- Two: done, tests/y.py", line))
        self.assertIn("has a list", problem("- One: done, x", heading="## Issue #123"))
        self.assertIn("has a list", problem("- One: done, x", heading="```\n## #12"))
        self.assertIn("has a list", problem("- One", "## Else", "- One: done, x"))
        self.assertIn("No line under its heading", problem("- One (done, x)", "- Two: done"))
        boxes = land.landing_checks.missing_account("", 12, "Two", "- a cause\n- b\n\n- [ ] One.\n- [x] Two")
        self.assertTrue(boxes.endswith("asked for\n\n- a cause:\n- b:\n- One:\n- Two:\n"), boxes)
        self.assertIsNone(land.landing_checks.missing_account(boxes.replace(":\n", ": done, x\n"), 12, "Two", "- a\n- b"))
        # The lines it gives have to be completed.
        self.assertIn("No line under its heading", problem("- one:", "- two:"))
        self.assertNotIn("No line under", problem("- One: done, x", heading="## Tests"))

    def test_an_account_may_be_grouped_and_stand_beside_other_sections_on_the_issue(self):
        account = "## What #12 asked for\n### Tools\n- One: done, x\n### Docs\n- Two: {}\n## Else\n- a"
        def problem(outcome):
            body = f"## Paging (#12)\n- reads a page\n- keeps it\n{account.format(outcome)}"
            return land.landing_checks.missing_account(body, 12, "Two things", "- one\n- " + "x" * 200)
        self.assertIsNone(problem("not done, y"))
        self.assertIn("    - Two: maybe\n", problem("maybe"))
        self.assertNotIn("reads a page", problem("maybe"))
        self.assertIn("    - Two: " + "x" * 102 + "...\n", problem("x" * 200))

    def test_an_issue_that_asks_for_one_thing_needs_nothing_extra(self):
        for body in (None, "It crashes. It should not.", "- Only one item", "```\n- a\n- b\n```",
                     "- one\n  - its detail\n  - another\n\nThen\n\n- one more"):
            with self.subTest(body=body):
                self.several(body=body)
                self.pr(body="Fixes #12")
                self.assertEqual(self.run_land(), 0, self.output)

    def test_an_issue_the_pr_leaves_open_or_finds_closed_needs_no_account(self):
        self.several()
        self.pr(body="Part of #12")
        self.assertEqual(self.run_land(), 0, self.output)
        self.several(state="closed")
        self.pr(body="Fixes #12")
        self.assertEqual(self.run_land(), 0, self.output)
        self.several(title="Main test sentinel: test failure")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_an_issue_that_is_not_the_sentinels_closes_as_written(self):
        self.issues(i12="Main test sentinel: test failure (follow-up)",
                    i13={"number": 13, "title": land.sentinel.TITLE, "pull_request": {}})
        body = "Fixes #12, fixes #13, fixes #404"
        self.pr(body=body)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(json.loads((self.root / "pr.json").read_text())["body"], body)
        self.assertEqual(self.gh_calls("PATCH"), [])
        self.assertEqual(len(self.gh_calls("/issues/")), 3)

    def test_a_pr_that_closes_nothing_reads_no_issue(self):
        self.pr(body="Refs #12. Repairs #3839. `Fixes #5`")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.gh_calls("/issues/"), [])

    def test_a_dry_run_leaves_the_description_and_shows_the_reworded_message(self):
        self.issues(i3839=land.sentinel.TITLE)
        self.commit("fix: the lane\n\nFixes #3839")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.pr(body="Fixes #3839")
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("\nRepairs #3839", self.output)
        self.assertEqual(self.gh_calls("PATCH"), [])

    def test_a_description_that_cannot_be_reworded_does_not_land(self):
        self.issues(i3839=land.sentinel.TITLE)
        self.pr(body="Fixes #3839")
        (self.root / "edit-error").write_text("gh: Server Error (HTTP 502)")
        self.assertEqual(self.run_land(), 1, self.output)
        self.assertIsNone(self.merged())

    def test_backticks_quoted_in_prose_do_not_hide_a_closing_link(self):
        closed = land.landing_checks.closed_issues
        self.assertEqual(closed("Code fences (```) stay open.\n\nFixes #12", "o/r"), [12])
        self.assertEqual(closed("```sh\nFixes #12\n```\nFixes #13\n~~~\nFixes #14", "o/r"), [13])
        self.assertEqual(closed("Fixes #12, closes GH-13 and #14; fixes #12", "o/r"), [12, 13])

    def test_a_vendored_crate_under_a_registry_crate_touches_its_lanes(self):
        self.cargo_feature("vendor/libsqlite3-sys/src/lib.rs")
        self.assertEqual(self.touched(), {"host"})

    def test_an_optional_dependency_touches_only_the_lanes_whose_features_enable_it(self):
        self.cargo_feature("crates/widgets/src/lib.rs")
        self.assertEqual(self.touched(), {"ui"})

    def test_a_dependency_for_another_platform_is_not_followed(self):
        self.cargo_feature("crates/os/src/lib.rs")
        self.assertNotIn("dictate", self.touched())

    def test_a_snapshot_older_than_a_day_does_not_refuse(self):
        self.sentinel(fetched_at=int(time.time()) - 25 * 3600, error="HTTP 502")
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("last read 25 h ago", self.output)

    def test_without_a_merge_base_the_check_is_skipped(self):
        self.sentinel()
        self.cargo_feature("crates/host/src/lib.rs")
        tree = self.git(self.repo, "rev-parse", "HEAD^{tree}")
        orphan = self.git(self.repo, "commit-tree", tree, "-m", "unrelated history")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            land.check_test_sentinel(self.repo, "o/r", 7, "", orphan)
        self.assertIn("no merge base", out.getvalue())
        self.assertEqual(self.sentinel_reads(), [])

    def test_the_lock_file_and_shared_sources_touch_their_lanes(self):
        self.cargo_feature("rust-toolchain.toml", "src/lib.rs")
        self.assertEqual(self.touched(), set(land.TEST_LANES))
        (self.repo / "rust-toolchain.toml").unlink()
        self.commit("chore: drop the toolchain file again")
        # The root package is in every lane but the standalone helpers'.
        self.assertEqual(self.touched(), self.root_lanes())

    def test_an_unreadable_sentinel_lands_and_says_so(self):
        (self.root / "sentinel.json").write_text(json.dumps({"fail": "gh: rate limited"}))
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("main's test sentinel could not be read (gh: rate limited)", self.output)

    def test_a_kept_snapshot_still_gates_while_its_refresh_fails(self):
        self.sentinel(error="HTTP 502")
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("as last read, 0 min ago (HTTP 502)", self.output)

    def test_a_repository_without_a_sentinel_issue_lands_quietly(self):
        (self.root / "sentinel.json").write_text(json.dumps(
            {"issue": None, "snapshot": None, "fetched_at": 1, "error": None, "retry_at": None}))
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertNotIn("sentinel", self.output)


if __name__ == "__main__":
    unittest.main()
