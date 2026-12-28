"""What GitHub's own workflow runs on main last said, for scripts/main-build-sentinel.

GitHub tests main after changes land, and tells nobody when that fails. `read`
asks for the newest finished runs, at most once an INTERVAL, and keeps in
`github-runs.json` below the sentinel's state what each of WORKFLOWS last said:

  number, attempt  the newest run that passed or failed
  passed           the newest commit it is known to have passed at
  lane_passed      the newest one a Rust lane passed at, where that is later
  opening, detail  what to say of the last failed run; `detail` is null once it passed
  lanes            the Rust lanes whose code that run, or one before it, found
                   failing and that have not passed since
  failed_at        the commit each of those lanes last failed at
  unbuilt          those whose tests did not compile there, unless they failed
                   before that: such a lane still has those to repair
  warned           the lanes that failed only for warnings and have not passed since
  found            each thing that failed, by what makes it the same in another
                   run, with what `remark` says of it
  recovery         what to say of the run that passed
  idle             the newest run of a daily workflow that no machine took

A cancelled run, or one GitHub replaced with a newer one, says nothing but what
failed in it before (`under_way`). Each run
is of the whole workflow, so one pass clears all that failed. Some workflows run
only for a push that touches what they cover: no other push has a run, and what
the last one said stands, also once GitHub's list no longer reaches it.

For some days from December 24, 2026, `Rust compile` started the Rust runs. Where
a lane didn't compile, one tested the others and failed that lane's job at once. It
adds to what the newest one of every lane said, and is judged after it, whichever
ends first. While no lane is known to fail its tests it leaves nothing to say, as
`Rust compile` tells of the one untested.

Beside them, `rust` keeps by commit how the Rust workflow's runs stand; see
`rust`. `going` has the runs on main that had yet to end, by their IDs, so that
one GitHub's list no longer reaches is still judged. `quiet` says when GitHub
has said nothing new for too long, from `answered`, when all of it was last read,
`error`, the first one since, and `judged`, the newest Rust run of every lane that ended.

A Rust run's lanes end up to half an hour apart, so `under_way` has, by ID, those
that go on, with what their failed jobs `said` so far. That stands beside what
WORKFLOWS last said until the run or a later one is judged, and clears nothing. One
that is cancelled is read once more, as a lane can fail just before that.

GitHub starts some workflows by itself each day, or leaves one out without a word.
`read` starts one that is an hour late. One that GitHub gave up on, as it had no
machine for it, says nothing of main either, and is started again an hour later.
`daily` has the last time each was due that its run `came` for, when starting one was
last `tried`, and the newest that was `idle`.

One request lists every workflow's runs, conditionally, so that an unchanged
answer costs no quota. Only a failed run is asked for its jobs and their logs,
and a Rust run that goes on for its jobs, as conditionally.
"""
import calendar
import collections
import contextlib
import json
import re
import subprocess
import sys
import time
from typing import NamedTuple

WORKFLOWS = {
    ".github/workflows/rust-compile.yml": "Rust compile",
    ".github/workflows/rust.yml": "Rust",
    ".github/workflows/script-contracts.yml": "Script contracts",
    ".github/workflows/script-contracts-daily.yml": "Daily script contracts",
    ".github/workflows/mobile.yml": "Mobile app",
    ".github/workflows/pages.yml": "Deploy website to GitHub Pages",
    ".github/workflows/macos.yml": "macOS behavior",
}
TITLES = {path: f"Main GitHub sentinel: {name} failed" for path, name in WORKFLOWS.items()}
QUIET_TITLE = "Main GitHub sentinel: no word on main"
RUST, COMPILES = ".github/workflows/rust.yml", ".github/workflows/rust-compile.yml"
MACOS = ".github/workflows/macos.yml"
SCRIPTS = ".github/workflows/script-contracts.yml"
# How the titles of runs by hand start that test only a part, and so are no daily run and never clear one.
PARTIAL = {MACOS: "macOS behavior [narrow:", ".github/workflows/script-contracts-daily.yml": "Script suites: "}
# What a job of theirs is called before its lane.
LANE_JOBS = {RUST: "Rust ", COMPILES: "Compile "}
# What starts the runs on main that count, where that isn't a push alone. The
# website's, the Mac's and every script suite's are of main as it then is: the
# website's also by hand or for a release, and the others each day or by hand.
# `Rust compile` started Rust's for some days from December 24, 2026, at the commit it had checked.
EVENTS = {RUST: ("push", "workflow_run"),
          ".github/workflows/pages.yml": ("push", "workflow_dispatch"),
          ".github/workflows/script-contracts-daily.yml": ("schedule", "workflow_dispatch"),
          ".github/workflows/macos.yml": ("schedule", "workflow_dispatch")}
