#!/usr/bin/python3
"""Contracts of scripts/release-rehearsal: what counts as a pass, and what is rehearsed next."""

import sys

sys.dont_write_bytecode = True

import contextlib
from datetime import datetime, timedelta, timezone
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch
import zipfile

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))

import script_loader

rehearsal = script_loader.load_repo_script(ROOT, "scripts/release-rehearsal")
SHA, OTHER, BUNDLE = "a" * 40, "b" * 40, "c" * 64
COVERS = f"0.2.23 from 0.2.19 0.2.22 {BUNDLE}"
RELEASES = ["0.2.22", "0.2.21", "0.2.20", "0.2.19"]


def ago(**since):
    return (datetime.now(timezone.utc) - timedelta(**since)).strftime("%Y-%m-%dT%H:%M:%SZ")


def answer(state=None, says="", offered="0.2.19", releases=RELEASES, commit=True, since=ago(minutes=9),
           creator="CarsonBurke"):
    status = state and {"context": {"state": state, "description": says, "createdAt": since,
                                    "creator": creator and {"login": creator}}}
    return {"object": {"status": status} if commit else None,
            "latestRelease": {"tagName": f"v{offered}"},
            "releases": {"nodes": [{"tagName": "nightly", "isDraft": False},
                                   {"tagName": "v0.2.23", "isDraft": True},
                                   *({"tagName": f"v{name}", "isDraft": False} for name in releases)]}}


class Verdict(unittest.TestCase):
    def require(self, *arguments, bundle=BUNDLE, **options):
        with patch.object(rehearsal, "query", return_value=answer(*arguments, **options)) as query, \
                contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            status = rehearsal.main(["require", SHA, "--bundle", bundle])
        self.assertEqual(query.call_count, 1)
        return status

    def test_only_a_pass_of_these_bytes_from_what_people_have_now_passes(self):
        self.assertEqual(self.require("SUCCESS", COVERS), 0)
        self.assertEqual(self.require("SUCCESS", COVERS, bundle="d" * 64), 3)
        self.assertEqual(self.require("SUCCESS", COVERS, offered="0.2.22"), 3)
        self.assertEqual(self.require("SUCCESS", COVERS, releases=RELEASES[1:]), 3)
        self.assertEqual(self.require("SUCCESS", "passed"), 3)
        self.assertEqual(self.require("FAILURE", COVERS), 1)
        self.assertEqual(self.require("FAILURE", COVERS, bundle="d" * 64), 3)

    def test_what_nobody_knows_is_no_pass(self):
        self.assertEqual(self.require(), 3)
        self.assertEqual(self.require("PENDING", COVERS), 3)
        self.assertEqual(self.require("ERROR", "It broke off: no disk"), 3)
        # Neither says anything of the update, and waiting changes neither.
        self.assertEqual(self.require("ERROR", f"{rehearsal.GAVE_UP} no disk"), 2)
        self.assertEqual(self.require("PENDING", since=ago(hours=1, minutes=50)), 3)
        self.assertEqual(self.require("PENDING", since=ago(hours=2, minutes=30)), 2)
        self.assertEqual(self.require("SUCCESS", COVERS, commit=False), 2)
        self.assertEqual(self.require("SUCCESS", COVERS, offered="0.2.23"), 2)
        with contextlib.redirect_stderr(io.StringIO()):
            with patch.object(rehearsal, "query", side_effect=rehearsal.Broken("no answer")):
                self.assertEqual(rehearsal.main(["require", SHA, "--bundle", BUNDLE]), 2)
            self.assertEqual(rehearsal.main(["require", "main", "--bundle", BUNDLE]), 2)
            self.assertEqual(rehearsal.main(["require", SHA, "--bundle", "latest"]), 2)

    def test_only_the_account_that_rehearses_gives_verdicts(self):
        for state in ("SUCCESS", "FAILURE", "PENDING"):
            for creator in ("somebody", "github-actions[bot]", None):
                self.assertEqual(self.require(state, COVERS, creator=creator, since=ago(hours=9)), 3)
        self.assertIn("creator{login}", rehearsal.STANDING)

    def test_how_several_commits_stand_is_asked_once(self):
        verdicts = {SHA: ("SUCCESS", COVERS), OTHER: ("FAILURE", COVERS), "e" * 40: (), "f" * 40:
                    ("ERROR", f"{rehearsal.GAVE_UP} no disk"),
                    # People have this version already, and nothing can be said of its update any more.
                    "9" * 40: ("SUCCESS", COVERS.replace("0.2.23", "0.2.19", 1))}
        data = answer()
        data |= {f"c{index}": answer(*verdict)["object"] for index, verdict in enumerate(verdicts.values())}
        said = io.StringIO()
        with patch.object(rehearsal, "query", return_value=data) as query, contextlib.redirect_stdout(said):
            self.assertEqual(rehearsal.main(["standings", *verdicts]), 0)
        self.assertEqual(query.call_count, 1)
        self.assertTrue(all(f'c{index}:object(oid:"{sha}")' in query.call_args[0][0] for index, sha in enumerate(verdicts)))
        rows = [line.split("\t") for line in said.getvalue().splitlines()]
        self.assertEqual([(sha, standing) for sha, standing, _ in rows],
                         list(zip(verdicts, ("passed", "failed", "none", "unknown", "unknown"))))
        self.assertTrue(rows[3][2].endswith(f"ask {'f' * 40}"))
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(rehearsal.main(["standings", SHA, "main"]), 2)

    def test_a_verdict_fits_the_length_github_keeps(self):
        covers = f"10.20.300 from 10.20.298 10.20.299 {BUNDLE}"
        self.assertLessEqual(len(covers), 140)
        self.assertTrue(rehearsal.COVERS.fullmatch(covers))
        slow, tabs, search = ({"kind": kind} for kind in ("command_waited_too_long", "app_tabs", "app_search"))
        self.assertEqual(rehearsal.in_short({}, 48), "")
        self.assertEqual(rehearsal.in_short({"0.2.19": [tabs], "0.2.22": [tabs]}, 48), "; failed once: app_tabs")
        says = COVERS + rehearsal.in_short({"0.2.19": [slow, tabs, search], "0.2.22": [slow]}, 140 - len(COVERS))
        self.assertTrue(says.endswith("; failed once: command_waited_too_long, +2"))
        self.assertLessEqual(len(says), 140)
        # Beside the longest wait there may be no room for a name, and part of one would mislead.
        covers += rehearsal.how_long({"0.2.22": [{"waited_ms": 12345.6}]})
        for once, count in (([slow], "1 check"), ([slow, tabs, search], "3 checks")):
            says = covers + rehearsal.in_short({"0.2.19": once}, 140 - len(covers))
            self.assertTrue(says.endswith(f" ms; failed once: {count}"))
            self.assertLessEqual(len(says), 140)

    def test_people_update_from_the_offered_release_and_the_newest_nightly_before_it(self):
        self.assertEqual(rehearsal.sources("0.2.23", "0.2.19", RELEASES), ["0.2.19", "0.2.22"])
        self.assertEqual(rehearsal.sources("0.2.23", "0.2.22", RELEASES), ["0.2.22"])
        self.assertEqual(rehearsal.sources("0.2.10", "0.2.8", ["0.2.9", "0.2.10", "0.2.11"]), ["0.2.8", "0.2.9"])

    def test_a_verdict_can_be_had_if_one_passed_or_the_timer_runs(self):
        def ready(*arguments, timer, **options):
            ran = subprocess.CompletedProcess([], 0 if timer else 1, stderr="the timer isn't running")
            with patch.object(rehearsal, "query", return_value=answer(*arguments, **options)), \
                    patch.object(rehearsal.subprocess, "run", return_value=ran) as host, \
                    contextlib.redirect_stderr(io.StringIO()):
                return rehearsal.main(["ready", SHA]), host.call_count
        self.assertEqual(ready("SUCCESS", COVERS, timer=False), (0, 0))
        self.assertEqual(ready(timer=True), (0, 1))
        for verdict, options in (((), {}), (("PENDING",), {}), (("FAILURE", COVERS), {}),
                                 (("SUCCESS", COVERS), {"releases": RELEASES[1:]})):
            self.assertEqual(ready(*verdict, timer=False, **options), (2, 1))


