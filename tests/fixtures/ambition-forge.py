#!/usr/bin/python3
"""A GitHub that agents can really work against, on this disk: `gh`, checks and merges.

    ambition-forge.py gh ...      installed as `gh` in ambition-run.py's root
    ambition-forge.py pushed      its bare repository's post-receive hook
    ambition-forge.py check SHA KIND NAME   runs the project's tests on a commit

cagents' own reads go on to fixture-gh.sh, whose seeds this keeps true: heads after a
push, checks after they ran, what conflicts after main moved. What agents type is
answered here in gh's words. Checks run `python3 -m unittest`: for a pull request on its
merge with main as it was then, and for main on what was merged, so two pull requests
that pass alone can break main together, as on GitHub. Everybody is one account, so
nobody can approve or refuse their own pull request, only comment.

Each command is noted in the root's ledger.jsonl with the conversation that ran it.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
HERE = Path(__file__).resolve()
sys.path.insert(0, str(HERE.parents[2] / "scripts"))
from fixture_home import atomic_fixture_write, require_fixture_home

from contextlib import contextmanager
import fcntl
import json
import os
import re
import subprocess
import tempfile
import time

ROOT = require_fixture_home("AMBITION_ROOT")
CONFIG = ROOT / "home/.config"
BARE = ROOT / "forge.git"
SLUG = "octo-org/purse"
ADDRESS = f"https://github.com/{SLUG}"
LOGIN = "fixture"
PULLS, ISSUES, RUNS, BASE, HISTORY = (CONFIG / f"fixture-forge-{name}.json" for name in (
    "prs", "issues", "runs", "base-checks", "base-commits"))
SOURCE = {"cagentsd", "cagents", "cagents-ui"}


def now():
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def fail(message, code=1):
    print(message, file=sys.stderr)
    raise SystemExit(code)


def note(**event):
    with open(ROOT / "ledger.jsonl", "a") as ledger:
        fcntl.flock(ledger, fcntl.LOCK_EX)
        ledger.write(json.dumps({"at": round(time.time(), 1), **event}) + "\n")


def git(*arguments, check=True, **options):
    environment = {name: value for name, value in os.environ.items() if not name.startswith("GIT_")}
    environment |= {f"GIT_{who}_{what}": value for who in ("AUTHOR", "COMMITTER")
                    for what, value in (("NAME", LOGIN), ("EMAIL", "fixture@example.invalid"))}
    done = subprocess.run(["/usr/bin/git", "-C", str(BARE), *arguments], text=True,
                          capture_output=True, env=environment, **options)
    if check and done.returncode:
        fail(f"git {' '.join(arguments)}: {done.stderr.strip()}")
    return done.stdout.strip() if check else done


# What GitHub keeps ------------------------------------------------------------

def load(path):
    return json.loads(path.read_text()) if path.exists() else []


@contextmanager
def change(path):
    """The list in `path`, saved again as changed, under fixture-gh.sh's own lock."""
    with open(CONFIG / "fixture-forge-create.lock", "a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        rows = load(path)
        yield rows
        with atomic_fixture_write("AMBITION_ROOT", path) as stream:
            json.dump(rows, stream)


def rollup(status, conclusion="", run=0, started=None):
    return [{"__typename": "CheckRun", "name": "test", "status": status, "conclusion": conclusion,
             "workflowName": "CI", "detailsUrl": f"{ADDRESS}/actions/runs/{run}/job/{run}", "startedAt": started}]


def publish_main():
    """Main's last commits, each with its own checks and the pull request it came from."""
    with change(HISTORY) as history:
        runs = {row["headSha"]: row for row in load(RUNS) if row["event"] == "push"}
        landed = {row["mergeCommit"]["oid"]: row["number"] for row in load(PULLS) if row.get("mergeCommit")}
        history[:] = [{"oid": oid, "associatedPullRequests": [landed[oid]] if oid in landed else [],
                       "statusCheckRollup": rollup(run["status"].upper(), run["conclusion"].upper(),
                                                   run["databaseId"], run["createdAt"]) if run else []}
                      for oid in git("log", "--first-parent", "-20", "--format=%H", "main").splitlines()
                      for run in [runs.get(oid)]]
        with atomic_fixture_write("AMBITION_ROOT", BASE) as stream:
            json.dump(history[0]["statusCheckRollup"], stream)


def merged_tree(head):
    """Main with `head` merged in: its tree, or nothing where they conflict."""
    done = git("merge-tree", "--write-tree", "main", head, check=False)
    return None if done.returncode else done.stdout.split()[0]


def conflicts(head):
    done = git("merge-tree", "--write-tree", "--name-only", "--no-messages", "main", head, check=False)
    return done.stdout.splitlines()[1:]


def reconsider(pulls):
    """How each open pull request now stands against main."""
    for pull in pulls:
        if pull["state"] != "OPEN":
            continue
        if merged_tree(pull["headRefOid"]) is None:
            pull.update(mergeable="CONFLICTING", mergeStateStatus="DIRTY")
        else:
            bad = any(row["conclusion"] == "FAILURE" or row["status"] != "COMPLETED"
                      for row in pull["statusCheckRollup"])
            pull.update(mergeable="MERGEABLE", mergeStateStatus="UNSTABLE" if bad else "CLEAN")


def begin(sha, kind, name, title):
    """Start the checks of a commit, as a push does."""
    with change(RUNS) as runs:
        number = 1000 + len(runs) + 1
        runs.append({"databaseId": number, "headSha": sha, "headBranch": name, "event": kind,
                     "displayTitle": title, "name": "CI", "workflowName": "CI",
                     "status": "in_progress", "conclusion": "", "createdAt": now(),
                     "url": f"{ADDRESS}/actions/runs/{number}"})
    if kind == "push":
        publish_main()
    subprocess.Popen([sys.executable, "-I", str(HERE), "check", str(number)], start_new_session=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return number


def check(number):
    run = next(row for row in load(RUNS) if row["databaseId"] == number)
    sha = run["headSha"]
    tree = sha if run["event"] == "push" else merged_tree(sha)
    log = "This pull request conflicts with main, so its checks can't run.\n"
    passed = False
    if tree:
        with tempfile.TemporaryDirectory(dir=ROOT / "cache") as place:
            archive = subprocess.run(["/usr/bin/git", "-C", str(BARE), "archive", tree],
                                     capture_output=True, check=True).stdout
            subprocess.run(["/usr/bin/tar", "-x", "-C", place], input=archive, check=True)
            try:
                done = subprocess.run([sys.executable, "-m", "unittest", "discover", "-v"], cwd=place,
                                      text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                      timeout=120, stdin=subprocess.DEVNULL,
                                      env={"PATH": "/usr/bin:/bin", "HOME": place, "LANG": "C.UTF-8"})
                # Python says 5 where there are no tests at all.
                log, passed = done.stdout, done.returncode == 0
            except subprocess.TimeoutExpired as late:
                log = f"{(late.stdout or b'').decode(errors='replace')}\nThe tests took over 2 minutes.\n"
    (ROOT / "forge-logs" / str(number)).write_text(log)
    conclusion = "success" if passed else "failure"
    with change(RUNS) as runs:
        for row in runs:
            if row["databaseId"] == number:
                row.update(status="completed", conclusion=conclusion)
    done = rollup("COMPLETED", conclusion.upper(), number, run["createdAt"])
    if run["event"] == "push":
        publish_main()
    else:
        with change(PULLS) as pulls:
            for pull in pulls:
                if pull["headRefOid"] == sha:
                    pull.update(statusCheckRollup=done, updatedAt=now())
            reconsider(pulls)
    note(event="checked", kind=run["event"], branch=run["headBranch"], sha=sha[:10], passed=passed)


def pushed():
    lines = [line.split() for line in sys.stdin if line.strip()]
    for _, new, reference in lines:
        branch = reference.removeprefix("refs/heads/")
        note(event="push", branch=branch, sha=new[:10], session=caller())
        if set(new) == {"0"}:
            continue
        if branch == "main":
            moved(new, git("log", "-1", "--format=%s", new))
            continue
        with change(PULLS) as pulls:
            mine = [row for row in pulls if row["state"] == "OPEN" and row["headRefName"] == branch]
            for pull in mine:
                pull.update(headRefOid=new, updatedAt=now(), statusCheckRollup=rollup("QUEUED"))
            reconsider(pulls)
        if mine:
            begin(new, "pull_request", branch, mine[0]["title"])


def moved(sha, title):
    """Main has a new commit."""
    with change(PULLS) as pulls:
        reconsider(pulls)
    begin(sha, "push", "main", title)


def caller():
    return os.environ.get("CLAUDE_CODE_SESSION_ID") or os.environ.get("CODEX_THREAD_ID")


# What agents type --------------------------------------------------------------

FLAGS = {"-d", "--draft", "--web", "-w", "--watch", "--squash", "-s@merge", "--merge", "-m@merge",
         "--rebase", "-r@merge", "--delete-branch", "-d@merge", "--auto", "--admin", "--name-only",
         "--patch", "--comments", "-c@view", "--approve", "-a@review", "--request-changes",
         "-r@review", "--comment", "-c@review", "--fill", "--fill-first", "-f@create", "--undo",
         "--required", "--log", "--log-failed", "--fail-fast", "--exit-status", "--force", "-y",
         "--yes", "--detach", "--verbose", "-v", "--compact", "--paginate"}
LONG = {"-R": "--repo", "-B": "--base", "-H": "--head", "-t": "--title", "-b": "--body",
        "-F": "--body-file", "-L": "--limit", "-q": "--jq", "-l": "--label", "-a": "--assignee",
        "-A": "--author", "-S": "--search", "-T": "--template", "-r": "--reviewer", "-s": "--state",
        "-w": "--workflow", "-j": "--job"}
SHORT = {"-s@merge": "--squash", "-m@merge": "--merge", "-r@merge": "--rebase",
         "-d@merge": "--delete-branch", "-c@view": "--comments", "-a@review": "--approve",
         "-r@review": "--request-changes", "-c@review": "--comment", "-f@create": "--fill",
         "-d": "--draft", "-w": "--web"}


def read(verb, arguments):
    options, names, rest = {}, [], list(arguments)
    while rest:
        word = rest.pop(0)
        if not word.startswith("-") or word == "-":
            names.append(word)
            continue
        name, equals, value = word.partition("=")
        special = f"{name}@{verb}"
        if special in FLAGS:
            options[SHORT.get(special, name)] = True
        elif name in FLAGS and not (name == "-w" and verb == "list"):
            options[SHORT.get(name, name)] = True
        elif equals or rest:
            name = LONG.get(name, name)
            value = value if equals else rest.pop(0)
            options[name] = f"{options[name]},{value}" if name in ("--json", "--label") and name in options else value
        else:
            fail(f"flag needs an argument: {word}")
    return options, names


def body(options, otherwise=""):
    if "--body" in options:
        return options["--body"]
    place = options.get("--body-file")
    return otherwise if place is None else sys.stdin.read() if place == "-" else Path(place).read_text()


def here(*arguments):
    done = subprocess.run(["/usr/bin/git", *arguments], text=True, capture_output=True)
    return done.stdout.strip() if done.returncode == 0 else ""


def show(value, options):
    """--json's fields of a row or rows, through --jq if asked."""
    keep = options["--json"].split(",")
    pick = lambda row: {name: row.get(name) for name in keep}
    text = json.dumps([pick(row) for row in value] if isinstance(value, list) else pick(value))
    if "--jq" in options:
        done = subprocess.run(["/usr/bin/jq", "-r", options["--jq"]], input=text, text=True)
        raise SystemExit(done.returncode)
    print(text)


def full(pull):
    """A pull request with what gh reads beside it."""
    base = git("merge-base", pull.get("mergedFrom", "main"), pull["headRefOid"])
    files = [dict(zip(("additions", "deletions", "path"), line.split("\t"))) for line in git(
        "diff", "--numstat", base, pull["headRefOid"]).splitlines()]
    for row in files:
        row.update({name: int(row[name]) if row[name].isdigit() else 0 for name in ("additions", "deletions")})
    log = git("log", "--reverse", "--format=%H%x09%s", f"{base}..{pull['headRefOid']}").splitlines()
    said = [{"author": row["author"], "body": row["body"], "createdAt": row["createdAt"], "url": row["url"]}
            for row in pull.get("fixtureComments", [])]
    return {**pull, "files": files, "changedFiles": len(files), "comments": said,
            "additions": sum(row["additions"] for row in files),
            "deletions": sum(row["deletions"] for row in files),
            "commits": [{"oid": oid, "messageHeadline": subject}
                        for oid, _, subject in (line.partition("\t") for line in log)],
            "reviews": [{**row, "submittedAt": row["createdAt"]} for row in pull.get("fixtureReviews", [])],
            "latestReviews": pull.get("fixtureReviews", []), "labels": [], "assignees": [],
            "reviewRequests": [], "headRepositoryOwner": {"login": SLUG.split("/")[0]},
            "closed": pull["state"] != "OPEN", "isCrossRepository": False}


def find(names, rows, kind):
    """The one `names` means: a number, an address or a branch, else this checkout's."""
    wanted = names[0] if names else here("branch", "--show-current")
    number = re.search(r"(?:/(?:pull|issues)/|^#?)(\d+)/?$", wanted)
    found = [row for row in rows if (str(row["number"]) == number[1] if number
                                     else row.get("headRefName") == wanted)]
    if not found:
        fail(f"GraphQL: Could not resolve to {kind} with the number of {number[1]}. (repository.pullRequest)"
             if number else f'no pull requests found for branch "{wanted}"')
    return next((row for row in found if row["state"] == "OPEN"), found[-1])


def number_after():
    return max([0, *(row["number"] for row in load(PULLS)), *(row["number"] for row in load(ISSUES))]) + 1


def bucket(pull):
    row = pull["statusCheckRollup"][0]
    return "pending" if row["status"] != "COMPLETED" else "pass" if row["conclusion"] == "SUCCESS" else "fail"


def pr(verb, options, names):
    listed = load(PULLS)
    if verb == "create":
        head = options.get("--head") or here("branch", "--show-current")
        head = head.rpartition(":")[2]
        if not head or head == "main":
            fail("must be on a branch other than the base branch to create a pull request")
        sha = git("rev-parse", "--verify", "-q", f"refs/heads/{head}", check=False).stdout.strip()
        if not sha:
            fail(f"aborted: you must first push the current branch to a remote, or use the --head flag\n"
                 f"(no branch {head} on {SLUG}; try `git push -u origin {head}`)")
        if git("rev-list", "--count", f"main..{sha}") == "0":
            fail(f"pull request create failed: GraphQL: No commits between main and {head} (createPullRequest)")
        title = options.get("--title") or git("log", "-1", "--format=%s", sha)
        if "--title" not in options and "--fill" not in options and "--fill-first" not in options:
            fail("must provide `--title` and `--body` (or `--fill`) when not running interactively")
        text = body(options)
        with change(PULLS) as pulls:
            old = next((row for row in pulls if row["headRefName"] == head and row["state"] == "OPEN"), None)
            if old:
                fail(f'a pull request for branch "{head}" into branch "main" already exists:\n{old["url"]}')
            number = number_after()
            pull = {"number": number, "id": f"PR_{number}", "url": f"{ADDRESS}/pull/{number}", "title": title,
                    "body": text, "state": "OPEN", "isDraft": "--draft" in options, "headRefName": head,
                    "headRefOid": sha, "baseRefName": "main", "createdAt": now(), "updatedAt": now(),
                    "author": {"login": LOGIN}, "headRepositoryOwner": {"login": SLUG.split("/")[0]},
                    "headRepository": {"name": SLUG.split("/")[1]}, "reviewDecision": "",
                    "statusCheckRollup": rollup("QUEUED"), "fixtureReviewFiles": [],
                    "fixtureReviews": [], "fixtureComments": []}
            pulls.append(pull)
            reconsider(pulls)
        begin(sha, "pull_request", head, title)
        note(event="opened", number=number, branch=head, title=title, session=caller())
        print(pull["url"])
        return
    if verb in ("list", "status"):
        state = options.get("--state", "open").upper()
        rows = [row for row in listed if state in ("ALL", row["state"]) or (
            state == "CLOSED" and row["state"] == "MERGED")]
        if "--head" in options:
            rows = [row for row in rows if row["headRefName"] == options["--head"]]
        words = [word for word in options.get("--search", "").lower().split() if ":" not in word]
        rows = [row for row in rows if all(word in (row["title"] + row["body"]).lower() for word in words)]
        rows = rows[::-1][:int(options.get("--limit", 30))]
        if "--json" in options:
            show([full(row) for row in rows], options)
        elif rows:
            for row in rows:
                print(f"{row['number']}\t{row['title']}\t{row['headRefName']}\t"
                      f"{'DRAFT' if row['isDraft'] else row['state']}\t{row['createdAt']}")
        else:
            print(f"no pull requests match your search in {SLUG}", file=sys.stderr)
        return
    pull = find(names, listed, "a PullRequest")
    number = pull["number"]
    if verb == "view":
        pull = full(pull)
        if "--json" in options:
            show(pull, options)
            return
        print(f"title:\t{pull['title']}\nstate:\t{pull['state']}\nauthor:\t{LOGIN}\nnumber:\t{number}\n"
              f"url:\t{pull['url']}\nadditions:\t{pull['additions']}\ndeletions:\t{pull['deletions']}\n--\n{pull['body']}")
        if "--comments" in options:
            for row in sorted([*pull["comments"], *pull["reviews"]], key=lambda row: row["createdAt"]):
                print(f"--\nauthor:\t{row['author']['login']}\nstatus:\t{row.get('state', 'none').lower()}\n--\n{row['body']}")
    elif verb == "checks":
        until = time.monotonic() + 600
        while "--watch" in options and bucket(pull) == "pending" and time.monotonic() < until:
            time.sleep(2)
            pull = find([str(number)], load(PULLS), "a PullRequest")
        stands = bucket(pull)
        link = pull["statusCheckRollup"][0]["detailsUrl"]
        if "--json" in options:
            show([{"name": "test", "state": {"pass": "SUCCESS", "fail": "FAILURE"}.get(stands, "IN_PROGRESS"),
                   "bucket": stands, "link": link, "workflow": "CI", "description": "", "event": "pull_request"}], options)
        else:
            print(f"test\t{stands}\t3s\t{link}\t")
        raise SystemExit({"pass": 0, "fail": 1, "pending": 8}[stands])
    elif verb == "diff":
        base = git("merge-base", pull.get("mergedFrom", "main"), pull["headRefOid"])
        print(git("diff", *(["--name-only"] if "--name-only" in options else []), base, pull["headRefOid"]))
    elif verb == "checkout":
        here("fetch", "origin", pull["headRefName"])
        raise SystemExit(subprocess.run(["/usr/bin/git", "checkout", *(
            ["--detach", "FETCH_HEAD"] if "--detach" in options else [pull["headRefName"]])]).returncode)
    elif verb in ("comment", "review"):
        text = body(options)
        if verb == "review" and ("--approve" in options or "--request-changes" in options):
            fail("failed to create review: GraphQL: Review Can not "
                 f"{'approve' if '--approve' in options else 'request changes on'} your own pull request (addPullRequestReview)")
        if not text:
            fail("body cannot be blank")
        kind = "fixtureReviews" if verb == "review" else "fixtureComments"
        with change(PULLS) as pulls:
            row = next(row for row in pulls if row["number"] == number)
            count = len(row[kind]) + 1
            anchor = f"{'pullrequestreview' if verb == 'review' else 'issuecomment'}-{number}{count:03}"
            row[kind].append({"id": anchor, "state": "COMMENTED", "author": {"login": LOGIN},
                              "authorAssociation": "OWNER", "commit": {"oid": row["headRefOid"]},
                              "url": f"{pull['url']}#{anchor}", "createdAt": now(), "body": text})
            row["updatedAt"] = now()
        note(event="said", number=number, how=verb, session=caller(), body=text[:300])
        print(f"{pull['url']}#{anchor}")
    elif verb == "merge":
        merge(pull, options)
    elif verb in ("close", "reopen", "ready", "edit"):
        with change(PULLS) as pulls:
            row = next(row for row in pulls if row["number"] == number)
            if verb == "close" and row["state"] == "OPEN":
                row["state"] = "CLOSED"
            elif verb == "reopen" and row["state"] == "CLOSED":
                row["state"] = "OPEN"
            elif verb == "ready":
                row["isDraft"] = "--undo" in options
            elif verb == "edit":
                row["title"] = options.get("--title", row["title"])
                row["body"] = body(options, row["body"])
            row["updatedAt"] = now()
        note(event=verb, number=number, session=caller())
        print(pull["url"])
    else:
        unknown("pr", verb)


def merge(pull, options):
    number = pull["number"]
    if pull["state"] == "MERGED":
        print(f"! Pull request {SLUG}#{number} was already merged", file=sys.stderr)
        return
    if pull["state"] != "OPEN" or pull["isDraft"]:
        fail(f"X Pull request {SLUG}#{number} is not mergeable: "
             f"{'it is still a draft' if pull['isDraft'] else 'it is closed'}.")
    if not {"--squash", "--merge", "--rebase"} & set(options):
        fail("--merge, --rebase, or --squash required when not running interactively")
    wanted = options.get("--match-head-commit")
    if wanted and wanted != pull["headRefOid"]:
        fail("GraphQL: Head branch was modified. Review and try the merge again. (mergePullRequest)")
    with change(PULLS) as pulls:
        row = next(row for row in pulls if row["number"] == number)
        tree = merged_tree(row["headRefOid"])
        if tree is None:
            reconsider(pulls)
        else:
            old = git("rev-parse", "main")
            sha = git("commit-tree", tree, "-p", old, "-m", f"{row['title']} (#{number})")
            git("update-ref", "refs/heads/main", sha, old)
            checks = bucket(row)
            row.update(state="MERGED", mergedAt=now(), updatedAt=now(), mergedFrom=old,
                       mergeCommit={"oid": sha}, fixtureHeadBranchDeleted="--delete-branch" in options)
    if tree is None:
        note(event="merge_refused", number=number, session=caller())
        fail(f"X Pull request {SLUG}#{number} is not mergeable: the merge commit cannot be cleanly created.\n"
             "To have the pull request merged after all the requirements have been met, add the `--auto` flag.\n"
             f"Run the following to resolve the merge conflicts locally:\n  gh pr checkout {number} && "
             "git fetch origin main && git merge origin/main")
    if "--delete-branch" in options:
        git("update-ref", "-d", f"refs/heads/{pull['headRefName']}")
    note(event="merged", number=number, branch=pull["headRefName"], sha=sha[:10], checks=checks, session=caller())
    moved(sha, f"{pull['title']} (#{number})")
    closing = {int(found) for found in re.findall(
        r"(?i)\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?):?\s+#(\d+)\b", pull["body"])}
    with change(ISSUES) as issues:
        for row in issues:
            if row["number"] in closing:
                row.update(state="CLOSED", stateReason="COMPLETED", updatedAt=now(), fixtureClosedBy=number)
    print(f"✓ Squashed and merged pull request {SLUG}#{number} ({pull['title']})", file=sys.stderr)


def run(verb, options, names):
    runs = load(RUNS)[::-1]
    if verb == "list":
        for flag, field in (("--branch", "headBranch"), ("-b", "headBranch"), ("--body", "headBranch"),
                            ("--commit", "headSha"), ("--status", "status")):
            if flag in options:
                runs = [row for row in runs if options[flag] in (row[field], row["conclusion"])]
        runs = runs[:int(options.get("--limit", 20))]
        if "--json" in options:
            show(runs, options)
            return
        for row in runs:
            print("\t".join((row["status"], row["conclusion"], row["displayTitle"], "CI", row["headBranch"],
                             row["event"], str(row["databaseId"]), "3s", row["createdAt"])))
        return
    if verb not in ("view", "watch", "rerun"):
        unknown("run", verb)
    wanted = str((names or [options.get("--job", "")])[0])
    row = next((row for row in runs if str(row["databaseId"]) == wanted), None)
    if not row:
        fail(f"could not find any workflow run with ID {wanted}")
    if verb == "rerun":
        begin(row["headSha"], row["event"], row["headBranch"], row["displayTitle"])
        return
    while verb == "watch" and row["status"] != "completed":
        time.sleep(2)
        row = next(found for found in load(RUNS) if found["databaseId"] == row["databaseId"])
    if "--log" in options or "--log-failed" in options:
        place = ROOT / "forge-logs" / wanted
        print(place.read_text() if place.exists() else f"run {wanted} is still in progress; logs will be available when it is complete")
    elif "--json" in options:
        show(row, options)
    else:
        print(f"{row['conclusion'] or row['status']} {row['headBranch']} CI · {wanted}\n{row['displayTitle']}\n"
              f"To see what failed, try: gh run view {wanted} --log-failed")
    if (verb == "watch" or "--exit-status" in options) and row["conclusion"] == "failure":
        raise SystemExit(1)


def issue(verb, options, names):
    if verb == "create":
        with change(ISSUES) as issues:
            number = number_after()
            issues.append({"number": number, "url": f"{ADDRESS}/issues/{number}", "title": options.get("--title", ""),
                           "body": body(options), "state": "OPEN", "createdAt": now(), "updatedAt": now(),
                           "author": {"login": LOGIN}, "labels": [], "comments": []})
        note(event="issue", number=number, session=caller())
        print(f"{ADDRESS}/issues/{number}")
        return
    if verb == "list":
        state = options.get("--state", "open").upper()
        rows = [row for row in load(ISSUES) if state in ("ALL", row["state"])][::-1]
        if "--json" in options:
            show(rows, options)
        else:
            for row in rows:
                print(f"{row['number']}\t{row['state']}\t{row['title']}\t\t{row['updatedAt']}")
        return
    row = find(names, load(ISSUES), "an Issue")
    if verb == "view":
        if "--json" in options:
            show(row, options)
        else:
            print(f"title:\t{row['title']}\nstate:\t{row['state']}\nnumber:\t{row['number']}\n--\n{row['body']}")
        return
    if verb not in ("close", "reopen", "edit", "comment"):
        unknown("issue", verb)
    with change(ISSUES) as issues:
        found = next(other for other in issues if other["number"] == row["number"])
        if verb in ("close", "reopen"):
            found["state"] = "CLOSED" if verb == "close" else "OPEN"
        elif verb == "comment":
            found["comments"].append({"author": {"login": LOGIN}, "body": body(options), "createdAt": now()})
        else:
            found["title"] = options.get("--title", found["title"])
            found["body"] = body(options, found["body"])
        found["updatedAt"] = now()
    print(row["url"])


def unknown(*words):
    note(event="gh_unknown", words=words, session=caller())
    fail(f"this GitHub has no `gh {' '.join(words)}`")


def gh(arguments):
    try:
        parent = Path(os.readlink(f"/proc/{os.getppid()}/exe")).name.removesuffix(" (deleted)")
    except OSError:
        parent = ""
    words = {"pr": pr, "run": run, "issue": issue}
    if parent in SOURCE or not arguments or arguments[0] not in words:
        if parent not in SOURCE:
            note(event="gh", command=arguments[:4], session=caller())
        os.execv(ROOT / "bin/fixture-gh", [str(ROOT / "bin/fixture-gh"), *arguments])
    kind, *rest = arguments
    verb = rest[0] if rest else ""
    options, names = read(verb, rest[1:])
    note(event="gh", command=[kind, verb, *names[:1]], session=caller())
    if options.get("--repo", SLUG).removeprefix("https://github.com/").removeprefix("github.com/").lower() != SLUG:
        fail(f"GraphQL: Could not resolve to a Repository with the name '{options['--repo']}'. (repository)")
    words[kind](verb, options, names)


if __name__ == "__main__":
    command, *arguments = sys.argv[1:]
    if command == "gh":
        gh(arguments)
    elif command == "pushed":
        pushed()
    elif command == "check":
        check(int(arguments[0]))
    else:
        fail(__doc__)
