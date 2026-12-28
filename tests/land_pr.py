#!/usr/bin/python3
"""Land pull requests against disposable Git history with fake GitHub reads; no network or Rust."""
import contextlib
import io
import itertools
import functools
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

land = script_loader.load_repo_script(ROOT, "scripts/land-pr", name="land_pr")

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
    fields = json.load(sys.stdin)
    with (root / "merge-attempts").open("a") as out:
        out.write(json.dumps(fields) + "\n")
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
    fields = json.load(sys.stdin)
    (root / "pr.json").write_text(json.dumps({**pr, **fields}))
elif args[:2] == ["workflow", "run"]:
    # What GitHub makes of the next run for a Mac: its conclusion, or null while it goes on.
    ended = json.loads((root / "macos-next.json").read_text())
    runs = root / "macos-runs.json"
    number = 900 + len(known := json.loads(runs.read_text()))
    runs.write_text(json.dumps([{"id": number, "event": "workflow_dispatch", "head_branch": branch, "head_sha": head,
                                 "display_title": "", "html_url": f"https://runs/{number}", "jobs": [],
                                 "status": "completed" if ended else "in_progress", "conclusion": ended}, *known]))
elif "/actions/" in args[-1]:
    macos = json.loads((root / "macos-runs.json").read_text()) if (root / "macos-runs.json").exists() else []
    if "/rust-macos.yml/" in args[-1] and macos != "refused":
        event = "push" if "event=push" in args[-1] else "workflow_dispatch"
        print(json.dumps({"workflow_runs": [run for run in macos if run["event"] == event]}))
        sys.exit()
    scripts = json.loads((root / "script-runs.json").read_text()) if (root / "script-runs.json").exists() else []
    if "/script-contracts" in args[-1]:
        if scripts == "refused":
            print("gh: Server Error (HTTP 502)", file=sys.stderr)
            sys.exit(1)
        event = "push" if "/script-contracts.yml/" in args[-1] else "workflow_dispatch"
        assert f"event={event}" in args[-1], args
        print(json.dumps({"workflow_runs": [run for run in scripts if run["event"] == event]}))
        sys.exit()
    macos += [] if scripts == "refused" else scripts
    runs = json.loads((root / "runs.json").read_text()) if (root / "runs.json").exists() else []
    if "refused" in (runs, macos):
        print("gh: Server Error (HTTP 502)", file=sys.stderr)
        sys.exit(1)
    if args[-1].endswith("/logs"):
        job = next(job for run in runs + macos for job in run["jobs"] if f"/jobs/{job['id']}/" in args[-1])
        print("HTTP/2.0 200 OK\n\n" + job["log"])
    elif args[1].split("/")[-2] == "runs":
        print(json.dumps(next(run for run in macos if args[1].endswith(f"/{run['id']}"))))
    elif args[1].partition("?")[0].endswith("/jobs"):
        print(json.dumps({"jobs": next(run["jobs"] for run in runs + macos if f"/runs/{run['id']}/" in args[1])}))
    else:
        print(json.dumps({"workflow_runs": runs}))
elif "/issues/" in args[1]:
    issues = json.loads((root / "issues.json").read_text()) if (root / "issues.json").exists() else {}
    issue = issues.get(args[1].rsplit("/", 1)[1])
    if issue is None:
        print("gh: Not Found (HTTP 404)", file=sys.stderr)
        sys.exit(1)
    print(json.dumps(issue))
else:
    states = root / "states.json"  # What GitHub says of merging, one answer per read, before pr.json's own.
    queued = json.loads(states.read_text()) if states.exists() else []
    if queued:
        pr["mergeable_state"] = queued.pop(0)
        states.write_text(json.dumps(queued))
    elif pr["mergeable_state"] == "dirty" and subprocess.run(
            ["git", "-C", str(root / "origin.git"), "merge-base", "--is-ancestor", "refs/heads/main", head]).returncode == 0:
        pr["mergeable_state"] = "clean"  # Main was merged in.
    pr["head"]["sha"] = head
    print(json.dumps(pr))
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

# Stands in for `scripts/script-contracts verify`: every listed name needs its
# file under parts/, and every file there needs to be listed. Its plan is of SUITES.
FAKE_CONTRACTS = r'''#!/usr/bin/python3
import json, os, sys
from pathlib import Path
LISTED = """
one
"""
SUITES = []
EVERY, PERSONS = False, []
if "plan" in sys.argv:
    assert "GH_TOKEN" not in os.environ
    assert [part for part in sys.argv if part.startswith("--")] == ["--root", "--base", "--head", "--names"], sys.argv
    print(json.dumps({"suites": SUITES, "every": EVERY, "persons": PERSONS, "seconds": 45 * len(SUITES)}))
    sys.exit()
root = Path(__file__).resolve().parent.parent
listed, found = set(LISTED.split()), {path.name for path in (root / "parts").iterdir()}
for name in sorted(listed ^ found):
    print(f"refused: {name}: {'missing' if name in listed else 'unlisted'}", file=sys.stderr)
sys.exit(2 if listed ^ found else 0)
'''
LISTS_TWO = FAKE_CONTRACTS.replace("one\n", "one\ntwo\n")