# Those that GitHub is to start each day, and `read` where it hasn't.
DAILIES = [path for path, events in EVENTS.items() if "schedule" in events]
# As rust.yml titled a run that one started: the commit it checked, and whether only some lanes compile there.
RUN_TITLE = re.compile(r"Rust at ([0-9a-f]{40})(, where it compiles)?")
# The steps of its jobs that fail for the code, when no log says why.
CODE_STEPS = {"Build and lint", "Test", "Check and lint every target", "Check the executable as it ships"}
# The files a push may change without a Rust run, as both workflows have them.
RUST_IGNORES = ("docs/**.md", "website/**", "mobile/**")
# How many of its runs are remembered.
RUST_KEPT = 200
# What is kept of a run that goes on.
UNDER_WAY = ("id", "path", "run_number", "run_attempt", "head_sha", "html_url", "status")
FAILED = ("failure", "timed_out", "startup_failure")
# The least time between two readings, also after one that failed.
INTERVAL = 2 * 60
# How long to wait where GitHub limits requests without saying until when.
LIMITED = 10 * 60
# The longest wait a saved time is believed for, as a clock can be set back.
LONGEST_WAIT = 2 * 60 * 60
# How long nothing may be known of main before that is itself reported.
QUIET = 4 * 60 * 60
# When GitHub is to start a workflow each day, in UTC, as the workflow has it.
DAILY = re.compile(r'^ *- cron: "(\d+) (\d+) \* \* \*"$', re.MULTILINE)
DAY = 24 * 60 * 60
# How late GitHub may be with it, and how long to wait before trying again to start it.
LATE = 60 * 60
TIMEOUT = 60
COMMITS_SHOWN = 30
SUSPECTS_SHOWN = 5
# Of one failure's paths and tests, how many are looked up in main's history.
SEARCHES = 20
JOBS_SHOWN = 6
LINES_SHOWN = 25
LINE_CHARACTERS = 240
# Of one failed `node --test` test, whose error can hold a whole page.
ERROR_LINES = 12


class Refused(Exception):
    """GitHub did not answer, or with no more than `body`; ask again no sooner than `retry_at`."""

    def __init__(self, message, retry_at=0, body=""):
        super().__init__(message)
        self.retry_at = retry_at
        self.body = body


def ask(path, *options, limited=LIMITED, **more):
    """GitHub's answer to a request for PATH, a read unless OPTIONS say otherwise: its status, headers and body.
    One limited without saying until when is not repeated for the seconds LIMITED."""
    try:
        # A log has terminal escape sequences, which gh otherwise refuses.
        result = subprocess.run(["gh", "api", "--include", "--allow-escape-sequences", *options, path],
                                capture_output=True, timeout=TIMEOUT, **more)
    except subprocess.TimeoutExpired as error:
        raise Refused(f"{path} was not answered in {TIMEOUT} seconds") from error
    head, _, body = result.stdout.decode(errors="replace").replace("\r\n", "\n").partition("\n\n")
    first, *lines = head.split("\n")
    headers = {name.lower(): value.strip() for name, _, value in (line.partition(":") for line in lines)}
    status = re.match(r"HTTP/\S+ (\d+)", first)
    if not status:
        raise Refused(result.stderr.decode(errors="replace").strip() or f"gh api exited {result.returncode}")
    status = int(status[1])
    if status in (403, 429):
        raise Refused(f"{path}: HTTP {status}", limited_until(headers, body, limited), body)
    return status, headers, body


def unless_still(etag):
    """Options to `ask` for an answer only if it is no longer the one ETAG names."""
    return ["-H", f"If-None-Match: {etag}"] if etag else []


def limited_until(headers, body, limited):
    """When a refused request may be repeated, as GitHub's answer says."""
    now = time.time()
    if (after := headers.get("retry-after", "")).isdecimal():
        return now + int(after)
    if headers.get("x-ratelimit-remaining") == "0" and headers.get("x-ratelimit-reset", "").isdecimal():
        return int(headers["x-ratelimit-reset"])
    return now + limited if "rate limit" in body.lower() else 0


def fetch(path):
    status, _, body = ask(path)
    if status != 200:
        raise Refused(f"{path}: HTTP {status}")
    return json.loads(body)


def said(line):
    """A log's LINE without the time GitHub puts before it, or its colours."""
    line = re.sub(r"^\ufeff?\d{4}-\d\d-\d\dT[\d:.]+Z ?", "", line)
    return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", line)


def rust_verdict(log):
    """The verdict scripts/rust-ci printed in a job's LOG, or None without one."""
    for line in reversed(log.splitlines()):
        if (line := said(line)).startswith('{"sha": '):
            with contextlib.suppress(ValueError):
                return json.loads(line)
            return None
    return None


class Finding(NamedTuple):
    """One thing that failed."""
    says: str
    # What makes it the same in another run, or in another lane.
    same: str
    # What `git log` takes to list the commits that may have broken it.
    search: tuple = ()


def on_path(path):
    """The search for the commits that changed PATH."""
    return "--", path


def on_test(test):
    """The search for the commits that changed a line naming TEST, or () for a name no line would have whole."""
    name = test.rpartition("::")[2]
    return ("-G", f"(^|[^[:alnum:]_]){name}([^[:alnum:]_]|$)", "--") if re.fullmatch(r"\w+", name) else ()


def verdict_findings(verdict):
    """What failed by VERDICT, whose lane its code failed or let a test skip its purpose."""
    found, counted = [], collections.Counter()
    for entry in verdict["diagnostics"]:
        if entry["level"] == "error" or verdict["step"] in ("lint", "shipped"):
            said = f"{entry['level']}: {entry['message']}"
            # Its line moves with any edit above it, and a file can have the same error twice.
            counted[same := f"{entry['path']}: {said}"] += 1
            found.append(Finding(f"{entry['path']}:{entry['line']}: {said}", f"{same} ({counted[same]})", on_path(entry["path"])))
    found += [Finding(f"test {entry['test']}" + (f" in {entry['target']}" if entry["target"] else ""), f"test {entry['test']}", on_test(entry["test"]))
              for entry in verdict["failed_tests"]]
    named = {entry["target"] for entry in verdict["failed_tests"]}
    found += [Finding(f"harness {target}", f"harness {target}") for target in verdict["failed_targets"] if target not in named]
    return found + [Finding(f"test {entry['test']} skipped what it is for: {entry['says']}", f"skipped {entry['test']}", on_test(entry["test"]))
                    for entry in verdict["skipped_tests"]]