def run_of(number, title=f"Qualify {SHA}", status="completed", **changes):
    return {"id": number, "path": ".github/workflows/release.yml", "event": "workflow_dispatch", "head_branch": "main",
            "head_sha": OTHER, "status": status, "display_title": title, "repository": {"id": 7},
            "head_repository": {"id": 7}, "updated_at": ago(hours=1)} | changes


def artifact_of(run, number, name="qualified-linux-1", expired=False, **changes):
    return {"id": number, "name": name, "expired": expired,
            "workflow_run": {"id": run["id"], "head_branch": "main", "head_sha": run["head_sha"],
                             "repository_id": 7, "head_repository_id": 7} | changes}


class Bundle(unittest.TestCase):
    def found(self, runs, artifacts, sha=SHA, bundle=None, digests=()):
        def gh(*command, **_):
            path = next(word for word in command if word.startswith("repos/"))
            if path.endswith("/zip"):
                packed = io.BytesIO()
                with zipfile.ZipFile(packed, "w") as files:
                    files.writestr("release-metadata.json", json.dumps({"assets": {
                        "cagents-0.2.23-aarch64-apple-darwin.tar.gz": {"sha256": "0" * 64},
                        f"cagents-0.2.23-{rehearsal.TARGET}.tar.gz": {"sha256": digests[int(path.split("/")[-2])]}}}))
                return packed.getvalue()
            if path.endswith("/runs"):
                return json.dumps({"workflow_runs": runs})
            return json.dumps({"artifacts": artifacts.get(int(path.split("/")[-2]), [])})
        with patch.object(rehearsal, "gh", gh):
            return rehearsal.prepared(sha, rehearsal.qualifications(), bundle)

    def test_it_is_found_while_its_run_goes_on(self):
        run = run_of(1, status="in_progress")
        self.assertEqual(self.found([run], {1: [artifact_of(run, 5), artifact_of(run, 6, "linux-shard-core")]}), 5)
        self.assertIsNone(self.found([run], {1: [artifact_of(run, 6, "linux-shard-core")]}))
        self.assertIsNone(self.found([run], {}))

    def test_the_newest_run_and_attempt_that_kept_one_counts(self):
        runs = [run_of(number) for number in (1, 3, 2)]
        kept = {1: [artifact_of(runs[0], 5)],
                2: [artifact_of(runs[2], 6), artifact_of(runs[2], 8, "qualified-linux-10"),
                    artifact_of(runs[2], 7, "qualified-linux-9")],
                3: [artifact_of(runs[1], 9, expired=True)]}
        self.assertEqual(self.found(runs, kept), 8)
        kept[2].append(artifact_of(runs[2], 10, "qualified-linux-10"))  # which of the two?
        self.assertEqual(self.found(runs, kept), 7)

    def test_the_bundle_that_gets_released_comes_before_a_newer_one_without_a_mac(self):
        old, new = run_of(1), run_of(2, status="in_progress")
        metadata = "qualified-release-metadata-2"
        kept = {1: [artifact_of(old, 5), artifact_of(old, 6, metadata)], 2: [artifact_of(new, 7)]}
        self.assertEqual(self.found([old, new], kept), 5)
        self.assertEqual(self.found([old, new], kept, bundle=BUNDLE, digests={6: BUNDLE}), 5)
        self.assertIsNone(self.found([old, new], kept, bundle="d" * 64, digests={6: BUNDLE}))
        kept[2].append(artifact_of(new, 8, metadata))
        self.assertEqual(self.found([old, new], kept), 7)
        # Somebody releases the older one all the same, such as one whose draft is signed.
        self.assertEqual(self.found([old, new], kept, bundle=BUNDLE, digests={6: BUNDLE, 8: "d" * 64}), 5)
        # A later attempt at Linux alone isn't what that metadata names.
        kept[1].append(artifact_of(old, 9, "qualified-linux-3"))
        self.assertEqual(self.found([old, new], kept, bundle=BUNDLE, digests={6: BUNDLE, 8: "d" * 64}), 5)

    def test_what_github_no_longer_keeps_is_not_asked_for(self):
        run = run_of(1, updated_at=ago(days=3, minutes=1))
        with patch.object(rehearsal, "artifacts_of", side_effect=AssertionError("asked")):
            self.assertIsNone(self.found([run], {}))

    def test_a_run_qualifies_the_commit_it_names_and_one_that_names_none_its_own(self):
        for title, sha in ((f"Qualify {SHA}", SHA), ("Release", OTHER), (f"Qualify {SHA} again", None), ("Tests", None)):
            run = run_of(1, title)
            for wanted in (SHA, OTHER):
                with self.subTest(title=title, wanted=wanted):
                    self.assertEqual(self.found([run], {1: [artifact_of(run, 5)]}, wanted), 5 if wanted == sha else None)

    def test_what_another_repository_branch_or_workflow_made_does_not_count(self):
        for changes in ({"head_repository": {"id": 8}}, {"head_repository": None}, {"head_branch": "other"},
                        {"event": "push"}, {"path": ".github/workflows/tests.yml"}, {"status": "queued"}):
            run = run_of(1, **changes)
            with self.subTest(run=changes):
                self.assertIsNone(self.found([run], {1: [artifact_of(run, 5)]}))
        run = run_of(1)
        for changes in ({"id": 2}, {"head_branch": "other"}, {"head_sha": SHA}, {"head_repository_id": 8},
                        {"repository_id": 8}):
            with self.subTest(artifact=changes):
                self.assertIsNone(self.found([run], {1: [artifact_of(run, 5, **changes)]}))


