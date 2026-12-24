"""What GitHub's own workflow runs on main last said, for scripts/main-build-sentinel.

GitHub tests main after changes land, and tells nobody when that fails. `read`
asks for the newest finished runs, at most once an INTERVAL, and keeps in
`github-runs.json` below the sentinel's state what each of WORKFLOWS last said:

  number, attempt  the newest run that passed or failed
  passed           the newest commit it is known to have passed at
  opening, detail  what to say of the last failed run; `detail` is null once it passed
  lanes            the Rust lanes whose code that run, or one before it, found
                   failing and that have not passed since
  recovery         what to say of the run that passed

A cancelled run, or one GitHub replaced with a newer one, says nothing. Each run
is of the whole workflow, so one pass clears all that failed. Some workflows run
only for a push that touches what they cover: no other push has a run, and what
the last one said stands, also once GitHub's list no longer reaches it.

Beside them, `rust` keeps by commit how the Rust workflow's runs stand; see
`rust`. A run that is still testing already says in `built` whether its commit
compiled, and `compiled` is the newest commit known to. `going` has the runs on main that had yet to end, by their IDs, so that
one GitHub's list no longer reaches is still judged. `quiet` says when GitHub
has said nothing new for too long, from `answered`, when all of it was last read,
`error`, the first one since, and `judged`, the newest Rust run that ended.

One request lists every workflow's runs, conditionally, so that an unchanged
answer costs no quota. Only a failed run is asked for its jobs and their logs,
and a Rust run for its jobs until each has compiled.
"""
import contextlib
import json
import re
import subprocess
import sys
import time

WORKFLOWS = {
    ".github/workflows/rust.yml": "Rust",
    ".github/workflows/script-contracts.yml": "Script contracts",
    ".github/workflows/script-contracts-more.yml": "Script contracts, more",
    ".github/workflows/mobile.yml": "Mobile app",
    ".github/workflows/pages.yml": "Deploy website to GitHub Pages",
}
TITLES = {path: f"Main GitHub sentinel: {name} failed" for path, name in WORKFLOWS.items()}
QUIET_TITLE = "Main GitHub sentinel: no word on main"
RUST = ".github/workflows/rust.yml"
# Whose runs on main count when started by hand or by a release as well as by a
# push: each builds and deploys main as it then is.
DISPATCHED = {".github/workflows/pages.yml"}
# The steps of its jobs that fail for the code, when no log says why.
BUILD_STEP = "Build and lint"
CODE_STEPS = {BUILD_STEP, "Test", "Check the executable as it ships"}
# The files a push may change without a Rust run, as its workflow has them.
RUST_IGNORES = ("docs/**.md", "website/**", "mobile/**")
# How many of its runs are remembered.
RUST_KEPT = 200
FAILED = ("failure", "timed_out", "startup_failure")
# The least time between two readings, also after one that failed.
INTERVAL = 5 * 60
# How long to wait where GitHub limits requests without saying until when.
LIMITED = 10 * 60
# The longest wait a saved time is believed for, as a clock can be set back.
LONGEST_WAIT = 2 * 60 * 60
# How long nothing may be known of main before that is itself reported.
QUIET = 4 * 60 * 60
TIMEOUT = 60
COMMITS_SHOWN = 30
JOBS_SHOWN = 6
LINES_SHOWN = 25
LINE_CHARACTERS = 240
# Of one failed `node --test` test, whose error can hold a whole page.
ERROR_LINES = 12


class Refused(Exception):
    """GitHub did not answer; ask again no sooner than `retry_at`."""

    def __init__(self, message, retry_at=0):
        super().__init__(message)
        self.retry_at = retry_at


def ask(path, *options):
    """GitHub's answer to a read of PATH: its status, headers and body."""
    try:
        # A log has terminal escape sequences, which gh otherwise refuses.
        result = subprocess.run(["gh", "api", "--include", "--allow-escape-sequences", *options, path],
                                capture_output=True, timeout=TIMEOUT)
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
        raise Refused(f"{path}: HTTP {status}", limited_until(headers, body))
    return status, headers, body