def verdict_lines(verdict):
    """What failed by VERDICT, or None if it can't be read."""
    try:
        # Absent from what an older commit's run printed.
        stopped = [line for entry in verdict.get("stopped", []) for line in (
            f"{entry['part']} {entry['says']}", *(f"  {test} had been running for over a minute" for test in entry["running"]))]
        if verdict["result"] == "none" and stopped:
            return ["not judged: its tests gave no answer", *stopped]
        if verdict["result"] == "none":
            return [f"not judged: it stopped in {verdict['step']}, for a reason outside the code"]
        found = [*(finding.says for finding in verdict_findings(verdict)), *stopped]
        return found or [f"failed in {verdict['step']}"]
    except (KeyError, TypeError):
        return None


FAILED_SUITE = re.compile(r"(.+): FAIL \(exit \d+\)$")
FAILED_TEST = re.compile(r"(FAIL|ERROR): \S")
# As `node --test` says it, with the error a line or a block below.
NODE_TEST = re.compile(r" *not ok \d+ - \S")
NODE_ERROR = re.compile(r"( *)  error: (?:(['\"])(.*)\2|\|-)$")
# What a file printed while it could not be loaded.
NODE_LOAD_ERROR = re.compile(r"# (\w*Error: .*)")
# As the compilers, Gradle and the source checks say it.
ERROR = re.compile(r"(e: |error(\[\w+\])?: |> Task .* FAILED$|.* > .* FAILED$|Execution failed for )")
STEP, STEP_FAILED = "##[group]Run ", "##[error]"
RUNNER_SHUTDOWN = "The runner has received a shutdown signal."


def node_lines(lines):
    """The failed tests in what `node --test` printed, each error once."""
    if not any(NODE_TEST.match(line) for line in lines):
        return []
    found, said_before = [], set()
    for index, line in enumerate(lines):
        if load := NODE_LOAD_ERROR.match(line):
            # Its lines up to the stack, whose # is escaped.
            message = [load[1]]
            for more in lines[index + 1:]:
                if not more.startswith("# ") or more.startswith(("#     at ", "# Node.js ", "# Subtest: ")):
                    break
                message.append(more[2:].replace("\\#", "#"))
        elif NODE_TEST.match(line):
            found.append(line)
            continue
        elif error := NODE_ERROR.match(line):
            message, margin = [error[3]] if error[2] else [], f"{error[1]}    "
            for more in lines[index + 1:] if not error[2] else []:
                if not more.startswith(margin):
                    break
                message.append(more.removeprefix(margin))
            if message == ["test failed"] or re.fullmatch(r"\d+ subtests? failed", message[0] if message else ""):
                continue
        else:
            continue
        if (key := tuple(message[1:] or message)) not in said_before:
            said_before.add(key)
            found += [f"  {part}" for part in message[:ERROR_LINES]]
    return found


def step_lines(lines):
    """What failed in a step that printed LINES."""
    found, tests = [], []
    for index, line in enumerate(lines):
        if line.startswith("##[group]"):
            tests = []
        elif FAILED_TEST.match(line):
            tests.append(line)
        elif suite := FAILED_SUITE.match(line):
            found += [line, *(f"  {test}" for test in tests)]
            tests = []
            # A suite whose tests passed says on the next line why it failed.
            if index + 1 < len(lines) and lines[index + 1].startswith(f"{suite[1]} reads "):
                found.append(f"  {lines[index + 1]}")
    return (found or tests or node_lines(lines) or [line for line in lines if ERROR.match(line) or FAILED_RUST_TEST.match(line)]
            or [line for line in lines if line.strip()][-LINES_SHOWN:])


def failure_lines(log):
    """The failed tests or errors in a job's LOG."""
    lines = [said(line) for line in log.splitlines()]
    verdict = rust_verdict(log)
    found = verdict_lines(verdict) if verdict else None
    if found is None and any(line.startswith(f"{STEP_FAILED}{RUNNER_SHUTDOWN}") for line in lines):
        found = ["not judged: the runner received a shutdown signal"]
    if found is None:
        found, start = [], 0
        for index, line in enumerate(lines):
            if line.startswith(STEP):
                start = index + 1
            elif line.startswith(STEP_FAILED):
                message = line.removeprefix(STEP_FAILED)
                found += [*step_lines(lines[start:index]),
                          *([] if message.startswith("Process completed with exit code") else [message])]
                start = index + 1
    if len(found) > LINES_SHOWN:
        found = [*found[:LINES_SHOWN], f"and {len(found) - LINES_SHOWN} more lines"]
    return [line[:LINE_CHARACTERS] for line in found]


PYTHON_TEST = re.compile(r" *(?:FAIL|ERROR): (\w+) \(")


def findings(verdict, lines):
    """What failed in a job by its VERDICT, or without one by the Python tests its failure's LINES name."""
    if not verdict:
        return [Finding(line.strip(), f"test {test[1]}", on_test(test[1])) for line in lines if (test := PYTHON_TEST.match(line))]
    with contextlib.suppress(KeyError, TypeError):
        if verdict["result"] != "none":
            return verdict_findings(verdict)
    return []


# As rustc and libtest say it in a whole log.
DIAGNOSTIC = re.compile(r"^(error|warning)(?:\[\w+\])?: .+\n\s*--> ([^:\n]+):\d+", re.MULTILINE)
FAILED_RUST_TEST = re.compile(r"^test (\S+) \.\.\. FAILED$", re.MULTILINE)


def log_searches(log, warned):
    """The searches for what failed in a Rust command's LOG, or for its warnings if they are what WARNED fails it for."""
    level = "warning" if warned else "error"
    return [*(on_path(path) for said, path in DIAGNOSTIC.findall(log) if said == level), *map(on_test, FAILED_RUST_TEST.findall(log))]