class Walk(unittest.TestCase):
    def test_the_app_is_gone_through_as_the_rehearsed_commit_does(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        repository, work = Path(folder.name, "repository"), Path(folder.name, "work")
        (repository / "scripts").mkdir(parents=True)
        work.mkdir()

        def git(*arguments):
            return subprocess.run(["git", "-C", repository, "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                                   *arguments], check=True, capture_output=True, text=True).stdout.strip()
        git("init", "-q")
        git("commit", "-q", "--allow-empty", "-m", "before there was one")
        commits = [git("rev-parse", "HEAD")]
        for names in ("old names", "new names"):
            (repository / rehearsal.WALK).write_text(names)
            git("add", ".")
            git("commit", "-q", "-m", names)
            commits.append(git("rev-parse", "HEAD"))
        with patch.object(rehearsal, "SCRIPTS", repository / "scripts"):
            self.assertEqual([rehearsal.walk_of(sha, work).read_text() for sha in commits],
                             ["new names", "old names", "new names"])
            with self.assertRaises(subprocess.CalledProcessError):  # no commit here, which isn't one without a walk
                rehearsal.walk_of("f" * 40, work)


class Runner(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.state = Path(folder.name)
        (self.state / "asked").mkdir()
        (self.state / "tries").mkdir()
        self.recorded, self.free = [], 5
        self.answers, self.bundles, self.qualified = {}, {SHA: "1", OTHER: "2"}, [SHA, OTHER]
        for name, value in {"STATE": self.state, "has_room": lambda spare: self.free > spare,
                            "prepared": lambda sha, runs, bundle=None: self.bundles.get(sha),
                            "record": lambda *status: self.recorded.append(status),
                            "walk_of": lambda sha, work: work / "walk.py",
                            "query": lambda fields: next((data for sha, data in self.answers.items() if sha in fields),
                                                         answer())}.items():
            patched = patch.object(rehearsal, name, value)
            patched.start()
            self.addCleanup(patched.stop)
        runs = patch.object(rehearsal, "gh", lambda *_, **__: json.dumps({"workflow_runs": [
            run_of(9, f"Qualify {'e' * 40}", status="queued"),
            *(run_of(8 - place, f"Qualify {sha}") for place, sha in enumerate(self.qualified))]}))
        runs.start()
        self.addCleanup(runs.stop)

    def test_the_newest_commit_with_a_bundle_is_rehearsed_once(self):
        self.assertEqual(rehearsal.choose(), (SHA, "1"))
        self.answers[SHA] = answer("SUCCESS", COVERS)
        self.assertIsNone(rehearsal.choose())  # the older one ships only if somebody asks for it
        self.answers[SHA] = answer("FAILURE", COVERS)
        self.assertIsNone(rehearsal.choose())
        self.answers[SHA] = answer("SUCCESS", COVERS, releases=RELEASES[1:])
        self.assertEqual(rehearsal.choose(), (SHA, "1"))
        self.answers[SHA] = answer("SUCCESS", COVERS, offered="0.2.23")
        self.assertIsNone(rehearsal.choose())
        del self.bundles[SHA]
        self.assertEqual(rehearsal.choose(), (OTHER, "2"))

    def test_people_come_first_unless_somebody_waits_for_it(self):
        self.free = rehearsal.SPARE_SLOTS
        self.assertIsNone(rehearsal.choose())
        (self.state / "asked" / OTHER).touch()
        self.assertEqual(rehearsal.choose(), (OTHER, "2"))

    def test_without_a_slot_what_was_asked_for_waits_and_github_is_asked_nothing(self):
        (self.state / "asked" / OTHER).touch()
        self.free = 0
        with patch.object(rehearsal, "gh", side_effect=AssertionError("asked")), \
                contextlib.redirect_stdout(io.StringIO()) as said:
            self.assertIsNone(rehearsal.choose())
        self.assertIn(f"{OTHER} waits until a native slot", said.getvalue())
        self.free = 1
        self.assertEqual(rehearsal.choose(), (OTHER, "2"))
        self.assertEqual(rehearsal.tries_of(OTHER, "2"), 0)

    def test_what_was_asked_for_and_has_a_verdict_or_no_bundle_is_dropped(self):
        self.answers[OTHER] = answer("SUCCESS", COVERS)
        (self.state / "asked" / OTHER).touch()
        (self.state / "asked" / ("f" * 40)).touch()
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(rehearsal.choose(), (SHA, "1"))
        self.assertEqual(list((self.state / "asked").iterdir()), [])

    def test_a_failure_stands_until_the_checks_change_and_somebody_asks(self):
        failed = {"0.2.19": [{"kind": "bot_left_behind", "area": "windows", "detail": "1 of 2"}], "0.2.22": []}
        asked, verdict = self.state / "asked" / SHA, self.state / "reports" / SHA / "verdict.json"
        with patch.object(rehearsal, "checks", lambda: "before"):
            self.rehearse(failed)
            self.answers[SHA] = answer("FAILURE", COVERS)
            asked.write_text(BUNDLE)
            self.assertIsNone(rehearsal.choose())
            self.assertFalse(asked.exists())
        self.assertIsNone(rehearsal.choose())  # nobody asked
        asked.write_text(BUNDLE)
        self.assertEqual(rehearsal.choose(), (SHA, "1"))
        self.answers[SHA] = answer("SUCCESS", COVERS)
        self.assertIsNone(rehearsal.choose())
        self.rehearse(failed)  # by the changed ones
        self.answers[SHA] = answer("FAILURE", COVERS)
        asked.write_text(BUNDLE)
        self.assertIsNone(rehearsal.choose())
        verdict.unlink()
        asked.write_text(BUNDLE)
        self.assertIsNone(rehearsal.choose())

    def test_another_bundle_of_a_rehearsed_commit_is_rehearsed_too(self):
        self.answers[SHA] = answer("SUCCESS", COVERS)
        for named, chosen in ((BUNDLE, None), ("d" * 64, (SHA, "1"))):
            (self.state / "asked" / SHA).write_text(named)
            self.assertEqual(rehearsal.choose(), chosen)

    def test_a_request_made_meanwhile_is_kept(self):
        asked, passed = self.state / "asked" / SHA, {"0.2.19": [], "0.2.22": []}
        asked.touch()
        os.utime(asked, (1, 1))
        self.rehearse(passed)
        self.assertFalse(asked.exists())
        asked.touch()
        os.utime(asked, (2**31, 2**31))
        self.rehearse(passed)
        self.assertTrue(asked.exists())

    def test_no_try_is_used_up_where_no_status_can_be_written(self):
        with patch.object(rehearsal, "record", side_effect=rehearsal.Broken("HTTP 403")):
            for _ in range(rehearsal.TRIES + 1):
                with self.assertRaises(rehearsal.Broken):
                    rehearsal.rehearse(SHA, "1")
        self.assertTrue(rehearsal.wants(SHA, "1"))

    def test_another_bundle_has_tries_of_its_own(self):
        (self.state / "tries" / SHA).write_text(f"1 {rehearsal.TRIES}\n")
        self.assertFalse(rehearsal.wants(SHA, "1"))
        self.assertTrue(rehearsal.wants(SHA, "2"))

    def test_what_a_killed_rehearsal_left_is_removed_and_nothing_else(self):
        root = Path(tempfile.mkdtemp(prefix="ti", dir="/var/tmp"))
        self.addCleanup(rehearsal.shutil.rmtree, root, True)
        (self.state / "work/bundle").mkdir(parents=True)
        (self.state / f"reports/{SHA}").mkdir(parents=True)
        log = self.state / f"reports/{SHA}/from-0.2.19.log"
        calls = []
        with patch.object(rehearsal, "tool", lambda *command: calls.append(command)):
            log.write_text(f"prove-update: root={root}\n")
            log.with_suffix(".json").write_text("{}")
            rehearsal.clear_up()  # that one ended by itself
            self.assertTrue(root.exists())
            self.assertFalse((self.state / "work").exists())
            log.with_suffix(".json").unlink()
            (root / ".rehearse-update").touch()
            rehearsal.clear_up()
            self.assertEqual(calls, [("rehearse-update", "--root", str(root), "cleanup")])
            (root / ".rehearse-update").unlink()  # killed before anything ran in it
            rehearsal.clear_up()
        self.assertFalse(root.exists())
        for outside in ("/var/tmp/somebody", "/home/ti12345678", f"{self.state}"):
            log.write_text(f"prove-update: root={outside}\n")
            with patch.object(rehearsal.shutil, "rmtree") as removed:
                rehearsal.clear_up()
            self.assertEqual([call.args[0] for call in removed.call_args_list], [self.state / "work"])

    def test_a_bundle_is_prepared_inside_the_folder_that_is_cleared(self):
        sha = subprocess.run(["git", "-C", ROOT, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
        archive = f"cagents-0.2.23-{rehearsal.TARGET}.tar.gz"
        digest = hashlib.sha256(b"archive").hexdigest()
        files = {archive: b"archive", "install.sh": b"install", "cagents_0.2.23_amd64.deb": b"package",
                 "SHA256SUMS": f"{digest}  {archive}\n{hashlib.sha256(b'install').hexdigest()}  install.sh\n".encode(),
                 "release-metadata.json": json.dumps({"version": "0.2.23", "protocol": 334, "source_commit": sha,
                                                      "assets": {archive: {"sha256": digest}}}).encode()}

        def gh(*_, stdout, **__):
            with zipfile.ZipFile(stdout, "w") as packed:
                for name, content in files.items():
                    packed.writestr(name, content)
        folders = {}
        (work := self.state / "work").mkdir(parents=True)
        with patch.object(rehearsal, "gh", gh), patch.object(
                rehearsal, "tool", lambda name, *_, env=None: folders.setdefault(name, (env or {}).get("TMPDIR"))):
            self.assertEqual(rehearsal.fetch_bundle("1", sha, work), ("0.2.23", digest, work / "feed"))
        self.assertEqual(folders["release-files"], str(work))
        self.assertEqual({path.name for path in (work / "bundle").iterdir()}, set(files) - {"cagents_0.2.23_amd64.deb"})
        self.assertEqual({path.name for path in (work / "release").iterdir()}, {archive, "install.sh", "SHA256SUMS"})

    def test_only_the_releases_in_use_and_the_last_reports_are_kept(self):
        for name in ("published/0.2.18", "published/0.2.19", "published/.fetch-x", "trusting/0.2.18", "trusting/0.2.19"):
            (self.state / name).mkdir(parents=True)
        for number in range(rehearsal.REPORTS + 2):
            (folder := self.state / f"reports/{number}").mkdir(parents=True)
            os.utime(folder, (number, number))
            (self.state / f"tries/{number}").touch()
        rehearsal.prune(["0.2.19", "0.2.22"])
        self.assertEqual([[path.name for path in (self.state / name).iterdir()] for name in ("published", "trusting")],
                         [["0.2.19"], ["0.2.19"]])
        kept = {str(number) for number in range(2, rehearsal.REPORTS + 2)}
        for name in ("reports", "tries"):
            self.assertEqual({path.name for path in (self.state / name).iterdir()}, kept)

    def test_a_rehearsal_that_never_ends_is_broken_off(self):
        rehearsal.signal.signal(rehearsal.signal.SIGALRM, rehearsal.too_long)
        self.addCleanup(rehearsal.signal.signal, rehearsal.signal.SIGALRM, rehearsal.signal.SIG_DFL)
        with patch.object(rehearsal, "REHEARSAL_SECONDS", 1), \
                patch.object(rehearsal, "fetch_bundle", lambda *_: rehearsal.time.sleep(30)), \
                self.assertRaisesRegex(rehearsal.Broken, "took longer"):
            rehearsal.rehearse(SHA, "1")
        self.assertEqual(self.recorded[-1][:2], (SHA, "error"))
        self.assertFalse((self.state / "work").exists())

    def test_what_breaks_off_is_tried_again_and_then_given_up(self):
        def broken(*_):
            raise rehearsal.Broken("no\ndisk")

        with patch.object(rehearsal, "fetch_bundle", broken):
            for attempt in range(1, rehearsal.TRIES + 1):
                self.assertTrue(rehearsal.wants(SHA, "1"))
                with self.assertRaises(rehearsal.Broken):
                    rehearsal.rehearse(SHA, "1")
                self.assertEqual(self.recorded[-1][:2], (SHA, "error"))
                says = self.recorded[-1][2]
                self.assertEqual(says, f"{rehearsal.GAVE_UP} It broke off: no disk" if attempt == rehearsal.TRIES
                                 else "It broke off: no disk")
        self.assertFalse(rehearsal.wants(SHA, "1"))
        self.answers[SHA] = answer("PENDING")  # and one that was killed at its last try
        self.assertFalse(rehearsal.wants(SHA, "1"))
        self.assertTrue(self.recorded[-1][2].startswith(rehearsal.GAVE_UP))

    def rehearse(self, proofs, untimed={}, **once):
        once = {name.strip("_").replace("_", "."): failures for name, failures in once.items()}

        def update_from(source, *_, walk):
            self.assertEqual(getattr(walk, "name", None), "walk.py" if source == "0.2.19" else None)  # once, after the update most people make
            return proofs[source], once.get(source, []), untimed.get(source, [])
        with patch.object(rehearsal, "fetch_bundle", lambda *_: ("0.2.23", BUNDLE, self.state)), \
                patch.object(rehearsal, "trusting", lambda version: version), \
                patch.object(rehearsal, "update_from", update_from), \
                contextlib.redirect_stdout(io.StringIO()):
            rehearsal.rehearse(SHA, "1")
        return self.recorded

    def test_it_passes_only_if_the_update_from_every_release_did(self):
        lost = {"kind": "draft_lost", "area": "windows", "detail": "gone"}
        self.assertEqual(self.rehearse({"0.2.19": [], "0.2.22": []})[0][1], "pending")
        self.assertEqual(self.recorded[-1], (SHA, "success", COVERS))
        self.assertEqual(self.rehearse({"0.2.19": [lost], "0.2.22": []})[-1], (SHA, "failure", COVERS))
        kept = json.loads((self.state / "reports" / SHA / "verdict.json").read_text())
        self.assertEqual(kept["failed"], {"0.2.19": ["draft_lost: gone"]})
        with self.assertRaises(rehearsal.Broken):
            self.rehearse({"0.2.19": [], "0.2.22": None})
        self.assertEqual(self.recorded[-1][1], "error")

    def test_whoever_ships_is_told_what_failed_once(self):
        tabs = {"kind": "app_tabs", "area": "windows", "detail": "the x doesn't close it"}
        lost = {"kind": "draft_lost", "area": "windows", "detail": "gone"}
        said = f"{COVERS}; failed once: app_tabs"
        verdict = self.state / "reports" / SHA / "verdict.json"
        self.assertEqual(self.rehearse({"0.2.19": [], "0.2.22": []}, _0_2_19=[tabs])[-1], (SHA, "success", said))
        kept = json.loads(verdict.read_text())
        self.assertEqual((kept["covers"], kept["failed"], kept["failed_once"]),
                         (COVERS, {}, {"0.2.19": ["app_tabs: the x doesn't close it"]}))
        with patch.object(rehearsal, "query", return_value=answer("SUCCESS", said)), \
                contextlib.redirect_stdout(io.StringIO()) as output:
            self.assertEqual(rehearsal.main(["require", SHA, "--bundle", BUNDLE]), 0)
        self.assertIn("; failed once: app_tabs", output.getvalue())
        # So is that nobody could tell how long people wait, which fits beside it.
        slow = {"kind": "client_waited_too_long", "area": "startup", "detail": "346 ms", "waited_ms": 345.9}
        permission = [{"kind": f"app_{part}", "area": "app", "detail": ""} for part in ("permission", "order", "bot")]
        says = self.rehearse({"0.2.19": [], "0.2.22": []}, {"0.2.22": [slow | {"waited_ms": 301.2}, slow]}, _0_2_19=permission)[-1][2]
        self.assertEqual(says, f"{COVERS}; untimed 346 ms; failed once: app_permission, +2")
        self.assertLessEqual(len(says), 140)
        self.assertEqual(json.loads(verdict.read_text())["not_measured"], {"0.2.22": ["client_waited_too_long: 346 ms"] * 2})
        self.assertEqual(rehearsal.COVERS.search(says)[0], COVERS)
        # A refusal isn't blamed on it.
        self.assertEqual(self.rehearse({"0.2.19": [], "0.2.22": [lost]}, _0_2_19=[tabs])[-1], (SHA, "failure", COVERS))
        kept = json.loads(verdict.read_text())
        self.assertEqual((kept["failed"], kept["failed_once"]),
                         ({"0.2.22": ["draft_lost: gone"]}, {"0.2.19": ["app_tabs: the x doesn't close it"]}))

    def test_an_update_that_only_took_too_long_is_done_once_more(self):
        slow = {"kind": "client_waited_too_long", "area": "startup", "detail": "388 ms"}
        lost = {"kind": "draft_lost", "area": "windows", "detail": "gone"}
        tab, bot = ({"kind": f"app_{part}", "area": area, "detail": "said"} for part, area in (("tabs", "windows"), ("bot", "app")))
        crashed = {"kind": "window_gone", "area": "windows", "detail": "said"}
        for proofs, expected in (([[]], []), ([[tab, crashed]], [tab, crashed]), ([[slow], []], []), ([[slow], [slow]], [slow]), ([[slow], [lost]], [lost]),
                                 ([[slow], None], None), ([[slow, lost]], [slow, lost]), ([None], None),
                                 # A press in the app that failed once, or always.
                                 ([[tab], []], []), ([[tab, bot], []], []), ([[tab], [tab]], [tab]), ([[tab], [bot]], [bot]),
                                 ([[tab, slow], []], []), ([[tab, lost]], [tab, lost]),
                                 ([[tab], None], None)):
            left = list(proofs)

            def prove(_, __, report, log, walk):
                report.write_text(json.dumps({"legs": [], "left": len(left)}))
                report.with_suffix(".service.log").write_text(f"{len(left)}")
                log.write_text("")
                shutil.rmtree(shots := report.with_suffix(".shots"), ignore_errors=True)
                if left[0]:
                    shots.mkdir()
                    (shots / f"{len(left)}").touch()
                return left.pop(0)

            with patch.object(rehearsal, "trusting", lambda version: version), patch.object(rehearsal, "prove", prove), \
                    contextlib.redirect_stdout(io.StringIO()) as output:
                self.assertEqual(rehearsal.update_from("0.2.19", "feed", self.state, walk="walk.py"),
                                 (expected, proofs[0] if len(proofs) == 2 and expected == [] else [], []))
            self.assertEqual(left, [])
            told = [f"release-rehearsal: from 0.2.19, which is done once more: {failure['kind']}: {failure['detail']}"
                    for failure in proofs[0] or ()] if len(proofs) == 2 else []
            self.assertEqual(output.getvalue().splitlines(), told)
            if len(proofs) == 2:
                for name, tries_left in (("from-0.2.19-first", 2), ("from-0.2.19", 1)):
                    self.assertEqual(json.loads((self.state / f"{name}.json").read_text())["left"], tries_left)
                    self.assertEqual((self.state / f"{name}.service.log").read_text(), str(tries_left))
                self.assertEqual([path.name for path in (self.state / "from-0.2.19-first.shots").iterdir()], ["2"])

    def test_too_slow_is_not_measured_where_others_work_explains_it_and_all_else_counts(self):
        whole = {"draft_left": True, "restarted_ms": 1200, "app": [{"part": "window"}],
                 "stopped_chats": {"took_s": 5}, "github_bytes": 9, "legs": [{}]}
        slow, explained, crashed, lost, tab = (
            {"kind": kind, "area": area, "detail": "", **more} for kind, area, more in (
                ("client_waited_too_long", "startup", {"too_busy": False}),
                ("command_waited_too_long", "switch", {"too_busy": True}),
                ("harness_exception", "harness", {}), ("draft_lost", "windows", {}), ("app_tabs", "app", {})))

        def update(*tries):
            left, script = list(tries), self.state / "prove-update"
            script.write_text("#!/bin/sh\nn=$(cat $0.n 2>/dev/null || echo 0); echo $((n + 1)) > $0.n\n"
                              + "".join(f"[ $n != {n} ] || {{ echo '{json.dumps(said)}' > {self.state}/from-0.2.22.json; "
                                        f"exit {int(bool(said['failures']))}; }}\n" for n, said in enumerate(left)))
            script.chmod(0o755)
            Path(f"{script}.n").unlink(missing_ok=True)
            with patch.object(rehearsal, "trusting", lambda version: version), \
                    patch.object(rehearsal, "SCRIPTS", self.state), contextlib.redirect_stdout(io.StringIO()):
                return rehearsal.update_from("0.2.22", "feed", self.state, walk="walk.py")

        def report(*failures, **other):
            return whole | {"failures": list(failures)} | other
        busy, unknown = report(explained), report(explained, slow)
        self.assertEqual(update(busy, busy), ([], [], [explained, explained]))
        self.assertEqual(update(report(explained, tab), busy), ([], [tab], [explained, explained]))
        self.assertEqual(update(report(tab), busy), ([], [tab], [explained]))
        self.assertEqual(update(busy, report()), ([], [explained], []))
        # Twice too slow, and others' work doesn't explain it.
        self.assertEqual(update(unknown, unknown), ([explained, slow], [], []))
        self.assertEqual(update(unknown, report(slow, crashed)), ([slow], [], []))
        # Once it does and once it doesn't, or it was met once.
        for tries in ((busy, unknown), (unknown, busy), (report(tab), unknown)):
            with self.assertRaisesRegex(rehearsal.Busy, "too slow from 0.2.22 in one of two updates"):
                update(*tries)
        # Not everything else was looked at, so that isn't a pass, nor does it refuse the commit.
        for halfway in (report(explained, crashed), report(explained, restarted_ms=None),
                        report(explained, draft_left=False), report(explained, app=[]),
                        report(explained, stopped_chats=None), report(explained, stopped_chats={"waited_s": 220})):
            for first in (busy, unknown, halfway):
                self.assertEqual(update(first, halfway), (None, [], []))
            self.assertEqual(update(halfway, busy), ([], [], [explained, explained]))
        # What isn't about time refuses it, however busy the host was.
        self.assertEqual(update(busy, report(explained, lost)), ([explained, lost], [], []))
        self.assertEqual(update(busy, report(explained, tab)), ([explained, tab], [], []))

    def test_a_busy_host_never_passes_or_hides_a_failure_and_is_given_up(self):
        def updates(**ends):
            def update_from(source, *_, walk):
                if isinstance(end := ends[source.replace(".", "_")], Exception):
                    raise end
                return end, [], []
            return patch.object(rehearsal, "update_from", update_from)
        busy, lost = rehearsal.Busy("too slow, busy"), {"kind": "draft_lost", "area": "windows", "detail": "gone"}
        with patch.object(rehearsal, "fetch_bundle", lambda *_: ("0.2.23", BUNDLE, self.state)), \
                patch.object(rehearsal, "trusting", lambda version: version), \
                contextlib.redirect_stdout(io.StringIO()):
            with updates(**{"0_2_19": busy, "0_2_22": [lost]}):
                rehearsal.rehearse(SHA, "1")
            self.assertEqual(self.recorded[-1], (SHA, "failure", COVERS))
            with updates(**{"0_2_19": busy, "0_2_22": []}):
                for attempt in range(1, rehearsal.TRIES + 1):
                    self.assertTrue(rehearsal.wants(SHA, "1"))
                    with self.assertRaises(rehearsal.Busy):
                        rehearsal.rehearse(SHA, "1")
                    gave_up = f"{rehearsal.GAVE_UP} " if attempt == rehearsal.TRIES else ""
                    self.assertEqual(self.recorded[-1], (SHA, "error", f"{gave_up}Can't tell: too slow, busy"))
            self.assertFalse(rehearsal.wants(SHA, "1"))

    def test_a_proof_that_wrote_no_report_or_only_tripped_over_itself_says_nothing(self):
        self.assertEqual(rehearsal.PROOF_SECONDS, 2700)
        report, script = self.state / "report.json", self.state / "prove-update"
        harness = {"kind": "harness_exception", "area": "harness", "detail": ""}
        lost = {"kind": "draft_lost", "area": "windows", "detail": ""}
        whole = {"draft_left": True, "restarted_ms": 1200, "app": [{"part": "window"}],
                 "stopped_chats": {"took_s": 5}, "github_bytes": 9, "legs": [{"way": "by itself"}]}
        headless, elsewhere = whole | {"draft_left": False}, whole | {"github_bytes": 0}
        installer = elsewhere | {"legs": [{"way": "install"}]}
        for failures, status, expected, rest in (
                ([], 0, [], whole), ([lost], 1, [lost], whole), ([lost], 1, [lost], headless),
                ([harness, lost], 1, [lost], whole), ([harness], 1, None, whole), ([], 1, None, whole),
                ([lost], 0, None, whole), (None, 0, None, whole), ([], 0, None, headless),
                ([], 0, None, whole | {"restarted_ms": None}), ([], 0, None, elsewhere), ([], 0, [], installer),
                ([], 0, None, whole | {"app": [{"part": "bot"}]}),
                ([], 0, None, whole | {"stopped_chats": None}),
                ([], 0, None, whole | {"stopped_chats": {}}),
                ([], 0, None, whole | {"stopped_chats": {"waited_s": 200}}),
                ([], 0, None, {})):
            script.write_text("#!/bin/sh\n" + ("" if failures is None else
                              f"echo '{json.dumps({'failures': failures, **rest})}' > {report}\n") + f"exit {status}\n")
            script.chmod(0o755)
            with patch.object(rehearsal, "SCRIPTS", self.state):
                self.assertEqual(rehearsal.prove("old", "feed", report, self.state / "log", walk="walk.py"), expected)
        script.write_text(f"#!/bin/sh\necho \"$*\" > {self.state}/arguments\n"
                          f"echo '{json.dumps({'failures': [], **whole, 'app': []})}' > {report}\n")
        for walk, expected in (("of/the/commit.py", None), (None, [])):
            with patch.object(rehearsal, "SCRIPTS", self.state):
                self.assertEqual(rehearsal.prove("old", "feed", report, self.state / "log", walk), expected)
            self.assertEqual("--button --app of/the/commit.py --restart" in (self.state / "arguments").read_text(), bool(walk))
            self.assertIn("--restart --steps --providers", (self.state / "arguments").read_text())
            self.assertEqual("--app" in (self.state / "arguments").read_text(), bool(walk))
            self.assertIn("--hold 24", (self.state / "arguments").read_text())
        script.write_text(f"#!/bin/sh\necho '{json.dumps({'failures': [], **(whole | {'stopped_chats': None})})}' > {report}\n")
        with patch.object(rehearsal, "SCRIPTS", self.state):
            self.assertEqual(rehearsal.prove("old", "feed", report, self.state / "log", walk=None), [])


if __name__ == "__main__":
    unittest.main()