# How long a GitHub that does not answer keeps a request, in seconds.
HANGS = 60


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
        reader = patch.object(land, "SENTINEL_READER", self.repo / "scripts/gh-test-sentinel")
        reader.start()
        self.addCleanup(reader.stop)

        self.git(self.root, "init", "-q", "--bare", "-b", "main", str(self.origin))
        self.git(self.root, "clone", "-q", str(self.origin), str(self.repo))
        (self.repo / ".gitignore").write_text("/.worktrees/\n")
        (self.repo / "scripts").mkdir()
        (self.repo / "shared.txt").write_text("one\n")
        self.commit("baseline")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "-c", "feature")
        (self.repo / "feature.txt").write_text("feature\n")
        self.commit("feat: add a feature\n\nWhy it matters.\n\n"
                    "Co-Authored-By: Claude Opus <noreply@anthropic.com>")
        self.git(self.repo, "push", "-q", "-u", "origin", "feature")
        self.pr()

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

    def test_a_head_lands_pinned_with_clean_message_and_no_push(self):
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

    def test_a_message_longer_than_one_argument_may_be_lands_whole(self):
        long = "fix: keep the rest\n\n" + "\n".join(["x" * 99] * 2000)
        file = self.root / "message"
        file.write_text(long)
        self.git(self.repo, "commit", "-q", "--allow-empty", "-F", str(file))
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["commit_message"], "* feat: add a feature\n\nWhy it matters.\n\n* " + long)

    def test_a_message_has_the_commits_main_lacks_in_order(self):
        self.advance_main("theirs.txt", "x\n")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        self.commit("fix: say it better")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merged()["commit_message"],
                         "* feat: add a feature\n\nWhy it matters.\n\n* fix: say it better")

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
        script = self.root / "native-evidence-remote"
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
        with patch.object(land, "EVIDENCE_REMOTE", script):
            self.assertEqual(self.run_land(), 0, self.output)
        calls = (self.root / "evidence-calls").read_text().splitlines()
        self.assertEqual(calls, [f"--remote buildhost --task {busy} clean --if-idle",
                                 f"--remote buildhost --task {landed} clean --if-idle"])
        self.assertIn("cleaned native-evidence task landed from buildhost", self.output)
        self.assertIn("left native-evidence task busy on buildhost: task busy has a session running",
                      self.output)

    def test_expected_head_refuses_a_push_since_review(self):
        reviewed = self.remote_head()
        current = self.commit("follow-up after review")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land("--expect-head", reviewed), land.HEAD_MOVED, self.output)
        self.assertIn(reviewed[:12], self.output)
        self.assertIn(current[:12], self.output)
        self.assertIsNone(self.merged())

    def test_expected_head_stays_fixed_when_github_reports_a_conflict(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        self.pr(mergeable_state="dirty")
        self.assertEqual(self.run_land("--expect-head", head), land.CONFLICT, self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertEqual(self.merge_attempts(), [])

    def test_expected_head_stays_fixed_when_main_moves_during_the_merge(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED, "dirty": True}]))
        self.assertEqual(self.run_land("--expect-head", head), land.CONFLICT, self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertEqual(self.merge_attempts(), [head])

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
        first = {2: "first replacement\n", 3: "first again\n", 11: "retained\n"}
        self.squash_stale("long.txt", self.lines(), self.lines(first),
                          self.lines({10: "feature edit\n", 11: "retained\n"}),
                          later=self.lines({**first, 2: "second replacement\n", 3: "second again\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_restoring_a_hunk_and_a_later_adjacent_edit_is_refused(self):
        first = {2: "first replacement\n", 3: "first again\n", 11: "retained\n"}
        self.squash_stale("long.txt", self.lines(), self.lines(first),
                          self.lines({10: "feature edit\n", 11: "retained\n"}),
                          later=self.lines({**first, 2: "second replacement\n", 3: "second again\n", 4: "new line 4\n"}))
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
                          self.lines({2: "line 2\nmain's addition\nand more\n", 11: "main's line 11\n"}),
                          self.lines({10: "feature's line 10\n", 11: "main's line 11\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)
        self.assertIsNone(self.merged())

    def test_an_edit_that_puts_one_line_of_a_larger_change_back_lands(self):
        # Reworking main's new code can arrive at a line it replaced (#11741).
        self.squash_stale("long.txt", self.lines(),
                          self.lines({2: "main's line 2\n", 11: "main's line 11\n"}),
                          self.lines({10: "feature's line 10\n", 11: "main's line 11\n"}))
        self.assertEqual(self.run_land(), 0, self.output)

    def test_one_line_put_back_for_a_block_is_refused(self):
        guards = "".join(f"main's guard {n}\n" for n in range(10))
        self.squash_stale("long.txt", self.lines(),
                          self.lines({2: guards, 11: "main's line 11\n"}),
                          self.lines({10: "feature's line 10\n", 11: "main's line 11\n"}))
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_a_conflict_resolved_to_the_older_side_is_refused_for_one_line(self):
        self.advance_main("long.txt", self.lines())
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        (self.repo / "long.txt").write_text(self.lines({3: "feature's line 3\n"}))
        self.commit("feat: edit the file")
        self.advance_main("long.txt", self.lines({2: "main's line 2\n", 11: "main's line 11\n"}))
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "-X", "ours", "origin/main")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("long.txt lacks", self.output)

    def test_removing_lines_from_another_hunk_does_not_implicate_a_retained_addition(self):
        before = self.TOP + self.BOTTOM + self.lines()
        after = self.TOP + self.B + self.BOTTOM + self.lines({11: "main's line 11\n"})
        branch = self.TOP + self.B + self.C + self.BOTTOM + self.lines({11: "feature's line 11\n"})
        self.squash_stale("code.rs", before, after, branch)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_branch_that_restores_a_deletion_but_keeps_another_hunk_is_refused(self):
        self.squash_stale("long.txt", self.lines(),
                          self.lines({2: "", 3: "", 11: "main's line 11\n"}),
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
        block = "shared a\nshared b\nshared c\nold\nolder\nshared d\nshared e\nshared f\n"
        before = "first block\n" + block + "second block\n" + block + self.lines()
        after = before.replace("old\nolder\n", "current\nnewer\n", 1).replace("line 5\n", "retained\n")
        self.squash_stale("long.txt", before, after, after.replace("current\nnewer\n", "old\nolder\n", 1))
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

    def test_a_protocol_bump_on_main_during_the_landing_refuses_it(self):
        self.protocol_feature()
        head = self.remote_head()
        original = land.pr_commits

        def main_moves(*args):
            self.advance_main(protocol=(6, [6], [5, 6]))
            return original(*args)

        with patch.object(land, "pr_commits", main_moves):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fails the older-client check", self.output)
        self.assertIn("proven at protocol 5, not 6", self.output)
        self.assertEqual(self.remote_head(), head)
        self.assertIsNone(self.merged())

    def test_a_changed_protocol_contract_is_checked_against_main(self):
        # The repository's own contract, unchanged on main and edited by the PR.
        contract = land.protocol_contract
        paths = (*contract.SELECTION, contract.CAPABILITY_WIRE_SOURCE, contract.FIXTURES,
                 contract.CAPABILITY_FIXTURES, "tests/fixtures/wire-formats",
                 str(land.older_clients.OLDER_CLIENTS))
        self.git(self.repo, "switch", "-q", "main")
        for path in paths:
            source, copy = ROOT / path, self.repo / path
            copy.parent.mkdir(parents=True, exist_ok=True)
            shutil.copytree(source, copy, dirs_exist_ok=True) if source.is_dir() else shutil.copy(source, copy)
        self.commit("feat: the protocol")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "merge", "-q", "--no-edit", "main")
        ipc = self.repo / "src/terminal/ipc.rs"
        text = ipc.read_text()
        ipc.write_text(text + "\n// A comment is not part of the contract.\n")
        self.commit("docs: explain the protocol")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        ipc.write_text(re.sub(r"(pub enum ClientRequest \{)", r"\1\n    Unnumbered,", text, count=1))
        self.assertNotEqual(ipc.read_text(), text)
        self.commit("feat: another request")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fails the protocol contract", self.output)
        self.assertIn("without a new protocol number", self.output)
        self.assertIsNone(self.merged())

    def test_a_link_that_would_stop_the_website_is_refused_unless_main_has_it(self):
        def guide(where, text):
            (where / "docs").mkdir(exist_ok=True)
            (where / "docs/guide.md").write_text(f"# Guide\n\n## Marks\n\n{text}\n")
            (where / "website/lib").mkdir(parents=True, exist_ok=True)
            (where / "website/lib/docs.js").write_text('file: "guide.md",\n')

        guide(self.repo, "See [marks](#marks) and [more](#more).")
        self.commit("docs: a guide")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("which stops the website deploying: docs/guide.md: #more names no heading of docs/guide.md", self.output)
        self.assertIsNone(self.merged())
        # Once main has that link, another change to the guide lands.
        self.git(self.repo, "push", "-q", "origin", "feature:main")
        guide(self.repo, "See [marks](#marks) and [more](#more), or not.")
        self.commit("docs: say less")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def tree_checks(self, listed="one\n", script="scripts/script-contracts", text=FAKE_CONTRACTS):
        """Put a check of the whole tree on main and the feature branch, and its checkouts in self.checkouts."""
        self.checkouts = self.root / "checkouts"
        self.checkouts.mkdir()
        directory = patch.object(land, "TREE_DIRECTORY", str(self.checkouts))
        directory.start()
        self.addCleanup(directory.stop)
        self.git(self.repo, "switch", "-q", "main")
        (self.repo / script).parent.mkdir(exist_ok=True)
        (self.repo / script).write_text(text.replace("one\n", listed))
        (self.repo / "parts").mkdir()
        (self.repo / "parts/one").write_text("1\n")
        self.commit("test: check the tree")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "merge", "-q", "--no-edit", "main")
        self.git(self.repo, "push", "-q", "origin", "feature")

    def push_feature(self, message="feat: another part", **files):
        for path, text in files.items():
            target = self.repo / path.replace("__", "/")
            target.parent.mkdir(parents=True, exist_ok=True)
            target.unlink() if text is None else target.write_text(text)
        self.commit(message)
        self.git(self.repo, "push", "-q", "origin", "feature")

    def assertTidied(self):
        self.assertEqual(list(self.checkouts.iterdir()), [])

    def test_a_merge_that_fails_a_check_both_sides_pass_is_refused(self):
        self.tree_checks()
        # The PR lists a part that main meanwhile removes.
        self.push_feature(parts__two="2\n", **{"scripts__script-contracts": LISTS_TWO})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.advance_main("parts/three", "3\n")
        other = self.root / "other"
        (other / "scripts/script-contracts").write_text(FAKE_CONTRACTS.replace("root =", "LISTED += 'three'\nroot ="))
        self.commit("feat: list three", other)
        self.git(other, "push", "-q", "origin", "main")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertTidied()

        (self.root / "merged.json").unlink()
        (other / "parts/one").unlink()
        (other / "scripts/script-contracts").write_text(
            FAKE_CONTRACTS.replace("root =", "LISTED = 'three'\nroot ="))
        self.commit("feat: drop one", other)
        self.git(other, "push", "-q", "origin", "main")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("#7 merged with the current main would fail its script contracts", self.output)
        self.assertIn("`scripts/script-contracts verify` fails; mend the names it gives, or the suites' entries", self.output)
        self.assertIn("  refused: two: unlisted\n", self.output)
        self.assertNotIn("refused: one", self.output)
        self.assertIsNone(self.merged())
        self.assertTidied()

    def test_what_main_already_fails_stops_nobody_but_more_of_it_does(self):
        self.tree_checks(listed="one\ngone\n")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("`scripts/script-contracts verify` already fails on main, and #7 adds nothing to that",
                      self.output)
        (self.root / "merged.json").unlink()
        self.push_feature(parts__stray="")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("fails beyond what main already does", self.output)
        self.assertIn("refused: stray: unlisted", self.output)
        self.assertNotIn("refused: gone", self.output)
        self.assertIsNone(self.merged())
        self.assertTidied()

    def test_the_branchs_own_edit_of_the_list_is_what_counts(self):
        self.tree_checks(listed="one\ngone\nlost\n")
        # It mends one of main's two problems, then both.
        self.push_feature(**{"scripts__script-contracts": FAKE_CONTRACTS.replace("one\n", "one\ngone\n")})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("already fails on main", self.output)
        self.push_feature(**{"scripts__script-contracts": FAKE_CONTRACTS})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("script-contracts", self.output)
        self.push_feature(**{"scripts__script-contracts": FAKE_CONTRACTS.replace("one\n", "one\nabsent\n")})
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.assertIn("refused: absent: missing", self.output)

    def test_a_dry_run_names_the_script_suites_that_test_the_change(self):
        self.tree_checks()
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("script suites", self.output)
        # The branch adds the suite, so main's list doesn't have it.
        self.push_feature(**{"scripts__script-contracts": FAKE_CONTRACTS.replace("SUITES = []", "SUITES = ['build host', 'doctor']")})
        with patch.dict(os.environ, {"GH_TOKEN": "secret"}):
            self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("script suites on #7 only after it lands: build host, doctor. Run them on the branch first, "
                      "about 90 s:\n  mise run test:scripts --base origin/main\n", self.output)
        self.assertTidied()
        # A plan that fails stops nothing, and a landing has no use for the names.
        self.push_feature(**{"scripts__script-contracts": FAKE_CONTRACTS.replace("SUITES = []", "SUITES = None")})
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("could not tell which script suites test #7", self.output)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertNotIn("script suites", self.output)
        self.assertTidied()

    def test_a_check_only_the_branch_has_runs_and_one_it_drops_does_not(self):
        self.tree_checks()
        self.push_feature(**{"scripts__check-credential-guard": "raise SystemExit('names a token')\n"})
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("`scripts/check-credential-guard` fails; leave credentials", self.output)
        self.assertIn("  names a token", self.output)
        self.push_feature(**{"scripts__check-credential-guard": None, "scripts__script-contracts": None})
        with patch.object(land, "unpacked", side_effect=AssertionError("nothing to check")):
            self.assertEqual(self.run_land(), 0, self.output)

    def test_unittests_own_wording_does_not_count_as_a_new_problem(self):
        suite = """import unittest


class Inventory(unittest.TestCase):
    def test_every_part_is_listed(self):
        from pathlib import Path
        found = {path.name for path in (Path(__file__).parent.parent / "parts").iterdir()}
        self.assertEqual(found, {"one"}, "classify each part")


unittest.main()
"""
        self.tree_checks(script="tests/fixture_home_guard.py", text=suite)
        self.push_feature(parts__a="", parts__b="", parts__c="")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("`tests/fixture_home_guard.py Inventory` fails; classify each new fixture", self.output)
        for part in "abc":
            self.assertRegex(self.output, rf"(?m)^  '{part}'")
        self.assertNotIn("Traceback", self.output)
        self.git(self.repo, "push", "-q", "origin", "feature:main")
        # The PR mends part of what main now fails, and moves its lines.
        self.push_feature(parts__a=None, parts__c=None, **{"tests__fixture_home_guard.py": "# Parts\n\n" + suite})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("already fails on main", self.output)
        (self.root / "merged.json").unlink()
        self.push_feature(parts__d="")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertRegex(self.output, r"(?m)^  'd'")

    def test_mending_either_side_of_a_difference_is_not_a_new_problem(self):
        def suite(*listed):
            return ("import unittest\nfrom pathlib import Path\n\n\nclass Inventory(unittest.TestCase):\n"
                    "    def test_every_part_is_listed(self):\n"
                    "        found = {path.name for path in (Path(__file__).parent.parent / 'parts').iterdir()}\n"
                    f"        self.assertEqual(found, {set(listed)!r}, 'classify each part')\n\n\nunittest.main()\n")

        # Main has `one` unlisted and `gone` missing.
        self.tree_checks(script="tests/fixture_home_guard.py", text=suite("gone"))
        for mended, listed in (("one", ("one", "gone")), ("gone", ())):
            with self.subTest(mended=mended):
                self.push_feature(**{"tests__fixture_home_guard.py": suite(*listed)})
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertIn("already fails on main, and #7 adds nothing to that", self.output)
        self.push_feature(**{"tests__fixture_home_guard.py": suite("gone", "lost")})
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.assertRegex(self.output, r"(?m)^  'lost'")

    def test_a_main_repaired_during_the_check_is_not_compared_with_the_merge_before_it(self):
        self.tree_checks(listed="one\ngone\n")
        original = land.merged_tree

        def repaired_meanwhile(*args):
            # Another landing fetches main's repair once this one has merged.
            merged = original(*args)
            self.advance_main("scripts/script-contracts", FAKE_CONTRACTS)
            self.git(self.repo, "fetch", "-q", "origin")
            return merged

        head = self.remote_head()
        with patch.object(land, "merged_tree", repaired_meanwhile), contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertIsNone(land.check_merged_tree(self.repo, 7, head))
        self.assertIn("already fails on main", out.getvalue())
        self.assertTidied()

    def test_a_failure_main_could_not_be_compared_on_lands_and_is_shown(self):
        self.tree_checks()
        self.push_feature(parts__stray="")
        original = land.run_tree_checks
        for case in ("timeout", "unpacking"):
            runs = []

            def second_fails(private, checks):
                runs.append(checks)
                if len(runs) == 1:
                    return original(private, checks)
                if case == "unpacking":
                    raise OSError("no space left")
                return dict.fromkeys(checks)

            with self.subTest(case=case), patch.object(land, "run_tree_checks", second_fails):
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertIn("`scripts/script-contracts verify` fails on #7 merged with main, and nothing says "
                              "whether main fails it too; landing anyway:\n  refused: stray: unlisted\n", self.output)
                self.assertIn("took over" if case == "timeout" else "no space left", self.output)
                self.assertTidied()

    def test_a_tree_a_killed_landing_left_goes_after_a_day(self):
        self.tree_checks()
        old, recent, other = (self.checkouts / name for name in ("land-pr-tree-old", "land-pr-tree-new", "else"))
        for path in (old, recent, other):
            (path / "tree").mkdir(parents=True)
        for path in (old, other):
            os.utime(path, (time.time() - land.TREE_LEFT_SECONDS - 60,) * 2)
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertEqual({path.name for path in self.checkouts.iterdir()}, {"land-pr-tree-new", "else"})

    def test_a_check_that_takes_too_long_is_ended_and_stops_no_landing(self):
        self.tree_checks(text="import subprocess, sys\n"
                              "child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(600)'])\n"
                              f"open({str(self.root / 'child')!r}, 'w').write(str(child.pid))\nchild.wait()\n")
        with patch.object(land, "TREE_SECONDS", 2):
            self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("scripts/script-contracts took over 2 s on #7 merged with main; landing without that check",
                      self.output)
        self.assertGone(int((self.root / "child").read_text()))
        self.assertTidied()

    def assertGone(self, pid):
        """A killed grandchild ends at once, then waits for init to reap it."""
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                state = Path(f"/proc/{pid}/stat").read_text().rpartition(")")[2].split()[0]
            except (FileNotFoundError, ProcessLookupError):
                return
            if state in "ZX":
                return
            time.sleep(0.02)
        self.fail(f"process {pid} is still running")

    def test_a_tree_that_cannot_be_unpacked_whole_stops_no_landing(self):
        self.tree_checks(listed="one\ngone\n")
        (self.root / "bin/tar").write_text("#!/bin/sh\nhead -c 100 >/dev/null\nexit 2\n")
        (self.root / "bin/tar").chmod(0o755)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertRegex(self.output, r"could not check #7 merged with main whole \(.*\); landing without that")
        self.assertTidied()

    def test_a_check_gets_no_token_and_a_home_of_its_own(self):
        record = self.root / "environment"
        self.tree_checks(text="import json, os, sys\n"
                              f"json.dump([dict(os.environ), os.getcwd(), sys.argv[1:]], open({str(record)!r}, 'w'))\n")
        with patch.dict(os.environ, {"GH_TOKEN": "secret", "GITHUB_TOKEN": "secret", "SSH_AUTH_SOCK": "/agent"}):
            self.assertEqual(self.run_land(), 0, self.output)
        environment, directory, arguments = json.loads(record.read_text())
        # Python itself adds LC_CTYPE where LANG names no UTF-8.
        self.assertEqual(set(environment) - {"LC_CTYPE"}, {"PATH", "LANG", "HOME", "TMPDIR"})
        private = Path(directory).parent
        self.assertEqual(private.parent, self.checkouts)
        self.assertEqual((environment["HOME"], environment["TMPDIR"]), (str(private / "home"), str(private / "tmp")))
        self.assertEqual(arguments, ["verify"])
        self.assertTidied()

    def test_a_terminated_landing_ends_its_checks_and_leaves_nothing(self):
        # Told to end while the check runs, as a session that closes does.
        self.tree_checks(text="import os, signal, time\n"
                              f"open({str(self.root / 'child')!r}, 'w').write(str(os.getpid()))\n"
                              "os.kill(os.getppid(), signal.SIGTERM)\ntime.sleep(600)\n")
        self.addCleanup(signal.signal, signal.SIGTERM, signal.signal(signal.SIGTERM, land.terminated))
        with self.assertRaises(SystemExit) as ended:
            self.run_land()
        self.assertEqual(ended.exception.code, 128 + signal.SIGTERM)
        self.assertGone(int((self.root / "child").read_text()))
        self.assertIsNone(self.merged())
        self.assertTidied()

    def test_main_moving_during_the_merge_has_the_new_merge_checked(self):
        self.tree_checks()
        self.push_feature(parts__two="2\n", **{"scripts__script-contracts": LISTS_TWO})
        original = land.merge

        def racing(*args):
            self.advance_main("parts/stray", "")
            return original(*args)

        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        with patch.object(land, "merge", racing):
            self.assertEqual(self.run_land(), 0, self.output)  # Main itself has the stray part.
        self.assertIn("already fails on main", self.output)

        (self.root / "merged.json").unlink()
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        other = self.root / "other"

        def dropping(*args):
            self.git(other, "pull", "-q", "origin", "main")
            for name in ("one", "stray"):
                (other / "parts" / name).unlink()
            (other / "scripts/script-contracts").write_text(FAKE_CONTRACTS.replace("root =", "LISTED = ''\nroot ="))
            self.commit("feat: drop every part", other)
            self.git(other, "push", "-q", "origin", "main")
            return original(*args)

        with patch.object(land, "merge", dropping):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("refused: two: unlisted", self.output)
        self.assertIsNone(self.merged())
        self.assertTidied()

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

    def test_what_main_adds_while_it_is_merged_in_is_not_taken_back(self):
        self.advance_main("unrelated.txt", "x\n")
        merged_in = self.git(self.origin, "rev-parse", "refs/heads/main")
        original = land.merged_tree

        def moved_meanwhile(*args):
            # Another worktree fetches a newer main once the merge's tree is made.
            tree = original(*args)
            if not (self.root / "other/added.txt").exists():
                self.advance_main("added.txt", "added\n")
                self.git(self.repo, "fetch", "-q", "origin")
            return tree

        with patch.object(land, "merged_tree", moved_meanwhile):
            self.assertEqual(self.run_land("--update"), 0, self.output)
        head = self.merged()["sha"]
        landed = self.git(self.origin, "merge-tree", "--write-tree", "refs/heads/main", head)
        self.assertEqual(self.git(self.origin, "ls-tree", "--name-only", landed, "added.txt", "unrelated.txt"),
                         "added.txt\nunrelated.txt")
        self.assertEqual(self.git(self.origin, "rev-parse", f"{head}^2"), merged_in)

    def states(self, *answers):
        (self.root / "states.json").write_text(json.dumps(answers))

    def test_it_waits_for_github_to_work_out_whether_a_head_merges(self):
        head = self.remote_head()
        self.states("unknown", "unknown")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual((self.sleeps, self.merge_attempts()), ([land.SETTLE] * 2, [head]))

    def test_a_conflict_github_still_reports_after_the_push_is_an_old_answer(self):
        self.advance_main("unrelated.txt", "x\n")
        self.states("dirty", "dirty", "unknown")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.sleeps, [land.SETTLE] * 2)
        self.assertEqual(self.git(self.origin, "rev-list", "--count", "--merges", "refs/heads/feature"), "1")

    def test_a_github_that_never_says_is_asked_to_merge_anyway(self):
        self.states(*["unknown"] * land.SETTLE_READS)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(len(self.sleeps), land.SETTLE_READS - 1)

    def test_a_pr_made_a_draft_while_this_pushes_is_not_landed(self):
        self.advance_main("unrelated.txt", "x\n")
        original = land.push

        def withdrawn(root, branch, commit):
            original(root, branch, commit)
            self.pr(draft=True)

        with patch.object(land, "push", withdrawn):
            self.assertEqual(self.run_land("--update"), land.REFUSED, self.output)
        self.assertIn("is a draft", self.output)
        self.assertEqual(self.merge_attempts(), [])

    def test_a_push_by_someone_else_after_this_runs_own_is_not_landed(self):
        self.advance_main("unrelated.txt", "x\n")
        original = land.push

        def followed(root, branch, commit):
            original(root, branch, commit)
            other = self.root / "racer"
            self.git(self.root, "clone", "-q", "-b", "feature", str(self.origin), str(other))
            self.commit("someone else's push", other)
            self.git(other, "push", "-q", "origin", "feature")

        with patch.object(land, "push", followed):
            self.assertEqual(self.run_land("--update"), land.HEAD_MOVED, self.output)
        self.assertEqual(self.merge_attempts(), [])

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

    def test_a_dry_run_reports_everything_in_the_way(self):
        self.squash_onto_moved_main()
        (self.repo / "feature.txt").write_text("edited\n")
        self.hold("ui-build: only the repair lands")
        found = ("only the repair lands", "uncommitted", "would undo work already on main", "defines the same name twice",
                 "breaks a link")
        with patch.object(land, "defined_twice", return_value=["a.rs: run"]), \
                patch.object(land, "docs_problems", return_value=["docs/a.md: gone"]):
            self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
            for message in found:
                self.assertEqual(self.output.count(message), 1, self.output)
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertNotIn("would undo", self.output)
        self.assertIsNone(self.merged())

    def test_a_dry_run_reports_a_conflict_with_the_rest(self):
        self.advance_main("feature.txt", "main's own\n")
        (self.repo / "feature.txt").write_text("edited\n")
        self.assertEqual(self.run_land("--dry-run"), land.CONFLICT, self.output)
        self.assertIn("uncommitted", self.output)

    def test_a_dry_run_says_what_it_found_when_something_else_ends_it(self):
        (self.repo / "feature.txt").write_text("edited\n")
        for error, status in ((land.Stop(1, "GitHub is down"), 1), (OSError("no space"), 1)):
            with self.subTest(error=error), patch.object(land, "check_merged_tree", side_effect=error):
                self.assertEqual(self.run_land("--dry-run"), status, self.output)
                self.assertEqual(self.output.count("uncommitted"), 1, self.output)
                self.assertIn(str(error), self.output)

    def test_a_dry_run_says_that_a_pinned_landing_would_be_refused(self):
        self.advance_main("unrelated.txt", "x\n")
        self.pr(mergeable_state="dirty")
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("--expect-head refuses", self.output)
        self.assertEqual(self.run_land("--expect-head", self.remote_head()), land.CONFLICT, self.output)

    def test_a_refused_landing_pushes_nothing(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        self.hold("ui-build: only the repair lands")
        self.assertEqual(self.run_land("--update"), land.REFUSED, self.output)
        (self.repo / "feature.txt").write_text("edited\n")
        self.assertEqual(self.run_land("--update", "--during-hold", "ui-build"), land.REFUSED, self.output)
        self.assertEqual(self.remote_head(), head)

    def test_a_draft_can_be_checked_but_not_landed(self):
        self.pr(draft=True)
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("is a draft", self.output)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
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

    def test_dry_run_of_an_update_github_needs_reports_the_push(self):
        self.advance_main("unrelated.txt", "x\n")
        self.pr(mergeable_state="dirty")
        head = self.remote_head()
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("feature with main merged in", self.output)
        self.assertEqual((self.remote_head(), self.merged()), (head, None))

    def test_github_refusing_the_merge_is_a_refusal(self):
        (self.root / "merge-error").write_text("gh: Pull Request is not mergeable (HTTP 405)")
        self.assertEqual(self.run_land(), land.REFUSED)
        self.assertIn("HTTP 405", self.output)

    BASE_MOVED = "gh: Base branch was modified. Review and try the merge again. (HTTP 405)"

    def merge_attempts(self):
        path = self.root / "merge-attempts"
        return [json.loads(line)["sha"] for line in path.read_text().splitlines()] if path.exists() else []

    def test_main_moving_during_the_merge_retries_it_once_at_the_same_head(self):
        head = self.remote_head()
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual(self.merge_attempts(), [head, head])
        self.assertEqual(self.merged()["sha"], head)
        self.assertEqual(self.sleeps, [land.MINIMUM_WAIT])

    def test_a_hold_that_begins_as_main_moves_stops_the_second_merge(self):
        head = self.remote_head()
        (self.root / "merge-errors.json").write_text(json.dumps([{"error": self.BASE_MOVED}]))
        with patch.object(land, "sleep", lambda _: self.hold("ui-build: only the repair lands")):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertEqual(self.merge_attempts(), [head])

    def test_a_hold_stops_an_update_before_it_is_pushed(self):
        head = self.remote_head()
        self.advance_main("unrelated.txt", "x\n")
        closing = land.closing_issues

        def held_meanwhile(*args):
            self.hold("ui-build: only the repair lands")
            return closing(*args)

        with patch.object(land, "closing_issues", held_meanwhile):
            self.assertEqual(self.run_land("--update"), land.REFUSED, self.output)
        self.assertEqual(self.remote_head(), head)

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

    # ---- Main's script contracts ---------------------------------------------

    def script_run(self, number, sha, conclusion, log="", event="push", title=""):
        jobs = [{"id": number * 10, "name": "Script contracts 1", "status": "completed", "conclusion": conclusion, "steps": [],
                 "log": "##[group]Run suites\n" + log + "\n##[error]Process completed with exit code 1."}]
        return {"id": number, "event": event, "head_sha": sha, "status": "completed" if conclusion else "in_progress",
                "conclusion": conclusion, "display_title": title, "html_url": f"https://runs/{number}", "jobs": jobs}

    def red_scripts(self, *newer):
        """Main's script contracts pass once, then fail at its next two commits."""
        self.tree_checks()
        self.git(self.repo, "switch", "-q", "main")
        shas = [self.git(self.repo, "rev-parse", "HEAD"),
                *(self.commit(subject) for subject in ("feat: break the rehearsal (#5)", "docs: say more (#6)"))]
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        log = "FAIL: test_launch (__main__.T.test_launch)\nupdate rehearsal 2/3: FAIL (exit 1)"
        self.runs_of_scripts(*newer, self.script_run(3, shas[2], "failure", log), self.script_run(9, shas[2], "cancelled"),
                             self.script_run(2, shas[1], "failure", log), self.script_run(1, shas[0], "success"))
        self.sentinel(issue=9099)
        reader = self.repo / "scripts/gh-test-sentinel"
        reader.write_text(FAKE_SENTINEL)
        reader.chmod(0o755)
        (self.repo / ".git/info/exclude").write_text("/scripts/gh-test-sentinel\n")
        return shas

    def runs_of_scripts(self, *runs):
        (self.root / "script-runs.json").write_text(json.dumps(runs))

    def selects(self, *suites, every=False, persons=()):
        self.push_feature(**{"scripts__script-contracts": FAKE_CONTRACTS.replace("SUITES = []", f"SUITES = {list(suites)}").replace(
            "EVERY, PERSONS = False, []", f"EVERY, PERSONS = {every}, {list(persons)}")})

    def test_a_landing_says_last_that_mains_script_contracts_fail(self):
        shas = self.red_scripts(self.script_run(4, "d" * 40, None))
        self.selects("build host")
        for arguments in (["--dry-run"], []):
            with self.subTest(arguments=arguments):
                self.assertEqual(self.run_land(*arguments), 0, self.output)
                # Git abbreviates as it likes.
                last = self.output[self.output.index("land-pr: main's script contracts fail since "):]
                self.assertRegex(last, rf"^land-pr: main's script contracts fail since {shas[1][:7]}\w* feat: break the rehearsal "
                                       rf"\(#5\) \(#9099\), last at {shas[2][:12]}, https://runs/3:\n"
                                       r"  update rehearsal 2/3: FAIL \(exit 1\)\n    FAIL: test_launch \(__main__.T.test_launch\)\n"
                                       r"GitHub is running them again at dddddddddddd\n$")
        self.assertIsNotNone(self.merged())

    def test_it_says_so_too_when_something_else_stops_the_landing(self):
        self.red_scripts()
        self.push_feature(parts__stray="")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("refused: stray: unlisted", self.output)
        self.assertIn("main's script contracts fail since", self.output)

    def test_scripts_that_pass_or_cannot_be_read_stop_nothing(self):
        self.red_scripts()
        self.selects("update rehearsal")
        failed = json.loads((self.root / "script-runs.json").read_text())
        self.runs_of_scripts(self.script_run(5, "e" * 40, "cancelled"), self.script_run(4, "d" * 40, "success"), *failed)
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("script contracts", self.output)
        (self.root / "script-runs.json").write_text('"refused"')
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("whether main's script contracts pass could not be read: gh: Server Error (HTTP 502)", self.output)

    def test_a_change_to_what_a_failing_suite_tests_waits_for_its_repair(self):
        self.red_scripts()
        self.selects("build host", "update rehearsal")
        for arguments in (["--dry-run"], []):
            self.assertEqual(self.run_land(*arguments), land.REFUSED, self.output)
            self.assertIn("#7 changes what update rehearsal tests, where nobody would see what else it breaks. Land the fix first; "
                          'if this PR is the fix, add "Repairs #9099" to its description; ', self.output)
        self.assertIsNone(self.merged())
        self.assertEqual(self.run_land("--dry-run", "--allow-red-main"), 0, self.output)
        self.assertIn("main's script contracts fail since", self.output)
        # Without the issue's number there is still a way on.
        self.sentinel(issue=None, snapshot=None)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("Land the fix first; if this PR is the fix, or if it cannot make that failure worse, pass --allow-red-main", self.output)
        # Every suite runs for a file that none declares, which says nothing of this one.
        self.selects("build host", "update rehearsal", every=True)
        self.assertEqual(self.run_land(), 0, self.output)

    def test_the_repair_of_a_failing_suite_lands_and_lets_others_follow(self):
        self.red_scripts()
        self.selects("update rehearsal")
        self.pr(body="Repairs #9099")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("#7 says it repairs that", self.output)
        self.assertIn("\n\nRepairs #9099", self.merged()["commit_message"])
        # So it does where the plan has every suite, as #11867's had.
        (self.root / "merged.json").unlink()
        self.selects("update rehearsal", every=True)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("\n\nRepairs #9099", self.merged()["commit_message"])
        # The next one finds it on main, whose run of it hasn't ended.
        self.selects("update rehearsal")
        self.pr()
        self.git(self.repo, "switch", "-q", "main")
        self.commit("fix: mend the rehearsal\n\nRepairs #9099")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("on main says it repairs that, and awaits a run", self.output)
        # A second repair says so on main too, in case the first did not do.
        (self.root / "merged.json").unlink()
        self.pr(body="Repairs #9099")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("\n\nRepairs #9099", self.merged()["commit_message"])

    def test_a_github_that_does_not_answer_holds_no_landing_up(self):
        self.red_scripts()
        self.selects("update rehearsal", persons=["update rehearsal"])
        daily = land.rust_ci.NamedScriptRequests.WORKFLOW
        self.push_feature(**{daily.replace("/", "__"): (land.ROOT / daily).read_text()})
        answered = threading.Event()
        self.addCleanup(answered.set)
        with patch.object(land, "SCRIPTS_SECONDS", 0.2), \
                patch.object(land.rust_ci.Requests, "runs", lambda *_, **__: answered.wait(HANGS) and []):
            started = time.monotonic()
            self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertLess(time.monotonic() - started, HANGS / 2)
        self.assertIn("whether main's script contracts pass could not be read: GitHub took over 0.2 s", self.output)
        self.assertIn("GitHub could not be asked about them: it took over 0.2 s", self.output)
        # Nor does the thread that still waits for it keep the process.
        self.assertTrue(all(thread.daemon for thread in threading.enumerate() if thread is not threading.main_thread()))
        # Main's failure is still told where only the issue can't be read in time.
        reader = self.repo / "scripts/gh-test-sentinel"
        reader.write_text(f"#!/usr/bin/python3\nimport time\ntime.sleep({HANGS})\n")
        with patch.object(land, "SCRIPTS_SECONDS", 3):
            self.assertEqual(self.run_land("--allow-red-main"), 0, self.output)
        self.assertRegex(self.output, r"main's script contracts fail since \w+ feat: break the rehearsal \(#5\), last at")

    def test_a_dry_run_says_which_suites_an_agents_session_does_not_run_whole(self):
        self.tree_checks()
        daily = land.rust_ci.NamedScriptRequests.WORKFLOW
        self.assertIn(f"format('{land.rust_ci.NamedScriptRequests.TITLE}{{0}}', inputs.suites)", (land.ROOT / daily).read_text())
        self.assertEqual(land.sentinel.github_runs.PARTIAL[daily], land.rust_ci.NamedScriptRequests.TITLE)
        self.selects("doctor", "update rehearsal", persons=["update rehearsal"])
        # Before the workflow took names, it had a job called `suites`.
        for workflow in (None, "on:\n  workflow_dispatch:\njobs:\n  suites:\n    name: Every suite\n"):
            if workflow:
                self.push_feature(**{daily.replace("/", "__"): workflow})
            self.assertEqual(self.run_land("--dry-run"), 0, self.output)
            self.assertIn("GitHub can run them on the branch once main is merged into it", self.output)
        self.push_feature(**{daily.replace("/", "__"): (land.ROOT / daily).read_text()})
        head = self.git(self.repo, "rev-parse", "HEAD")
        asks = "\n  gh workflow run script-contracts-daily.yml -R o/r --ref feature -f suites='update rehearsal'\n"
        title = "Script suites: update rehearsal"
        ran = functools.partial(self.script_run, 5, head, event="workflow_dispatch", title=title)
        for runs, said in (([], asks), ([ran("cancelled")], asks), ([ran("success") | {"display_title": "Script suites: doctor"}], asks),
                           ([ran(None)], f"GitHub is running them at {head[:12]}: https://runs/5"),
                           ([ran("success")], "with the tests an agent's session skips, and they pass: https://runs/5"),
                           ([ran("success") | {"display_title": "Daily script contracts"}], "and they pass"),
                           ([ran("failure", "FAIL: test_launch (x)\nupdate rehearsal: FAIL (exit 1)")],
                            f"on GitHub they fail at {head[:12]}, https://runs/5:\n  update rehearsal: FAIL (exit 1)\n    FAIL: test_launch"),
                           ("refused", "GitHub could not be asked about them")):
            with self.subTest(said=said):
                (self.root / "script-runs.json").write_text(json.dumps(runs))
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertIn(said, self.output)
                self.assertEqual(asks in self.output, said is asks)
        self.assertEqual(self.gh_calls("workflow run"), [])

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
                          '[dependencies]\ncagents-build-meta = { path = "crates/build-meta" }\n'
                          'widgets = { package = "cagents-widgets", path = "crates/widgets", '
                          'optional = true }\n[workspace.dependencies]\n'
                          'ids = { package = "cagents-ids", path = "crates/ids" }\n',
            "crates/build-meta/Cargo.toml": '[package]\nname = "cagents-build-meta"\n',
            "crates/widgets/Cargo.toml": '[package]\nname = "cagents-widgets"\n',
            "crates/host/Cargo.toml": '[package]\nname = "cagents-host"\n[dependencies]\n'
                                      'shared = { package = "cagents-os", path = "../os" }\nrusqlite = "0.37"\n',
            "crates/os/Cargo.toml": '[package]\nname = "cagents-os"\n',
            "crates/ids/Cargo.toml": '[package]\nname = "cagents-ids"\n',
            "crates/dictate/Cargo.toml": '[package]\nname = "cagents-dictate"\n'
                                         '[build-dependencies]\ncagents-build-meta = { path = "../build-meta" }\n'
                                         '[target.\'cfg(unix)\'.dependencies]\nids = { workspace = true }\n'
                                         '[target.\'cfg(windows)\'.dependencies]\nwin = { package = "cagents-os", '
                                         'path = "../os" }\n',
            # The cef and editor lanes build no root package.
            "crates/ceditor/Cargo.toml": '[package]\nname = "ceditor"\n'
                                         '[build-dependencies]\ncagents-build-meta = { path = "../build-meta" }\n',
            "crates/browser/Cargo.toml": '[package]\nname = "cagents-browser"\n'
                                         '[build-dependencies]\ncagents-build-meta = { path = "../build-meta" }\n'
                                         '[dependencies]\n'
                                         'cef-dll-sys = { path = "../../vendor/cef-dll-sys" }\n',
            "vendor/cef-dll-sys/Cargo.toml": '[package]\nname = "cef-dll-sys"\n',
            "vendor/cef-dll-sys/build.rs": 'let script = root.join("scripts/cef-dist");\n',
            "src/probe.rs": 'include_str!("../scripts/fixture_home.py");\n',
            # Patched in under a registry crate, as vendor/libsqlite3-sys is under rusqlite.
            "vendor/libsqlite3-sys/Cargo.toml": '[package]\nname = "libsqlite3-sys"\n',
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

    def test_a_pr_into_a_lane_main_already_fails_is_refused(self):
        self.sentinel(red=("host", "dictate"))
        # Reached through cagents-host's dependency on cagents-os, renamed.
        self.cargo_feature("crates/os/src/lib.rs")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("main's tests fail in the host lane at cccccccccccc (#3839)", self.output)
        self.assertIn('"Repairs #3839"', self.output)
        self.assertIn("--allow-red-main", self.output)
        self.assertIsNone(self.merged())
        self.assertEqual(self.sentinel_reads(), [["-R", "o/r"]])

    FAILED_LOG = json.dumps({"sha": "", "lane": "host", "result": "failed", "step": "tests", "diagnostics": [], "failed_tests": [
        {"target": "-p cagents-host --lib", "test": "app::keeps_it"}], "failed_targets": [], "skipped_tests": []})
    SHUT_DOWN = f"##[error]{land.sentinel.github_runs.RUNNER_SHUTDOWN}"

    def runs(self, *runs):
        """GitHub's runs for the PR's branch, newest first: (commit, {lane: how its Test step ended at each
        attempt, newest first, or None for going on})."""
        def job(number, lane, ended, attempt):
            log = self.SHUT_DOWN if ended == "shutdown" else self.FAILED_LOG
            ended = "failure" if ended == "shutdown" else ended
            return {"id": number, "name": f"Rust {lane}", "status": "completed" if ended else "in_progress", "log": log,
                    "steps": [{"name": "Build and lint", "conclusion": "success"}, {"name": "Test", "conclusion": ended}],
                    "conclusion": "failure" if ended == "cancelled" else ended, "run_attempt": attempt}
        numbers = itertools.count(100)
        (self.root / "runs.json").write_text(json.dumps([
            {"id": number, "head_sha": commit, "html_url": f"https://runs/{number}",
             # GitHub lists attempts in no order it promises.
             "jobs": [job(next(numbers), lane, ended, attempt) for lane, tries in lanes.items()
                      for attempt, ended in enumerate(reversed(tries if isinstance(tries, tuple) else (tries,)), 1)]}
            for number, (commit, lanes) in enumerate(runs, 1)]))

    def large_feature(self):
        """A PR with enough changed lines in the host lane to be worth a run."""
        self.sentinel(red=())
        self.cargo_feature("crates/host/src/lib.rs")
        (self.repo / "crates/host/src/lib.rs").write_text("line\n" * land.LARGE_CHANGE)
        self.commit("feat: grow")
        self.git(self.repo, "push", "-q", "origin", "feature")
        return self.remote_head()

    FAILED = ("#7's change failed the host lane on GitHub, https://runs/1:\n"
              "  test app::keeps_it in -p cagents-host --lib\n")

    def test_what_failed_for_the_change_is_named_and_stops_nothing(self):
        head = self.large_feature()
        failed, passed, going = "failure", "success", None
        for case, tries, told in (
                ("failed", failed, True), ("a rerun going on", (going, failed), True),
                ("a rerun that was cancelled", ("cancelled", failed), True),
                ("a rerun that passed", (passed, failed), False), ("a newer failure", (failed, passed), True),
                ("a rerun whose machine was shut down", ("shutdown", failed), True), ("passed", passed, False)):
            with self.subTest(case):
                self.runs((head, {"host": tries, "cli": failed}))  # The PR doesn't touch `cli`.
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertEqual(self.FAILED in self.output, told, self.output)
                self.assertNotIn("cli lane", self.output)
                self.assertNotIn("rust-ci request", self.output)
                self.assertEqual("still testing #7 in the host lane" in self.output, case == "a rerun going on")
        self.runs((head, {"host": passed}), (head, {"host": failed}))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("failed", self.output)
        self.runs((head, {"host": failed}))
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIsNotNone(self.merged())

    def test_a_large_change_without_a_run_is_told_the_command_and_lands(self):
        head = self.large_feature()
        for runs in ([], [(head, {"host": "cancelled"})], [(head, {"host": "shutdown"})]):  # Lost machines.
            with self.subTest(runs=runs):
                self.runs(*runs)
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertIn("\n  scripts/rust-ci request 7 --lanes host\n", self.output)
        self.runs((head, {"host": None}))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("rust-ci request", self.output)
        self.runs()
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_small_change_is_not_told_to_run_anything(self):
        self.sentinel(red=())
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertNotIn("rust-ci", self.output)

    def test_a_change_to_no_lane_asks_nothing_of_githubs_runs(self):
        self.cargo_feature("docs/guide.md", "scripts/unused.py")
        self.assertEqual(self.run_land(), 0, self.output)
        # Only how main's own script suites did.
        self.assertEqual([call for call in self.gh_calls("/actions/") if "/script-contracts.yml/" not in call[-1]], [])

    def test_a_run_counts_for_as_long_as_the_change_to_its_lane_stays_the_same(self):
        tested = self.large_feature()
        self.runs((tested, {"host": "failure"}))
        # Neither main's other work, even in the lane, nor the PR's own outside it changes what was tested.
        self.git(self.repo, "switch", "-q", "main")
        (self.repo / "crates/os/src").mkdir(parents=True)
        (self.repo / "crates/os/src/lib.rs").write_text("main\n")
        self.commit("fix: change the host")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "merge", "-q", "--no-edit", "main")
        (self.repo / "docs").mkdir()
        (self.repo / "docs/guide.md").write_text("guide\n")
        self.commit("docs: explain")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn(self.FAILED, self.output)
        # A rebase keeps it too, though the tested commit is in no branch now.
        self.git(self.repo, "reset", "-q", "--soft", "main")
        self.commit("feat: grow, in one commit")
        self.git(self.repo, "push", "-q", "--force", "origin", "feature")
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn(self.FAILED, self.output)
        (self.repo / "crates/host/src/lib.rs").write_text("mended\n" * land.LARGE_CHANGE)
        self.commit("fix: mend it")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("failed", self.output)
        self.assertIn("scripts/rust-ci request 7 --lanes host", self.output)

    def test_runs_that_cannot_be_read_stop_no_landing(self):
        self.large_feature()
        (self.root / "runs.json").write_text('"refused"')
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("could not be read: gh: Server Error (HTTP 502)", self.output)

    def mac_feature(self):
        """A PR that changes what the host lane builds, on a main that has the check for a Mac."""
        self.sentinel(red=())
        self.git(self.repo, "switch", "-q", "main")
        workflow = self.repo / land.rust_ci.MacosRequests.WORKFLOW
        workflow.parent.mkdir(parents=True)
        workflow.write_text("on: workflow_dispatch\n")
        base = self.commit("ci: check for a Mac")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "merge", "-q", "--no-edit", "main")
        self.cargo_feature("crates/host/src/lib.rs")
        self.mac_runs()
        return base, self.remote_head()

    def mac_runs(self, *runs, then="success"):
        """GitHub's runs for a Mac, newest first: (event, commit, conclusion, the error it found if any,
        or a tuple of them), and how the next one asked for ends."""
        def log(commit, error):
            if error is None:
                # What scripts/rust-ci says when a tool failed and not the code.
                return json.dumps({"sha": commit, "lane": "macos", "result": "none", "step": "check", "diagnostics": [],
                                   "failed_tests": [], "failed_targets": [], "skipped_tests": []})
            if error == "lost":
                return "##[group]Run scripts/rust-ci\n##[error]The hosted runner lost its network"
            return json.dumps({"sha": commit, "lane": "macos", "result": "failed", "step": "check", "diagnostics": [
                {"level": "error", "message": message, "path": "src/lib.rs", "line": 3}
                for message in (error if isinstance(error, tuple) else (error,))], "failed_tests": [], "failed_targets": [],
                "skipped_tests": []})
        (self.root / "macos-runs.json").write_text(json.dumps([
            {"id": number, "event": event, "head_sha": commit, "html_url": f"https://runs/{number}", "display_title": "",
             "status": "completed" if ended else "in_progress", "conclusion": ended,
             "jobs": [{"id": number + 100, "log": log(commit, error)}]}
            for number, (event, commit, ended, error) in enumerate(runs, 500)]))
        (self.root / "macos-next.json").write_text(json.dumps(then))

    def mac_starts(self):
        path = self.root / "gh-calls"
        calls = [json.loads(line) for line in path.read_text().splitlines()]
        path.write_text("")
        return [call for call in calls if call[0] == "workflow"]

    ASKED = "workflow_dispatch"

    def test_a_dry_run_has_the_change_compiled_for_a_mac_and_waits_for_nothing(self):
        _, head = self.mac_feature()
        self.mac_runs(then=None)
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        [start] = self.mac_starts()
        self.assertEqual(start[:7], ["workflow", "run", "rust-macos.yml", "-R", "o/r", "--ref", "feature"])
        self.assertIn(start[-1], ("place=mac-1", "place=mac-2"))
        self.assertIn("having GitHub see whether #7 compiles for a Mac", self.output)
        # Asked once for a head, unless somebody cancelled that.
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("still seeing whether #7 compiles for a Mac: https://runs/900", self.output)
        self.mac_runs((self.ASKED, head, "success", None))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertNotIn("a Mac", self.output)
        self.assertEqual((self.mac_starts(), self.sleeps), ([], []))
        self.mac_runs((self.ASKED, head, "cancelled", None))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertEqual(len(self.mac_starts()), 1)

    def test_a_change_that_does_not_compile_for_a_mac_is_refused(self):
        base, head = self.mac_feature()
        failed = (self.ASKED, head, "failure", "no `Ordering` in the root")
        # Main passed, never ran, failed for something else since, judged nothing, or runs again after a verdict.
        for main in ([("push", base, "success", None)], [], [("push", "e" * 40, "failure", "later")], [("push", base, "failure", None)],
                     [("push", base, None, None), ("push", base, "success", None)]):
            with self.subTest(main=main):
                self.mac_runs(failed, *main)
                for options in ["--dry-run"], []:
                    self.assertEqual(self.run_land(*options), land.REFUSED, self.output)
                    self.assertIn("#7 does not compile for a Mac, https://runs/500:\n"
                                  "  src/lib.rs:3: error: no `Ordering` in the root\n", self.output)
                    self.assertIn("If this isn't yours, merge main. If you are mending main, its error may have hidden this one: "
                                  "--allow-red-main lands your PR", self.output)
        self.assertIsNone(self.merged())
        self.assertEqual((self.mac_starts(), self.sleeps), ([], []))
        self.assertEqual(self.run_land("--allow-red-main"), 0, self.output)

    def test_a_change_is_not_refused_for_what_main_fails_with_on_a_mac(self):
        base, head = self.mac_feature()
        before = self.git(self.repo, "rev-parse", "origin/main~1")
        self.git(self.repo, "switch", "-q", "main")
        self.git(self.repo, "pull", "-q", "origin", "main")
        since = self.commit("chore: land beside it")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        mains, others = "main's own", "another"
        # Main broke between the last run before the branch left it and the first one after.
        passed = ("push", before, "success", None)
        both = (mains, others)
        for case, found, main, says in (
                ("failed where the branch left it", mains, [("push", base, "cancelled", None), ("push", base, "failure", mains)], "as main fails too"),
                ("one of its errors before the branch left it", both, [("push", before, "failure", mains)], "as main fails too"),
                ("other errors before, mended by then", mains, [("push", before, "failure", others)], None),
                ("only one of its errors since", both, [("push", since, "failure", mains), passed], None),
                ("the same failure since", mains, [("push", since, "failure", mains), passed], "as main fails too"),
                ("the same, mended by now", mains, [("push", "e" * 40, "success", None), ("push", since, "failure", mains), passed], "as main fails too"),
                ("the first run since goes on", mains, [("push", since, None, None), passed], "as nothing says yet whether main fails too"),
                ("one of a commit that landed just now", mains, [("push", "e" * 40, None, None), passed], "as nothing says yet whether main fails too"),
                ("another failure since", mains, [("push", since, "failure", others), passed], None),
                ("a pass since, and a newer run", mains, [("push", since, None, None), ("push", since, "success", None), passed], None)):
            with self.subTest(case):
                self.mac_runs((self.ASKED, head, "failure", found), *main)
                self.assertEqual(self.run_land("--dry-run"), 0 if says else land.REFUSED, self.output)
                self.assertIn(f"This stops no landing, {says}" if says else "If this isn't yours, merge main.", self.output)

    def test_a_landing_waits_a_minute_at_most_for_a_mac_and_only_if_it_is_on_its_way(self):
        _, head = self.mac_feature()
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertEqual((self.mac_starts(), self.sleeps), ([], []))
        self.assertIn("no dry run had GitHub check this head, so nothing says whether #7 compiles for a Mac", self.output)
        going, slow = (self.ASKED, head, None, None), [0]
        with patch.object(land, "clock", lambda: sum(self.sleeps) + slow[0]):
            self.mac_runs(going)
            self.assertEqual(self.run_land(), 0, self.output)
            self.assertEqual(self.sleeps, [20, 20, 20])
            self.assertIn("GitHub is not done yet, so nothing says whether #7 compiles for a Mac: https://runs/500", self.output)
            # GitHub's own slowness counts, and shortens how long it may take.
            read, limits = land.rust_ci.MacosRequests.read, []

            def slowly(ask, path):
                if path == "actions/runs/500":
                    limits.append(ask.timeout)
                    slow[0] += 35
                return read(ask, path)
            self.sleeps.clear()
            with patch.object(land.rust_ci.MacosRequests, "read", slowly):
                self.assertEqual(self.run_land(), 0, self.output)
            self.assertEqual((self.sleeps, limits), ([20, 5], [40, 1]))
            # It ends while the landing looks.
            self.sleeps.clear()
            with patch.object(land, "sleep", lambda seconds: (self.sleeps.append(seconds), self.mac_runs(
                    (self.ASKED, head, "failure", "broken")))):
                self.assertEqual(self.run_land(), land.REFUSED, self.output)
            self.assertEqual(self.sleeps, [20])
        self.assertEqual(self.mac_starts(), [])

    def test_a_refusal_that_takes_seconds_comes_before_the_wait_for_a_mac(self):
        _, head = self.mac_feature()
        self.mac_runs((self.ASKED, head, None, None))
        with patch.object(land, "check_merged_tree", side_effect=land.Stop(land.REFUSED, "defined twice")):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
            self.assertEqual(self.sleeps, [])
            self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.assertIn("still seeing whether #7 compiles for a Mac", self.output)

    def test_a_run_for_a_mac_that_judged_nothing_stops_no_landing(self):
        _, head = self.mac_feature()
        for why in None, "lost":
            self.mac_runs((self.ASKED, head, "failure", why))
            self.assertEqual(self.run_land(), 0, self.output)
            self.assertIn("ended without a verdict, so nothing says whether #7 compiles for a Mac", self.output)
        (self.root / "macos-runs.json").write_text('"refused"')
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("GitHub could not be asked, so nothing says", self.output)

    def test_a_pass_for_a_mac_outlasts_a_merge_of_main_and_a_failure_does_not(self):
        _, tested = self.mac_feature()
        self.advance_main("unrelated.txt", "x\n")
        self.git(self.repo, "fetch", "-q", "origin")
        self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
        self.git(self.repo, "push", "-q", "origin", "feature")
        for ended, error, asked in ("success", None, 0), ("failure", "perhaps main's, mended since", 1), ("cancelled", None, 1):
            with self.subTest(ended):
                self.mac_runs((self.ASKED, tested, ended, error))
                self.assertEqual(self.run_land("--dry-run"), 0, self.output)
                self.assertEqual(len(self.mac_starts()), asked, self.output)
        (self.repo / "crates/host/src/lib.rs").write_text("more\n")
        self.commit("feat: more")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.mac_runs((self.ASKED, tested, "success", None))
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertEqual(len(self.mac_starts()), 1)

    def test_a_branch_from_before_the_check_for_a_mac_is_told_so(self):
        self.sentinel(red=())
        self.cargo_feature("crates/host/src/lib.rs")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("nothing says whether it compiles for a Mac; merge main into it", self.output)
        self.assertEqual(self.mac_starts(), [])

    def github_run(self, red=("host",), **report):
        """What gh-test-sentinel says of GitHub's own Rust run of main."""
        return {"github": {"issue": 9098, "snapshot": {"state": "open", "sha": "d" * 40, "red_lanes": list(red)},
                           "fetched_at": int(time.time()), "error": None, "retry_at": None, **report}}

    def test_a_pr_into_a_lane_githubs_run_of_main_fails_is_refused(self):
        self.cargo_feature("crates/os/src/lib.rs")
        # Also when fw16 has nothing to say.
        for report in ({"red": ()}, {"issue": None, "snapshot": None}):
            with self.subTest(report=report):
                self.sentinel(**report, **self.github_run())
                self.assertEqual(self.run_land(), land.REFUSED, self.output)
                self.assertIn("main's Rust run on GitHub fails in the host lane at dddddddddddd (#9098)", self.output)
                self.assertIn('"Repairs #9098"', self.output)
                self.assertIsNone(self.merged())
        self.sentinel(red=(), **self.github_run(red=("editor",)))
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_pr_into_a_lane_that_does_not_compile_on_main_is_refused(self):
        self.cargo_feature("crates/os/src/lib.rs")
        broken = {"github_compile": self.github_run()["github"]}
        # The tests' own run may still be on an earlier commit, and pass.
        self.sentinel(red=(), **self.github_run(red=()), **broken)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("main does not compile on GitHub in the host lane at dddddddddddd (#9098)", self.output)
        self.assertIsNone(self.merged())
        self.pr(body="Repairs #9098")
        self.assertEqual(self.run_land(), 0, self.output)

    def adds_a_method(self, main_adds, pr_adds, types="struct Chat;\n"):
        """Main and the PR each add a file to a crate that defines TYPES."""
        def add(name, text):
            (self.repo / "crates/ui/src").mkdir(parents=True, exist_ok=True)
            (self.repo / "crates/ui/src" / name).write_text(text)
        self.git(self.repo, "switch", "-q", "main")
        add("lib.rs", types)
        self.commit("feat: add a crate")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")
        self.git(self.repo, "reset", "-q", "--hard", "main")
        add("ask.rs", pr_adds)
        self.commit("feat: ask")
        self.git(self.repo, "push", "-q", "--force", "origin", "feature")
        self.git(self.repo, "switch", "-q", "main")
        add("open.rs", main_adds)
        self.commit("feat: open")
        self.git(self.repo, "push", "-q", "origin", "main")
        self.git(self.repo, "switch", "-q", "feature")

    def test_a_method_that_main_gained_meanwhile_refuses_the_landing(self):
        method = "impl Chat {\n    fn open_chat(&self) {}\n}\n"
        self.adds_a_method(method, "// Asks.\n" + method)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("`Chat::open_chat` at crates/ui/src/ask.rs:3 and crates/ui/src/open.rs:2", self.output)
        self.assertIsNone(self.merged())
        self.assertEqual(self.run_land("--allow-same-name"), 0, self.output)

    def test_a_method_of_another_type_of_that_name_lands(self):
        chat = "struct Chat;\n\nimpl Chat {\n    fn open_chat(&self) {}\n}\n"
        self.adds_a_method(chat, chat, types="mod ask;\nmod open;\n")
        self.assertEqual(self.run_land(), 0, self.output)

    LIMITS = "{}struct Limits;\n\nimpl Limits {{\n    fn new() {{}}\n}}\n"

    def test_a_method_of_a_type_imported_under_that_name_lands(self):
        for line in ("use crate::RunLimits as Limits;\n", "use crate::{\n    Other,\n    RunLimits as Limits,\n};\n"):
            with self.subTest(line=line):
                self.adds_a_method(self.LIMITS.format(""), line + "\nimpl Limits {\n    fn new() {}\n}\n",
                                   types="mod ask;\nmod open;\npub struct RunLimits;\n")
                self.assertEqual(self.run_land(), 0, self.output)

    def test_a_method_is_for_the_type_its_file_imports_rather_than_the_nearest(self):
        near, method = "pub struct Limits;\n\n", "impl Limits {\n    fn new() {}\n}\n"
        self.adds_a_method(near + method, "use super::open::Limits;\n\n" + method,
                           types="mod ask;\nmod open;\npub struct Limits;\n\n" + method)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("`Limits::new` at crates/ui/src/ask.rs:4 and crates/ui/src/open.rs:4", self.output)
        self.assertNotIn("lib.rs", self.output)

    def test_an_impl_written_with_a_path_is_not_for_the_type_the_file_imports(self):
        method = "impl {}Limits {{\n    fn new() {{}}\n}}\n"
        for imported in ("RunLimits as Limits", "more::Limits"):
            with self.subTest(imported=imported):
                self.adds_a_method(method.format("super::"), f"use crate::{imported};\n\n" + method.format("super::"),
                                   types="mod ask;\nmod open;\npub struct Limits;\npub struct RunLimits;\n\n"
                                         "mod more {\n    pub struct Limits;\n}\n")
                self.assertEqual(self.run_land(), land.REFUSED, self.output)
                self.assertIn("`Limits::new` at crates/ui/src/ask.rs:4 and crates/ui/src/open.rs:2", self.output)

    def test_a_method_added_under_another_name_of_the_type_refuses_the_landing(self):
        method = "impl {0} {{\n    fn new() {{}}\n}}\n"
        renamed = "use crate::RunLimits as {0};\n\n" + method
        for main_adds, line in ((method.format("super::RunLimits"), 2), (renamed.format("Most"), 4)):
            with self.subTest(main_adds=main_adds):
                self.adds_a_method(main_adds, renamed.format("Limits"), types="mod ask;\nmod open;\nstruct RunLimits;\n")
                self.assertEqual(self.run_land(), land.REFUSED, self.output)
                self.assertIn(f"`RunLimits::new` at crates/ui/src/ask.rs:4 and crates/ui/src/open.rs:{line}", self.output)

    def test_a_type_of_the_library_and_one_of_its_program_land(self):
        self.adds_a_method("// Main's.\n", "// The PR's.\n", types=self.LIMITS.format(""))
        program = self.repo / "crates/ui/src/main.rs"
        program.write_text(self.LIMITS.format(""))
        self.commit("feat: a program")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_method_for_another_system_lands(self):
        method = "impl Chat {\n    fn open_chat(&self) {}\n}\n"
        self.adds_a_method(method, method, types="#[cfg(unix)]\nmod ask;\n#[cfg(windows)]\nmod open;\nstruct Chat;\n")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_file_git_takes_for_binary_is_read_too(self):
        method = "impl Chat {\n    fn open_chat(&self) {}\n}\n"
        self.adds_a_method(method + 'const END: &str = "\0";\n', method)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("defines the same name twice", self.output)

    def test_a_method_moved_to_another_file_lands(self):
        method = "impl Chat {\n    fn open_chat(&self) {}\n}\n"
        self.adds_a_method("fn unrelated() {}\n", method, types="struct Chat;\n\n" + method)
        library = self.repo / "crates/ui/src/lib.rs"
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        library.write_text("struct Chat;\n")
        self.commit("refactor: move it")
        self.git(self.repo, "push", "-q", "origin", "feature")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_an_unread_run_of_github_stops_no_landing(self):
        self.cargo_feature("crates/host/src/lib.rs")
        self.sentinel(red=(), **self.github_run(snapshot=None, error="HTTP 502"))
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("main's Rust run on GitHub could not be read (HTTP 502)", self.output)

    def test_a_pr_repairs_both_issues_or_is_refused_for_the_other(self):
        self.cargo_feature("crates/host/src/lib.rs")
        self.sentinel(red=("host",), **self.github_run())
        self.pr(body="Repairs #3839")
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("#9098", self.output)
        self.assertNotIn('"Repairs #3839"', self.output)
        self.pr(body="Repairs #3839 and repairs #9098")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertTrue(self.merged()["commit_message"].endswith("\n\nRepairs #3839\n\nRepairs #9098"), self.merged())

    def test_one_refusal_names_every_issue(self):
        self.cargo_feature("crates/os/src/lib.rs")
        broken = {"github_compile": self.github_run(red=("cli",), issue=9099)["github"]}
        self.sentinel(red=("host",), **self.github_run(), **broken)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("main's tests fail in the host lane at cccccccccccc (#3839), main's Rust run on GitHub fails in the host lane "
                      "at dddddddddddd (#9098) and main does not compile on GitHub in the cli lane at dddddddddddd (#9099), "
                      "and #7 changes what they build", self.output)
        self.assertIn('add "Repairs #3839", "Repairs #9098" and "Repairs #9099" to its description', self.output)

    def hold(self, reason, repo=None):
        self.git(repo or self.repo, "config", "--local", "cagents.landingHold", reason)

    def test_a_hold_refuses_every_landing_and_says_why(self):
        self.hold("ui-build: main's UI doesn't compile; only its repair lands")
        for arguments in ((), ("--dry-run",), ("--allow-red-main",), ("--during-hold", "editor-build")):
            with self.subTest(arguments=arguments):
                self.assertEqual(self.run_land(*arguments), land.REFUSED, self.output)
                self.assertIn("ui-build: main's UI doesn't compile; only its repair lands", self.output)
                self.assertIn("--during-hold ui-build", self.output)
                self.assertIsNone(self.merged())
        self.git(self.repo, "config", "--local", "--unset-all", "cagents.landingHold")
        self.assertEqual(self.run_land(), 0, self.output)

    def test_a_pr_the_hold_lets_through_lands_by_naming_it(self):
        self.hold("ui-build: only the repair lands")
        self.assertEqual(self.run_land("--during-hold", "ui-build"), 0, self.output)
        self.assertIsNotNone(self.merged())

    def test_naming_a_hold_that_is_gone_lands(self):
        self.assertEqual(self.run_land("--during-hold", "ui-build"), 0, self.output)

    def test_a_hold_set_in_one_worktree_stops_a_landing_from_another(self):
        other = self.root / "other"
        self.git(self.repo, "worktree", "add", "--quiet", "--detach", str(other), "HEAD")
        self.hold("ui-build: only the repair lands", repo=other)
        self.assertEqual(self.run_land(), land.REFUSED, self.output)

    def test_a_hold_that_begins_during_the_checks_stops_the_merge(self):
        check = land.check_merged_tree

        def held_meanwhile(*args):
            result = check(*args)
            self.hold("ui-build: only the repair lands")
            return result

        with patch.object(land, "check_merged_tree", held_meanwhile):
            self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIsNone(self.merged())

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
        self.cargo_feature("crates/build-meta/src/checkout_metadata.rs")
        # ceditor, cagents-dictate, and the CEF host depend on cagents-build-meta
        # in [build-dependencies], so their lanes are touched alongside root lanes.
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

    def land_fix_on_main(self, path, message, merged=True):
        """Main's failing commit, then a fix to PATH landed after it, which the PR has MERGED or not."""
        failing = self.git(self.origin, "rev-parse", "main")
        other = self.root / "other"
        self.git(self.root, "clone", "-q", str(self.origin), str(other))
        (other / path).parent.mkdir(parents=True, exist_ok=True)
        (other / path).write_text("fixed\n")
        self.commit(message, other)
        self.git(other, "push", "-q", "origin", "main")
        if merged:
            self.git(self.repo, "fetch", "-q", "origin")
            self.git(self.repo, "merge", "-q", "--no-edit", "origin/main")
            self.git(self.repo, "push", "-q", "origin", "feature")
        return failing

    def land_on_main(self, path, message):
        """Another commit on main, which the PR does not have."""
        other = self.root / "other"
        (other / path).write_text(message)
        self.commit(message, other)
        self.git(other, "push", "-q", "origin", "main")
        return self.git(other, "rev-parse", "HEAD")

    def test_a_landed_fix_counts_for_a_pr_from_before_it(self):
        self.cargo_feature("crates/host/src/lib.rs")
        failing = self.land_fix_on_main("crates/host/src/fix.rs", "fix: the host lane\n\nRepairs #3839", merged=False)
        self.sentinel(red=("host",), sha=failing)
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)
        self.assertIn("a fix for the host lane (#3839) is on main", self.output)
        # Taken back since, it repairs nothing; put back, it does.
        fix = self.git(self.origin, "rev-parse", "main")
        undone = self.land_on_main("crates/host/src/fix.rs", f'Revert "fix: the host lane"\n\nThis reverts commit {fix}.')
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        self.land_on_main("crates/host/src/fix.rs", f'Reapply "fix: the host lane"\n\nThis reverts commit {undone}.')
        self.assertEqual(self.run_land("--dry-run"), 0, self.output)

    def test_a_revert_of_a_likely_commit_is_a_fix(self):
        self.cargo_feature("crates/host/src/lib.rs")
        self.land_fix_on_main("crates/host/src/other.rs", "feat: older", merged=False)
        passed = self.git(self.origin, "rev-parse", "main")
        beside = self.land_on_main("crates/host/src/beside.rs", "feat: in the range, and not named")
        suspect = self.land_on_main("crates/host/src/new.rs", "feat: breaks it (#40)")
        failing = self.land_on_main("crates/host/src/top.rs", "feat: on top")

        def red(*likely, **more):
            self.sentinel(snapshot={"state": "open", "sha": failing, "red_lanes": ["host"], "passed": passed, "likely": likely} | more)
            return self.run_land("--dry-run")

        self.land_on_main("crates/host/src/beside.rs", f"revert: beside\n\nThis reverts commit {beside}.")
        self.assertEqual(red(suspect[:10]), land.REFUSED, self.output)
        self.assertIn(f"Land the fix first (a revert of {suspect[:12]}, named there as Likely, counts too)", self.output)
        self.assertEqual(red(), land.REFUSED, self.output)
        self.assertIn("Land the fix first; if", self.output)
        undone = self.land_on_main("crates/host/src/new.rs", f"revert: what broke it\n\nThis reverts commit {suspect[:10]}.")
        self.assertEqual(red(suspect[:10]), 0, self.output)
        self.assertIn("a fix for the host lane (#3839) is on main", self.output)
        # It could not break a lane that failed before it landed, and an issue that names nobody accepts no revert.
        self.assertEqual(red(suspect[:10], failed_at={"host": beside}), land.REFUSED, self.output)
        self.assertEqual(red(), land.REFUSED, self.output)
        # GitHub's Revert button names the pull request.
        self.land_on_main("crates/host/src/new.rs", f"feat: again\n\nThis reverts commit {undone}.")
        self.assertEqual(red(suspect[:10]), land.REFUSED, self.output)
        self.land_on_main("crates/host/src/new.rs", 'Revert "feat: breaks it" (#41)\n\nReverts o/r#40')
        self.assertEqual(red(suspect[:10]), 0, self.output)
        self.land_on_main("crates/host/src/new.rs", "feat: and again\n\nReverts o/r#41")
        self.assertEqual(red(suspect[:10]), land.REFUSED, self.output)

    def test_a_revert_names_commits_and_this_repositorys_pull_requests(self):
        for text, said in (("This reverts commit ABCDEF1234.", ("abcdef1234",)), ("Reverts o/r#12", ("#12",)), ("* Reverts #12\r\n", ("#12",)),
                           ("Reverts x/y#12", ()), ("It reverts o/r#12", ()), ("```\nReverts o/r#12\n```", ())):
            with self.subTest(text=text):
                self.assertEqual(land.landing_checks.reverted(text, "o/r"), said)

    def test_a_refusal_names_the_commit_each_lane_failed_at(self):
        self.cargo_feature("crates/host/src/lib.rs", "crates/dictate/src/lib.rs")
        self.sentinel(snapshot={"state": "open", "sha": "c" * 40, "red_lanes": ["dictate", "host"], "failed_at": {"host": "e" * 40}})
        self.assertEqual(self.run_land(), land.REFUSED, self.output)
        self.assertIn("main's tests fail in the dictate lane at cccccccccccc and in the host lane at eeeeeeeeeeee (#3839)", self.output)

    def test_a_pr_that_reverts_a_likely_commit_lands(self):
        self.cargo_feature("crates/host/src/lib.rs")
        beside = self.git(self.origin, "rev-parse", "main")
        self.land_fix_on_main("crates/host/src/new.rs", "feat: breaks it (#40)", merged=False)
        failing = self.git(self.origin, "rev-parse", "main")
        self.sentinel(snapshot={"state": "open", "sha": failing, "red_lanes": ["host"], "likely": [failing[:10]]})
        self.pr(body=f"This reverts commit {beside}.")
        self.assertEqual(self.run_land("--dry-run"), land.REFUSED, self.output)
        for body in (f"This reverts commit {failing}.", "Reverts o/r#40"):
            with self.subTest(body=body):
                self.pr(body=body)
                self.assertEqual(self.run_land(), 0, self.output)
                self.assertIn("which #7 says it repairs", self.output)
                self.assertTrue(self.merged()["commit_message"].endswith("\n\nRepairs #3839"), self.merged())

    def test_what_repairs_the_compile_issue_repairs_the_lanes_that_did_not_compile(self):
        self.cargo_feature("crates/host/src/lib.rs")
        failing = self.land_fix_on_main("crates/host/src/fix.rs", "fix: compile again\n\nRepairs #9099", merged=False)

        def land_with(unbuilt, body=""):
            snapshot = {"state": "open", "sha": failing, "red_lanes": ["host"], "unbuilt": unbuilt}
            compiled = {"github_compile": self.github_run(red=(), issue=9099)["github"]}
            self.sentinel(red=(), **self.github_run(snapshot=snapshot), **compiled)
            self.pr(body=body)
            return self.run_land("--dry-run")

        self.assertEqual(land_with(["host"]), 0, self.output)
        self.assertIn("a fix for the host lane (#9098) is on main", self.output)
        # Never where its tests ran and failed.
        self.assertEqual(land_with([]), land.REFUSED, self.output)
        self.assertEqual(land_with([], "Repairs #9099"), land.REFUSED, self.output)
        # The PR may be that fix. What it says is all that main's history gets.
        failing = self.git(self.origin, "rev-parse", "main")
        self.assertEqual(land_with(["host"]), land.REFUSED, self.output)
        self.assertEqual(land_with(["host"], "Repairs #9099"), 0, self.output)
        self.assertIn("\n\nRepairs #9099\n", self.output)
        self.assertNotIn("Repairs #9098", self.output)

    def test_a_fix_landed_since_the_red_verdict_lets_others_land_before_the_retest(self):
        self.cargo_feature("crates/host/src/lib.rs")
        failing = self.land_fix_on_main("crates/host/src/fix.rs", "fix: restore the host lane (#9)\n\n"
                                        "* fix: restore it\n\nFixes #3839")
        self.sentinel(red=("host",), sha=failing)
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("a fix for the host lane (#3839) is on main, awaiting the sentinel's retest", self.output)

    def test_a_fix_counts_for_a_lane_the_newest_run_has_yet_to_judge(self):
        self.cargo_feature("crates/host/src/lib.rs")
        failing = self.land_fix_on_main("crates/host/src/fix.rs", "fix: restore the host lane\n\nRepairs #3839")
        newest = {"state": "open", "sha": self.git(self.origin, "rev-parse", "main"), "red_lanes": ["host", "ui"]}
        self.sentinel(snapshot=newest | {"failed_at": {"host": failing}})
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("a fix for the host lane (#3839) is on main", self.output)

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

    def test_a_description_edited_meanwhile_is_reworded_before_the_merge(self):
        self.issues(i3839=land.sentinel.TEST_TITLE)
        self.pr(body="Fixes #3839")
        self.states("unknown")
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
        self.assertIsNone(self.merged())
        self.pr(body="Fixes #12\n\n## What #12 asked for\n\n- Prune merged worktrees: done, `tests/prune.py`\n"
                     "- Stop tools creating `shots/`\n  at the root: **not done**, #13\n\n## Other\n- A plain list\n")
        self.assertEqual(self.run_land(), 0, self.output)
        self.assertIn("#7 closes #12: Stray folders", self.output)

    def test_a_line_without_an_outcome_or_anything_after_it_is_named(self):
        def problem(*lines, heading="### #12"):
            body = "\n".join((heading, *lines))
            return land.landing_checks.missing_account(body, "o/r", 12, "Two things", "- one\n- two")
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
        boxes = land.landing_checks.missing_account("", "o/r", 12, "Two", "- a cause\n- b\n\n- [ ] One.\n- [x] Two")
        self.assertTrue(boxes.endswith("asked for\n\n- a cause:\n- b:\n- One:\n- Two:\n"), boxes)
        self.assertIsNone(land.landing_checks.missing_account(boxes.replace(":\n", ": done, x\n"), "o/r", 12, "Two", "- a\n- b"))
        # What a command printed is something to see, but not in a block that isn't the item's.
        printed = "```\n3 passed\n```"
        self.assertIsNone(problem("- One: done:", *("  " + line for line in printed.splitlines()), "- Two: done, x"))
        self.assertIn("- One: done:", problem("- Two: done, x", "- One: done:", printed))
        for item, block in (("- One: done:", "  ```\n  ```"), ("- One: done:", "  ~~~text\n\n  ~~~"),
                            ("- One: done:", "    ```\n    ```"), ("- One: done:", " ```\n 3 passed\n ```"),
                            ("- One: done:", "  ```\n3 passed\n  ```"), ("- One: done:", "  ```\n  3 passed\n  4 passed"),
                            ("1. One: done:", "  ```\n  3 passed\n  ```")):
            with self.subTest(item=item, block=block):
                self.assertIn(item[item.index("One"):], problem("- Two: done, x", item, block))
        for item, block in (("1. One: done:", "   ```\n   3 passed\n   ```"), ("- One: done:", "    ```\n    3 passed\n    ```")):
            with self.subTest(item=item, block=block):
                self.assertIsNone(problem("- Two: done, x", item, block))
        for heading in ("## [The issue](https://github.com/o/r/issues/12)", "## What GH-12 asked for", "## O/R#12", "## (#12)"):
            with self.subTest(heading=heading):
                self.assertIsNone(problem("- One: done, x", heading=heading))
        for heading in ("https://github.com/o/r/issues/123", "https://github.com/other/r/issues/12", "other/repo#12", "mo/r#12"):
            with self.subTest(heading=heading):
                self.assertIn("has a list", problem("- One: done, x", heading=f"## {heading}"))
        # The lines it gives have to be completed.
        self.assertIn("No line under its heading", problem("- one:", "- two:"))
        self.assertNotIn("No line under", problem("- One: done, x", heading="## Tests"))

    def test_an_account_may_be_grouped_and_stand_beside_other_sections_on_the_issue(self):
        account = "## What #12 asked for\n### Tools\n- One: done, x\n### Docs\n- Two: {}\n## Else\n- a"
        def problem(outcome):
            body = f"## Paging (#12)\n- reads a page\n- keeps it\n{account.format(outcome)}"
            return land.landing_checks.missing_account(body, "o/r", 12, "Two things", "- one\n- " + "x" * 200)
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
            land.check_test_sentinel(self.repo, "o/r", 7, "", orphan, self.git(self.repo, "rev-parse", "origin/main"))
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

    # ---- Main's version of the script ----------------------------------------

    # Says how it was run, in place of landing anything.
    SAYS = ("def main(argv=None, root=ROOT):\n"
            "    print(json.dumps([sys.argv[1:], str(root), str(ROOT), os.environ.get(CHECKOUT)]), flush=True)\n"
            "    {then}\n\n\n")

    def mains_version(self, then="return 5"):
        """Main gets this script changed to say how it was run, and the checkout keeps it as it is."""
        for path in ("scripts", *land.BESIDE):
            source, target = ROOT / path, self.repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            if source.is_dir():
                shutil.copytree(source, target, dirs_exist_ok=True, ignore=shutil.ignore_patterns("__pycache__"))
            else:
                shutil.copy2(source, target)
        own = self.commit("feat: the script as it is here")
        self.git(self.repo, "switch", "-q", "--detach")
        script = self.repo / "scripts/land-pr"
        head, entry = script.read_text().split("def terminated(")
        script.write_text(f"{head}{self.SAYS.format(then=then)}def terminated({entry}")
        self.commit("fix: change how it lands")
        self.git(self.repo, "push", "-q", "origin", "HEAD:main")
        self.git(self.repo, "switch", "-q", "--detach", own)

    def run_script(self, *args, **environment):
        result = subprocess.run([str(self.repo / "scripts/land-pr"), *args], capture_output=True, text=True,
                                env={**os.environ, **environment})
        self.output = result.stdout + result.stderr
        said = [json.loads(line) for line in result.stdout.splitlines() if line.startswith("[")]
        return result.returncode, said

    def test_an_older_copy_runs_mains_version_once_with_its_arguments_and_status(self):
        self.mains_version()
        arguments = ["7", "--during-hold", "a b", "--an-option-only-main-has"]
        # A variable left from another run changes nothing.
        for environment in ({}, {land.CHECKOUT: "/nowhere"}):
            with self.subTest(environment=environment):
                status, [[given, root, copy, marker]] = self.run_script(*arguments, **environment)
                self.assertEqual((status, given, root, marker), (5, arguments, str(self.repo), None), self.output)
                self.assertEqual(self.output.count("using main's version of this script"), 1)
                self.assertEqual(Path(copy).parent, Path(land.TREE_DIRECTORY))
                self.assertFalse(Path(copy).exists())

    def test_mains_version_ends_by_a_signal_as_this_one_does_and_leaves_nothing(self):
        self.mains_version("os.kill(os.getpid(), signal.SIGTERM); time.sleep(60)")
        status, [[_, _, copy, _]] = self.run_script("7")
        self.assertEqual(status, 128 + signal.SIGTERM, self.output)
        self.assertFalse(Path(copy).exists())

    def test_the_checkouts_version_runs_when_asked_for_the_same_or_main_is_out_of_reach(self):
        self.mains_version()
        held = land.REFUSED  # Where the version here stops, before it reads anything.
        self.git(self.repo, "config", land.HOLD, "ui-build: broken")
        self.assertEqual(self.run_script("7", "-R", "o/r", "--own-version"), (held, []), self.output)
        self.assertNotIn("version", self.output)
        self.git(self.repo, "remote", "set-url", "origin", str(self.root / "gone.git"))
        self.assertEqual(self.run_script("7", "-R", "o/r"), (held, []), self.output)
        self.assertIn("could not use main's version of this script, so using this checkout's: ", self.output)
        self.git(self.repo, "remote", "set-url", "origin", str(self.origin))
        # A main from before this one could be handed over to.
        script = self.repo / "scripts/land-pr"
        text = script.read_text()
        script.write_text(text.replace("BESIDE", "NEEDED"))
        self.commit("revert: run main's version")
        self.git(self.repo, "push", "-q", "-f", "origin", "HEAD:main")
        script.write_text(text)
        self.assertEqual(self.run_script("7", "-R", "o/r"), (held, []), self.output)
        self.assertIn("so using this checkout's: it can't run outside a checkout", self.output)
        self.commit("feat: run it again")
        self.git(self.repo, "push", "-q", "origin", "HEAD:main")
        self.assertEqual(self.run_script("7", "-R", "o/r"), (held, []), self.output)
        self.assertNotIn("version", self.output)

    def test_mains_version_lands_a_pr_from_an_older_checkout(self):
        self.mains_version()
        script = self.repo / "scripts/land-pr"
        script.write_text(script.read_text() + "# Newer.\n")
        self.commit("fix: a newer version")
        self.git(self.repo, "push", "-q", "-f", "origin", "HEAD:main")
        self.git(self.repo, "switch", "-q", "-C", "feature", "HEAD~")
        (self.repo / "more.txt").write_text("more\n")
        self.commit("feat: add more")
        self.git(self.repo, "push", "-q", "-f", "origin", "feature")
        self.assertEqual(self.run_script("7", "-R", "o/r", "--dry-run"), (0, []), self.output)
        self.assertIn("using main's version", self.output)
        self.assertIn("dry run: would merge", self.output)

    def test_mains_version_cleans_evidence_with_mains_scripts(self):
        self.mains_version()
        script = self.repo / "scripts/land-pr"
        script.write_text(script.read_text() + "# Newer.\n")
        self.commit("fix: a newer version")
        self.git(self.repo, "push", "-q", "-f", "origin", "HEAD:main")
        base = self.git(self.repo, "rev-parse", "HEAD")
        self.git(self.repo, "switch", "-q", "-C", "feature", "HEAD~")
        (self.repo / "scripts/native-evidence-remote").write_text("#!/bin/sh\necho 'the older one ran' >&2\nexit 1\n")
        head = self.commit("feat: add more")
        self.git(self.repo, "push", "-q", "-f", "origin", "feature")
        ssh = self.root / "bin/ssh"
        ssh.write_text('#!/bin/sh\ncat > "$FIXTURE_ROOT/ssh-input"\n')
        ssh.chmod(0o755)
        self.evidence_task("landed", {"before": base, "after": head})
        self.assertEqual(self.run_script("7", "-R", "o/r"), (0, []), self.output)
        self.assertIn("using main's version", self.output)
        self.assertIn("cleaned native-evidence task landed from buildhost", self.output)
        # The host has its repository where this checkout's is.
        self.assertIn(f"\nrepository={self.repo}\n", (self.root / "ssh-input").read_text())


if __name__ == "__main__":
    unittest.main()