def jobs_of(repository, run):
    return f"repos/{repository}/actions/runs/{run['id']}/jobs?per_page=100"


def job_log(repository, job, logs):
    """The status of JOB's log, what failed by it, and its verdict, from LOGS where it was read before."""
    if not (read := logs.get(key := str(job["id"]))):
        status, _, log = ask(f"repos/{repository}/actions/jobs/{key}/logs")
        if status != 200:
            return status, [f"its log could not be read: HTTP {status}"], None
        read = {"lines": failure_lines(log), "verdict": rust_verdict(log)}
        # Printed last, so one that has it has all.
        if read["verdict"]:
            logs[key] = read
    return 200, read["lines"], read["verdict"]


def failed_jobs(repository, run, every, logs):
    """What failed among EVERY job of RUN: each job, the step it failed in, and what
    that said; how each Rust lane whose code failed did, as "failed", "unbuilt",
    "warned" or "untested", without those stopped by something else; and each finding, after the lane its job is for."""
    jobs = [job for job in every if job["conclusion"] in FAILED]
    prefix = LANE_JOBS.get(run["path"], "Rust ")
    if not jobs:
        return ["No job failed: GitHub could not start the run."], {}, []
    said_of, lanes, found = [], {}, []
    for job in jobs[:JOBS_SHOWN]:
        steps = [step["name"] for step in job.get("steps") or [] if step["conclusion"] in FAILED]
        said_of.append(f"{job['name']}: {'timed out' if job['conclusion'] == 'timed_out' else 'failed'}"
                       + (f" in {', '.join(steps)}" if steps else ""))
        status = verdict = lane = None
        how = "failed"
        try:
            status, lines, verdict = job_log(repository, job, logs)
            if status != 200 and run["status"] != "completed":
                # Worth asking again for as long as the run goes on.
                raise Refused(f"the log of {job['name']}: HTTP {status}")
            if (verdict and verdict.get("result") == "failed" and verdict.get("step") == "lint"
                    and not verdict.get("skipped_tests") and not verdict.get("stopped")):
                # The job fails in its test step, which reads as a failed test.
                how = "warned"
                said_of[-1] = f"{job['name']}: failed only for warnings" + ("; its tests passed" if run["path"] == RUST else "")
            elif verdict and verdict.get("step") == "compile":
                how, lane, lines = "untested", verdict.get("lane"), []
                said_of[-1] = f"{job['name']}: not tested, as it does not compile there"
        except Refused as error:
            if error.retry_at or run["status"] != "completed":
                raise
            lines = [f"its log could not be read: {error}"]
        # Passed, where a test skipped what it is for or changed the source.
        if verdict and verdict.get("result") in ("failed", "passed"):
            lane = verdict.get("lane")
            if verdict.get("step") == "build":
                how = "unbuilt"
        elif status != 200 and run["path"] in LANE_JOBS and CODE_STEPS & set(steps):
            lane = job["name"].removeprefix(prefix)
        said_of += [f"  {line}" for line in lines]
        found += [(job["name"].removeprefix(prefix), finding) for finding in findings(verdict, lines)]
        if lane:
            lanes.setdefault(lane, how)
    if len(jobs) > JOBS_SHOWN:
        said_of.append("Also failed: " + ", ".join(job["name"] for job in jobs[JOBS_SHOWN:]))
    return said_of, lanes, found


def bring(checkout, commit):
    """Fetches COMMIT where CHECKOUT is older than it."""
    if subprocess.run(["git", "-C", str(checkout), "cat-file", "-e", f"{commit}^{{commit}}"], capture_output=True).returncode:
        with contextlib.suppress(subprocess.TimeoutExpired):
            subprocess.run(["git", "-C", str(checkout), "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin", commit],
                           capture_output=True, timeout=TIMEOUT)


def found_by(checkout, passed, failed, search):
    """The commits of main after PASSED up to FAILED that SEARCH finds, newest first."""
    with contextlib.suppress(subprocess.TimeoutExpired):
        listed = subprocess.run(["git", "--literal-pathspecs", "-C", str(checkout), "log", "--first-parent", "--no-patch", "--diff-merges=first-parent",
                                 "--format=%h %s", f"{passed}..{failed}", *search], capture_output=True, text=True, errors="replace", timeout=TIMEOUT)
        # A path outside the repository, such as a dependency's, is an error.
        return [] if listed.returncode else listed.stdout.splitlines()
    return []


def suspects(checkout, failed, searches):
    """A heading and a line for each commit most likely to have broken main at FAILED: SEARCHES
    has, for each thing that failed, the last commit it passed at and its search.
    One that accounts for more of them comes first."""
    counted = collections.Counter()
    for passed, search in [entry for entry in dict.fromkeys(searches) if all(entry)][:SEARCHES]:
        counted.update(found_by(checkout, passed, failed, search))
    more = [f"  and {len(counted) - SUSPECTS_SHOWN} more"] if len(counted) > SUSPECTS_SHOWN else []
    commits = [f"  {commit[:LINE_CHARACTERS]}" for commit, _ in counted.most_common(SUSPECTS_SHOWN)]
    # scripts/gh-test-sentinel reads these: reverting one repairs the issue.
    return ["Likely (changed a file or test named below):", *commits, *more] if commits else []


def returned(checkout, seen_at, entry):
    """Whether what ENTRY says failed had been seen failing at SEEN_AT, and its lane passed on a later commit since."""
    if not entry["passed"] or seen_at in (entry["sha"], entry["passed"]):
        return False
    return not subprocess.run(["git", "-C", str(checkout), "merge-base", "--is-ancestor", seen_at, entry["passed"]],
                              capture_output=True).returncode