def limited_until(headers, body):
    """When a refused request may be repeated, as GitHub's answer says."""
    now = time.time()
    if (after := headers.get("retry-after", "")).isdecimal():
        return now + int(after)
    if headers.get("x-ratelimit-remaining") == "0" and headers.get("x-ratelimit-reset", "").isdecimal():
        return int(headers["x-ratelimit-reset"])
    return now + LIMITED if "rate limit" in body.lower() else 0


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
        found = [f"{entry['path']}:{entry['line']}: {entry['level']}: {entry['message']}"
                 for entry in verdict["diagnostics"] if entry["level"] == "error" or verdict["step"] in ("lint", "shipped")]
        found += [f"test {entry['test']}" + (f" in {entry['target']}" if entry["target"] else "")
                  for entry in verdict["failed_tests"]]
        named = {entry["target"] for entry in verdict["failed_tests"]}
        found += [f"harness {target}" for target in verdict["failed_targets"] if target not in named]
        found += [f"test {entry['test']} skipped what it is for: {entry['says']}" for entry in verdict["skipped_tests"]]
        found += stopped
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
    return (found or tests or node_lines(lines) or [line for line in lines if ERROR.match(line)]
            or [line for line in lines if line.strip()][-LINES_SHOWN:])


def failure_lines(log):
    """The failed tests or errors in a job's LOG."""
    lines = [said(line) for line in log.splitlines()]
    verdict = rust_verdict(log)
    found = verdict_lines(verdict) if verdict else None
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


def failed_jobs(repository, run, red):
    """What failed in RUN: each job, the step it failed in, and what that said;
    and the Rust lanes whose code failed, not those stopped by something else.
    A lane of RED, which failed before, stays among them until it passes."""
    every = fetch(f"repos/{repository}/actions/runs/{run['id']}/jobs?per_page=100")["jobs"]
    jobs = [job for job in every if job["conclusion"] in FAILED]
    passed = {job["name"] for job in every if job["conclusion"] == "success"}
    lanes = [lane for lane in red if f"Rust {lane}" not in passed]
    if not jobs:
        return ["No job failed: GitHub could not start the run."], lanes
    said_of = []
    for job in jobs[:JOBS_SHOWN]:
        steps = [step["name"] for step in job.get("steps") or [] if step["conclusion"] in FAILED]
        said_of.append(f"{job['name']}: {'timed out' if job['conclusion'] == 'timed_out' else 'failed'}"
                       + (f" in {', '.join(steps)}" if steps else ""))
        status = verdict = lane = None
        try:
            status, _, log = ask(f"repos/{repository}/actions/jobs/{job['id']}/logs")
            lines = failure_lines(log) if status == 200 else [f"its log could not be read: HTTP {status}"]
            verdict = rust_verdict(log) if status == 200 else None
            if (verdict and verdict.get("result") == "failed" and verdict.get("step") == "lint"
                    and not verdict.get("skipped_tests") and not verdict.get("stopped")):
                # The job fails in its test step, which reads as a failed test.
                said_of[-1] = f"{job['name']}: failed only for warnings; its tests passed"
        except Refused as error:
            if error.retry_at:
                raise
            lines = [f"its log could not be read: {error}"]
        # Passed, where a test skipped what it is for or changed the source.
        if verdict and verdict.get("result") in ("failed", "passed"):
            lane = verdict.get("lane")
        elif status != 200 and run["path"] == RUST and CODE_STEPS & set(steps):
            lane = job["name"].removeprefix("Rust ")
        said_of += [f"  {line}" for line in lines]
        if lane and lane not in lanes:
            lanes.append(lane)
    if len(jobs) > JOBS_SHOWN:
        said_of.append("Also failed: " + ", ".join(job["name"] for job in jobs[JOBS_SHOWN:]))
    return said_of, lanes