def listed(entries):
    """What each of ENTRIES says failed, a line for each."""
    more = [f"and {len(entries) - LINES_SHOWN} more"] if len(entries) > LINES_SHOWN else []
    return [*(entry["says"][:LINE_CHARACTERS] for entry in entries[:LINES_SHOWN]), *more]


def remark(checkout, found):
    """What to say of the things FOUND failing that an issue on them didn't have."""
    said = []
    for run in dict.fromkeys(entry["run"] for entry in found.values()):
        entries = [entry for entry in found.values() if entry["run"] == run]
        likely = suspects(checkout, entries[0]["sha"], [(entry["passed"], tuple(entry["search"])) for entry in entries])
        text = "\n".join([*likely, *([""] if likely else []), *listed(entries)]).replace("```", "'''")
        said.append(f"New in GitHub's {run}:\n\n```text\n{text}\n```")
    return "\n\n".join(said)


def commits_since(checkout, passed, failed):
    """The commits of main after PASSED up to FAILED, newest first."""
    if not passed:
        return ["No earlier run is known to have passed."]
    listed = subprocess.run(["git", "-C", str(checkout), "log", "--first-parent", "--format=%h %s",
                             f"{passed}..{failed}", "--"], capture_output=True, text=True, errors="replace")
    if listed.returncode:
        return [f"The commits since {passed[:12]}, which passed, could not be listed."]
    commits = listed.stdout.splitlines()
    more = [f"and {len(commits) - COMMITS_SHOWN} more"] if len(commits) > COMMITS_SHOWN else []
    return [f"Commits since {passed[:12]}, which passed:",
            *(f"  {commit[:LINE_CHARACTERS]}" for commit in commits[:COMMITS_SHOWN]), *more]


def link_to(run):
    return f"[{WORKFLOWS[run['path']]} run {run['run_number']}]({run['html_url']})"


def failure(checkout, repository, run, jobs, before, logs):
    """What to say of RUN, of whose JOBS some failed, with LOGS read before, after what
    BEFORE says of its workflow. The lanes failing there stay until their job passes."""
    sha, passed, going = run["head_sha"], before.get("passed"), run["status"] != "completed"
    compare = f" [Changes since it last passed](https://github.com/{repository}/compare/{passed}...{sha})." if passed else ""
    said_of, lanes, found = failed_jobs(repository, run, jobs, logs)
    prefix = LANE_JOBS.get(run["path"])
    green = {job["name"].removeprefix(prefix) for job in jobs if prefix and job["conclusion"] == "success"}
    failed = [lane for lane, how in lanes.items() if how not in ("warned", "untested")]
    now = {"lanes": failed, "failed_at": dict.fromkeys(failed, sha),
           **{name: [lane for lane, how in lanes.items() if how == name] for name in ("unbuilt", "warned")}}
    lane_passed = before.get("lane_passed") or {}
    bring(checkout, sha)
    named = {finding.same: {"says": finding.says, "search": [*finding.search], "passed": lane_passed.get(lane, passed),
                            "lane": lane, "sha": sha, "run": f"{link_to(run)} at `{sha}`"}
                           | ({"unbuilt": True} if lanes.get(lane) == "unbuilt" else {}) for lane, finding in found}
    untested = [lane for lane, how in lanes.items() if how == "untested"]
    stands = lanes_after(before, now, green.union(now["warned"]))
    unjudged = {*untested, *(lane for lane in now["unbuilt"] if lane not in stands["unbuilt"])}
    stay = {same: entry for same, entry in (before.get("found") or {}).items()
            if entry.get("lane") in unjudged and not entry.get("unbuilt")}
    if stay:
        said_of += ["", "Failed before in a lane not tested since:", *(f"  {line}" for line in listed([*stay.values()]))]
    likely = suspects(checkout, sha, [(lane_passed.get(lane, passed), finding.search) for lane, finding in found])
    # What failed can be long, and an issue keeps only the start.
    detail = [f"Run {run['run_number']}, attempt {run['run_attempt']}, at {sha}" + (", not finished" if going else ""), "",
              *likely, *([""] if likely else []), *commits_since(checkout, passed, sha), "", *said_of]
    entry = {"sha": sha, "detail": "\n".join(detail), **stands, "found": stay | named, "lane_passed": lane_passed | dict.fromkeys(sorted(green), sha),
             "opening": f"GitHub's {link_to(run)} of main failed at `{sha}`.{' It has not finished, so more may fail.' if going else ''}"
                        f"{compare} This closes once a later run passes."}
    # Why a lane does not compile is the other workflow's to say.
    if untested and len(untested) == sum(job["conclusion"] in FAILED for job in jobs) and not (stands["lanes"] or stands["warned"]):
        entry |= {"detail": None, "recovery": f"GitHub's {link_to(run)} passed at `{sha}` in the lanes that compile there."}
    return entry


def untaken(jobs):
    """Whether GitHub found no machine for one of a run's JOBS, which it then cancels, and none failed."""
    return (any(job["conclusion"] == "cancelled" and not job.get("steps") for job in jobs)
            and not any(job["conclusion"] in FAILED for job in jobs))


def judge(checkout, repository, run, before, logs):
    """What to keep of RUN, the newest that passed or failed, after what BEFORE says of its workflow."""
    entry = {"number": run["run_number"], "attempt": run["run_attempt"], "passed": before.get("passed")}
    if run["conclusion"] == "success":
        return entry | {"passed": run["head_sha"], "detail": None,
                        "recovery": f"GitHub's {link_to(run)} passed at `{run['head_sha']}`."}
    jobs = fetch(jobs_of(repository, run))["jobs"]
    if run["path"] in DAILIES and untaken(jobs):
        return {"detail": None, "recovery": ""} | before | entry | {"idle": run["run_number"]}
    return entry | failure(checkout, repository, run, jobs, before, logs)


def tested(run):
    """RUN with the commit it tests, and whether it may leave lanes out: a pass tested them
    all, as where one failed only for warnings. GitHub lists a Rust run that `Rust compile`
    started at main's newest commit, and its title has the one that was checked.
    One that a push starts has it as its own."""
    if run["path"] == RUST and run["event"] == "workflow_run" and (at := RUN_TITLE.fullmatch(run["display_title"])):
        return run | {"head_sha": at[1], "partly": bool(at[2]) and run["conclusion"] != "success"}
    return run


def on_main(repository, runs, path):
    """The RUNS of main's own workflow at PATH: a branch can hold any version of one."""
    return [run for run in runs if run["path"] == path and run["event"] in EVENTS.get(path, ("push",)) and run["head_branch"] == "main"
            and (run.get("head_repository") or {}).get("full_name") == repository
            and not (run.get("display_title") or "").startswith(PARTIAL.get(path, ()))]


def note_rust(repository, runs, noted):
    """NOTED, the Rust runs by commit, brought up to date with RUNS."""
    for run in on_main(repository, runs, RUST):
        # Known not to compile, so nothing else is to be built or tested there.
        if run.get("partly"):
            continue
        # A queued run may yet be replaced by a newer one, and a cancelled one
        # says nothing.
        result = ("running" if run["status"] == "in_progress" else
                  {"success": "success", **dict.fromkeys(FAILED, "failure")}.get(run["conclusion"]))
        # A commit has another run once `Rust compile` ran again there.
        number = noted.get(run["head_sha"], {}).get("number", 0)
        if result and run["run_number"] >= number:
            noted[run["head_sha"]] = {"number": run["run_number"], "result": result}
        elif run["status"] == "completed" and run["run_number"] == number:
            noted.pop(run["head_sha"], None)
    return dict(sorted(noted.items(), key=lambda item: item[1]["number"])[-RUST_KEPT:])


def rust(directory):
    """How the Rust workflow's runs on main stood when last read, by commit:
    {"number": N, "result": "running", "success" or "failure"}."""
    noted = load(directory / "github-runs.json").get("rust")
    return noted if isinstance(noted, dict) else {}


def ended_since(repository, runs, going):
    """The runs of GOING that ended after they left GitHub's list, RUNS."""
    listed, found = {run["id"] for run in runs}, []
    for number in [number for number in going if number not in listed]:
        try:
            status, _, body = ask(f"repos/{repository}/actions/runs/{number}")
        except Refused as error:
            if error.retry_at:
                raise
            continue
        if status == 404:
            going.remove(number)
        elif status == 200 and (run := json.loads(body))["status"] == "completed":
            found.append(tested(run))
    return found


def later(run, said):
    """Whether RUN came after the one that what is SAID of its workflow is from.
    A run that goes again has not ended until it does, which makes an older one
    the newest that has."""
    return (run["run_number"], run["run_attempt"]) > (said.get("number", 0), said.get("attempt", 0))


def due(repository, runs, path, said):
    """Those of the RUNS of main's workflow at PATH to judge after what is SAID of it, oldest first,
    and those that have to wait. The newest that passed or failed says it all, unless it tested only
    the lanes that compile. Then it takes each such run since the newest that tested every lane, and
    one waits for any before it that is yet to say how the others do. It takes each daily one too,
    as there may have been no machine for the newest."""
    found, waiting, behind = [], [], False
    for run in sorted(on_main(repository, runs, path), key=lambda run: run["run_number"]):
        if run["status"] != "completed":
            behind = behind or not run.get("partly")
        elif run["conclusion"] in ("success", *FAILED):
            if not run.get("partly"):
                found, waiting, behind = found if path in DAILIES else [], [], False
            (waiting if behind else found).append(run)
    return [run for run in found if later(run, said)], waiting


def unread(repository, runs, known):
    """The IDs of RUNS that KNOWN should come from and doesn't yet, as GitHub did not answer
    for them or an earlier one goes on."""
    return {run["id"] for path in WORKFLOWS for judged in due(repository, runs, path, known.get(path, {})) for run in judged}


def last_failures(said):
    """The lanes failing by what is SAID, each with the commit it last failed at,
    or None where that was not kept yet."""
    return {lane: said.get("failed_at", {}).get(lane) for lane in said.get("lanes", [])}


def lanes_after(before, now, cleared=()):
    """The lanes failing by what NOW says, and by what BEFORE said except of those CLEARED since.
    One whose tests failed before, and now don't compile, still has those to repair."""
    stood = {lane: at for lane, at in last_failures(before).items() if lane not in cleared}
    untold = {lane for lane in now.get("unbuilt", []) if lane in stood and lane not in before.get("unbuilt", [])}
    failed_at = stood | {lane: at for lane, at in last_failures(now).items() if lane not in untold}
    warned = [lane for lane in before.get("warned", []) if lane not in cleared] + now.get("warned", [])
    return {"lanes": list(failed_at), "failed_at": failed_at,
            "unbuilt": [lane for lane in failed_at if lane not in untold
                        and lane in (now if lane in now["lanes"] else before).get("unbuilt", [])],
            "warned": [lane for lane in dict.fromkeys(warned) if lane not in failed_at]}