def commits_since(checkout, passed, failed):
    """The commits of main after PASSED up to FAILED, newest first."""
    if not passed:
        return ["No earlier run is known to have passed."]
    # The checkout may be older than the run.
    if subprocess.run(["git", "-C", str(checkout), "cat-file", "-e", f"{failed}^{{commit}}"], capture_output=True).returncode:
        with contextlib.suppress(subprocess.TimeoutExpired):
            subprocess.run(["git", "-C", str(checkout), "fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "origin", failed],
                           capture_output=True, timeout=TIMEOUT)
    listed = subprocess.run(["git", "-C", str(checkout), "log", "--first-parent", "--format=%h %s",
                             f"{passed}..{failed}", "--"], capture_output=True, text=True, errors="replace")
    if listed.returncode:
        return [f"The commits since {passed[:12]}, which passed, could not be listed."]
    commits = listed.stdout.splitlines()
    more = [f"and {len(commits) - COMMITS_SHOWN} more"] if len(commits) > COMMITS_SHOWN else []
    return [f"Commits since {passed[:12]}, which passed:",
            *(f"  {commit[:LINE_CHARACTERS]}" for commit in commits[:COMMITS_SHOWN]), *more]


def judge(checkout, repository, name, run, passed, red):
    """What to keep of RUN, the newest that passed or failed, where PASSED is
    the last commit known to have passed and RED the lanes failing since."""
    sha, url = run["head_sha"], run["html_url"]
    entry = {"number": run["run_number"], "attempt": run["run_attempt"], "passed": passed}
    link = f"[{name} run {run['run_number']}]({url})"
    if run["conclusion"] == "success":
        return entry | {"passed": sha, "detail": None,
                        "recovery": f"GitHub's {link} passed at `{sha}`."}
    compare = f" [Changes since it last passed](https://github.com/{repository}/compare/{passed}...{sha})." if passed else ""
    failed, lanes = failed_jobs(repository, run, red)
    # What failed can be long, and an issue keeps only the start.
    detail = [f"Run {run['run_number']}, attempt {run['run_attempt']}, at {sha}", "", *commits_since(checkout, passed, sha), "", *failed]
    return entry | {"opening": f"GitHub's {link} of main failed at `{sha}`.{compare} This closes once a later run passes.",
                    "detail": "\n".join(detail), "lanes": lanes}


def on_main(repository, runs, path):
    """The RUNS of main's own workflow at PATH: a branch can hold any version of one."""
    events = ("push", "workflow_dispatch") if path in DISPATCHED else ("push",)
    return [run for run in runs if run["path"] == path and run["event"] in events and run["head_branch"] == "main"
            and (run.get("head_repository") or {}).get("full_name") == repository]


def note_rust(repository, runs, noted):
    """NOTED, the Rust runs by commit, brought up to date with RUNS."""
    for run in on_main(repository, runs, RUST):
        # A queued run may yet be replaced by a newer one, and a cancelled one
        # says nothing.
        result = ("running" if run["status"] == "in_progress" else
                  {"success": "success", **dict.fromkeys(FAILED, "failure")}.get(run["conclusion"]))
        if result:
            before = noted.get(run["head_sha"], {})
            noted[run["head_sha"]] = {"number": run["run_number"], "result": result, "id": run["id"], "attempt": run["run_attempt"]}
            if "built" in before and (before["number"], before.get("attempt")) == (run["run_number"], run["run_attempt"]):
                noted[run["head_sha"]]["built"] = before["built"]
        elif run["status"] == "completed":
            noted.pop(run["head_sha"], None)
    return dict(sorted(noted.items(), key=lambda item: item[1]["number"])[-RUST_KEPT:])


def built(jobs):
    """Whether the lanes of a Rust run's JOBS all compile: "success", "failure"
    once one doesn't, or None while that is open."""
    said = []
    for job in jobs:
        step = next((step["conclusion"] for step in job.get("steps") or [] if step["name"] == BUILD_STEP), None)
        # A lane the push doesn't reach skips the step and passes.
        said.append(step if step in ("success", "failure") else "success" if job["conclusion"] == "success" else None)
    if "failure" in said:
        return "failure"
    return "success" if said and None not in said else None


def note_built(repository, noted):
    """Notes in NOTED which of the running Rust runs' commits compile, which
    each lane says before it starts its tests."""
    for run in noted.values():
        if run["result"] != "running" or "id" not in run or "built" in run:
            continue
        try:
            said = built(fetch(f"repos/{repository}/actions/runs/{run['id']}/jobs?per_page=100")["jobs"])
        except Refused as error:
            if error.retry_at:
                raise
            continue
        if said:
            run["built"] = said


def newest_compiled(noted, before):
    """The newest commit that every lane is known to compile at, and its run:
    BEFORE, or a later one of NOTED."""
    return max([before, *({"number": run["number"], "sha": sha} for sha, run in noted.items()
                          if run["result"] == "success" or run.get("built") == "success")], key=lambda run: run["number"])


def rust(directory):
    """How the Rust workflow's runs on main stood when last read, by commit:
    {"number": N, "result": "running", "success" or "failure"}, with "built" as
    "success" or "failure" once a run that was still going had said so."""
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
            found.append(run)
    return found


def newest_judged(repository, runs, path):
    """The newest of the RUNS of main's workflow at PATH that passed or failed."""
    return max((run for run in on_main(repository, runs, path)
                if run["status"] == "completed" and run["conclusion"] in ("success", *FAILED)),
               key=lambda run: run["run_number"], default=None)


def later(run, said):
    """Whether RUN came after the one that what is SAID of its workflow is from.
    A run that goes again has not ended until it does, which makes an older one
    the newest that has."""
    return (run["run_number"], run["run_attempt"]) > (said.get("number", 0), said.get("attempt", 0))


def unread(repository, runs, known):
    """The IDs of RUNS that KNOWN should come from and doesn't, as GitHub did not answer for them."""
    newest = [(newest_judged(repository, runs, path), known.get(path, {})) for path in WORKFLOWS]
    return {run["id"] for run, said in newest if run and later(run, said)}


def update(checkout, repository, runs, known, keep):
    """Brings KNOWN up to date with RUNS, calling KEEP after each change. A
    workflow GitHub does not answer for leaves the others their turn."""
    refused = None
    for path, name in WORKFLOWS.items():
        if not (newest := newest_judged(repository, runs, path)):
            continue
        before = known.get(path) or {}
        if not later(newest, before):
            continue
        passes = [run for run in on_main(repository, runs, path) if run["conclusion"] == "success"
                  and before.get("number", 0) < run["run_number"] < newest["run_number"]]
        passed = max(passes, key=lambda run: run["run_number"])["head_sha"] if passes else before.get("passed")
        # A pass keeps the failure's opening, for a report that has yet to be made.
        try:
            found = judge(checkout, repository, name, newest, passed,
                          before.get("lanes", []) if before.get("detail") and not passes else [])
        except Refused as error:
            if error.retry_at:
                raise
            refused = refused or error
            continue
        known[path] = {"opening": before.get("opening", "")} | found
        keep()
    if refused:
        raise refused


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
    return (f"No Rust run of main has ended since the one at {last[:12]}, so nothing has tested the CLI, editor, UI and host "
            f"lanes from this commit on, which landed {at(int(landed))}:\n  {commit[:LINE_CHARACTERS]}")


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

    def keep():
        temporary = path.with_suffix(".new")
        temporary.write_text(json.dumps(state, indent=2) + "\n")
        temporary.replace(path)

    if now < not_before or now < state.get("again", 0) <= now + LONGEST_WAIT:
        return known
    # Saved first, so that it also bounds restarts.
    state["again"] = now + INTERVAL
    keep()
    try:
        etag = state.get("etag")
        status, headers, body = ask(f"repos/{repository}/actions/runs?branch=main&per_page=100",
                                    *(["-H", f"If-None-Match: {etag}"] if etag else []))
        if status == 200:
            listed, going = json.loads(body)["workflow_runs"], state.setdefault("going", [])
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
                update(checkout, repository, runs, known, keep)
            finally:
                # What could not be read is asked for again.
                done = {run["id"] for run in runs if run["status"] == "completed"} - unread(repository, runs, known)
                state["going"] = [number for number in going if number not in done]
                keep()
            # Only now, so that what a failure here left unread is listed again;
            # and not while a run that has left the list goes on, which ends
            # without a change to it.
            state["etag"] = headers.get("etag") if {run["id"] for run in listed}.issuperset(state["going"]) else None
        elif status != 304:
            raise Refused(f"the list of runs: HTTP {status}")
        note_built(repository, state.get("rust", {}))
        state["compiled"] = newest_compiled(state.get("rust", {}), state.get("compiled", {"number": 0}))
        state["answered"] = now
        state.pop("error", None)
        keep()
    except Refused as error:
        state["again"] = max(state["again"], error.retry_at)
        state.setdefault("error", str(error))
        state.setdefault("answered", now)
        keep()
        print(f"main-build-sentinel: GitHub's runs on main could not be read: {error}", file=sys.stderr, flush=True)
    return known