def read_so_far(noted, run):
    """The logs of RUN's jobs that NOTED has, from this attempt at it."""
    entry = noted.get(str(run["id"]), {})
    return entry.get("logs", {}) if entry.get("run", {}).get("run_attempt") == run["run_attempt"] else {}


def update(checkout, repository, runs, known, noted, keep):
    """Brings KNOWN up to date with RUNS, of which NOTED has the logs read while they
    went on, calling KEEP after each change. A
    workflow GitHub does not answer for leaves the others their turn."""
    refused = None
    for path in WORKFLOWS:
        for newest in due(repository, runs, path, known.get(path) or {})[0]:
            before = known.get(path) or {}
            passes = [run for run in on_main(repository, runs, path) if run["conclusion"] == "success"
                      and before.get("number", 0) < run["run_number"] < newest["run_number"]]
            # One that passed since cleared what failed before it.
            stood = {"passed": max(passes, key=lambda run: run["run_number"])["head_sha"]} if passes else before
            # A pass keeps the failure's opening, for a report that has yet to be made.
            try:
                found = judge(checkout, repository, newest, stood, read_so_far(noted, newest))
            except Refused as error:
                if error.retry_at:
                    raise
                refused = refused or error
                break
            known[path] = {"opening": before.get("opening", "")} | found
            keep()
    if refused:
        raise refused


def note_under_way(repository, runs, known, noted):
    """NOTED, the Rust runs that go on by ID, brought up to date with RUNS. One that
    ended without being judged, as when cancelled, is read once more, for a lane that
    failed just before, and keeps what it said until a later one is."""
    for run in [run for path in LANE_JOBS for run in on_main(repository, runs, path)]:
        before = noted.get(key := str(run["id"]), {})
        if run["status"] == "in_progress" and before.get("run", {}).get("run_attempt") != run["run_attempt"]:
            noted[key] = {"run": {name: run[name] for name in UNDER_WAY}} | ({"said": before["said"]} if "said" in before else {})
        elif run["status"] == "completed" and before:
            before["run"]["status"] = "completed"
            before.setdefault("ended", False)
    return {key: entry for key, entry in noted.items()
            if later(entry["run"], known.get(entry["run"]["path"], {})) and ("said" in entry or not entry.get("ended"))}


def read_under_way(checkout, repository, known, noted, keep):
    """Has each run of NOTED that goes on, or ended since, say what has failed in it so far,
    calling KEEP after each change. A run nobody answers for is asked again next time."""
    for entry in noted.values():
        if entry.get("ended"):
            continue
        run, before = entry["run"], known.get(entry["run"]["path"], {})
        # An earlier run may have ended meanwhile, and what passed there leaves fewer commits to name.
        since = {name: before.get(name) for name in ("passed", "lane_passed")}
        still = entry.get("since") == since
        try:
            status, headers, body = ask(jobs_of(repository, run), *unless_still(entry.get("etag") if still else None))
            if status == 304 and "ended" in entry:
                entry["ended"] = True
            if status != 200:
                continue
            jobs = json.loads(body).get("jobs", [])
            failed = sorted(job["id"] for job in jobs if job["conclusion"] in FAILED)
            if failed and not (still and failed == entry.get("failed")):
                said = failure(checkout, repository, run, jobs, since, entry.setdefault("logs", {}))
                if said["detail"]:
                    entry["said"] = said
        except Refused as error:
            keep()
            if error.retry_at:
                raise
            continue
        entry.update(etag=headers.get("etag"), failed=failed, since=since, **({"ended": True} if "ended" in entry else {}))
        keep()


def standing(known, noted):
    """What is KNOWN of each workflow, with what the runs of NOTED said since."""
    stands = dict(known)
    for entry in sorted(noted.values(), key=lambda entry: entry["run"]["run_number"]):
        path = entry["run"]["path"]
        if "said" not in entry or not later(entry["run"], known.get(path, {})):
            continue
        before, said = stands.get(path, {}), entry["said"]
        fails = bool(before.get("detail"))
        # Not known of what an earlier sentinel wrote.
        parts = [before.get("found") if fails else {}, said.get("found")]
        stands[path] = before | said | {**lanes_after(before if fails else {}, said),
                                        "found": None if None in parts else parts[0] | parts[1],
                                        "detail": said["detail"] + (f"\n\n{before['detail']}" if fails else "")}
    return stands


def created_since(repository, runs, path, moment, idle):
    """Whether one of RUNS is of main's own workflow at PATH, from MOMENT or later, and newer than its run IDLE."""
    return any(run["run_number"] > idle and calendar.timegm(time.strptime(run["created_at"], "%Y-%m-%dT%H:%M:%SZ")) >= moment
               for run in on_main(repository, runs, path))


def start_missed(checkout, repository, runs, known, daily, keep):
    """Starts each of main's daily workflows that GitHub hasn't LATE after its time, or whose run no
    machine took, calling KEEP before it asks for anything. DAILY is what is known of their runs,
    beside what KNOWN says of each workflow, and RUNS main's newest ones."""
    now = int(time.time())
    for path in DAILIES:
        workflow = subprocess.run(["git", "-C", str(checkout), "show", f"origin/main:{path}"],
                                  capture_output=True, text=True, errors="replace").stdout
        if not (at := DAILY.search(workflow)):
            continue
        # The last time it was due, unless that is less than LATE ago.
        due_at = now - LATE - (now - LATE - (int(at[2]) * 60 + int(at[1])) * 60) % DAY
        said = daily.setdefault(path, {})
        if (idle := known.get(path, {}).get("idle", 0)) > said.get("idle", 0):
            # Another right away would find no machine either.
            said.update(came=None, idle=idle, tried=now)
        # Not one due earlier or later: a clock that was ahead may have saved a time that has yet to come.
        if said.get("came") == due_at:
            continue
        if not created_since(repository, runs, path, due_at, said.get("idle", 0)):
            if now < said.get("tried", 0) + LATE <= now + LONGEST_WAIT:
                continue
            said["tried"] = now
            keep()
            workflow = f"repos/{repository}/actions/workflows/{path.rpartition('/')[2]}"
            try:
                # Its last run may have left the list of main's newest.
                if not created_since(repository, fetch(f"{workflow}/runs?branch=main&per_page=20")["workflow_runs"], path, due_at, said.get("idle", 0)):
                    status, _, body = ask(f"{workflow}/dispatches", "--method", "POST", "-f", "ref=main")
                    if status != 204:
                        raise Refused(f"HTTP {status} {body[:LINE_CHARACTERS]}")
                    print(f"main-build-sentinel: {WORKFLOWS[path]} started, as GitHub had not", file=sys.stderr, flush=True)
            except Refused as error:
                if error.retry_at:
                    raise
                print(f"main-build-sentinel: {WORKFLOWS[path]} could not be started: {error}", file=sys.stderr, flush=True)
                continue
        said["came"] = due_at


def quiet(checkout, directory):
    """What has gone unsaid of main for QUIET, or None: GitHub did not answer, or
    no Rust run has ended since main went on."""
    state, now = load(directory / "github-runs.json"), time.time()

    def at(moment):
        return time.strftime("%Y-%m-%d %H:%M UTC", time.gmtime(moment))

    if (answered := state.get("answered")) and now - answered > QUIET:
        return f"GitHub's runs on main could not all be read since {at(answered)}: {state.get('error', 'the journal says why')}"
    if not (last := state.get("judged", {}).get("sha")):
        return None
    listed = subprocess.run(["git", "-C", str(checkout), "log", "--first-parent", "--reverse", "--format=%ct %h %s",
                             f"{last}..origin/main", "--", ".", *(f":(exclude){path.replace('**', '*')}" for path in RUST_IGNORES)],
                            capture_output=True, text=True, errors="replace")
    if listed.returncode or not listed.stdout:
        return None
    landed, commit = listed.stdout.splitlines()[0].split(" ", 1)
    if now - int(landed) <= QUIET:
        return None
    return (f"No Rust run of main has tested every lane since the one at {last[:12]}, so nothing says that the CLI, editor, UI and "
            f"host lanes pass from this commit on, which landed {at(int(landed))}:\n  {commit[:LINE_CHARACTERS]}")


def load(path):
    try:
        state = json.loads(path.read_text())
    except (FileNotFoundError, ValueError):
        return {}
    return state if isinstance(state, dict) else {}


def read(checkout, directory, repository, not_before=0):
    """What each of REPOSITORY's WORKFLOWS last said, by its path, asking GitHub
    again when that is due and NOT_BEFORE has passed. CHECKOUT has main's commits."""
    path = directory / "github-runs.json"
    state = load(path)
    if state.get("repository") != repository:
        state = {"repository": repository}
    known, now = state.setdefault("workflows", {}), time.time()
    under_way = state.setdefault("under_way", {})

    def keep():
        temporary = path.with_suffix(".new")
        temporary.write_text(json.dumps(state, indent=2) + "\n")
        temporary.replace(path)

    if now < not_before or now < state.get("again", 0) <= now + LONGEST_WAIT:
        return standing(known, under_way)
    # Saved first, so that it also bounds restarts.
    state["again"] = now + INTERVAL
    keep()
    runs = []
    try:
        status, headers, body = ask(f"repos/{repository}/actions/runs?branch=main&per_page=100",
                                    *unless_still(state.get("etag")))
        if status == 200:
            listed, going = [tested(run) for run in json.loads(body)["workflow_runs"]], state.setdefault("going", [])
            runs = listed + ended_since(repository, listed, going)
            going += [run["id"] for workflow in WORKFLOWS for run in on_main(repository, runs, workflow)
                      if run["status"] != "completed" and run["id"] not in going]
            state["rust"] = note_rust(repository, runs, rust(directory))
            # Kept apart, since a run that goes again has not ended there.
            state["judged"] = max([state.get("judged", {"number": 0}), *(
                {"number": run["number"], "sha": sha} for sha, run in state["rust"].items() if run["result"] != "running")],
                key=lambda run: run["number"])
            keep()
            try:
                update(checkout, repository, runs, known, under_way, keep)
            finally:
                # What could not be read is asked for again.
                done = {run["id"] for run in runs if run["status"] == "completed"} - unread(repository, runs, known)
                state["going"] = [number for number in going if number not in done]
                state["under_way"] = under_way = note_under_way(repository, runs, known, under_way)
                keep()
            # Only now, so that what a failure here left unread is listed again;
            # and not while a run that has left the list goes on, which ends
            # without a change to it.
            state["etag"] = headers.get("etag") if {run["id"] for run in listed}.issuperset(state["going"]) else None
        elif status != 304:
            raise Refused(f"the list of runs: HTTP {status}")
        state["answered"] = now
        state.pop("error", None)
        keep()
        read_under_way(checkout, repository, known, under_way, keep)
        start_missed(checkout, repository, runs, known, state.setdefault("daily", {}), keep)
        keep()
    except Refused as error:
        state["again"] = max(state["again"], error.retry_at)
        state.setdefault("error", str(error))
        state.setdefault("answered", now)
        keep()
        print(f"main-build-sentinel: GitHub's runs on main could not be read: {error}", file=sys.stderr, flush=True)
    return standing(known, under_way)
