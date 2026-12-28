"""Hands one Rust run's build output to later ones, for scripts/rust-ci.

A run of main keeps its target directory as an artifact, and a later run of the
same lane, on main or a branch, starts from it, so that Cargo compiles only what
differs. Cargo decides that itself, as in any checkout somebody goes on working
in: it rebuilds a crate when a file it read is newer than its last build. A fresh
checkout gives every file a new time, so each file here gets the time its content
first appeared in the chain of runs, which the artifact records. A file that
changed, or came back after it was gone, gets the present, and is newer than
everything built before it. That holds for output of any age and after a build
that failed halfway.

What Cargo cannot see, such as the machine's own libraries or a `m/mod.rs` added
beside `m.rs`, only a build from nothing follows, so main starts over when its
output goes back further than CLEAN_HOURS.

Losing a warm start costs time and nothing else: whatever goes wrong here, the
lane builds from nothing.
"""
from concurrent.futures import ThreadPoolExecutor
import hashlib
import http.client
import json
import os
from pathlib import Path
import shutil
import subprocess
import time
import urllib.error
import urllib.request
import zipfile

CLEAN_HOURS = 24
FORMAT = 1
ARCHIVE, RECORD = "target.tar.zst", "warm.json"
# The runs whose output is kept: test lanes, compile checks, and release candidates.
WORKFLOW, COMPILE_WORKFLOW = ".github/workflows/rust.yml", ".github/workflows/rust-compile.yml"
RELEASE_WORKFLOW = ".github/workflows/release.yml"
# What no later build reads: tests' scratch space.
LEFT_OUT = ("tmp/*", "debug/incremental")
# Clippy's settings, which Cargo follows only once a build has read them.
SETTINGS = ("clippy.toml", ".clippy.toml")
# GitHub's storage sends a runner 20 to 95 MB/s over one connection and mostly 130 to
# 340 over four. Sixteen are no faster.
CONNECTIONS = 4
# How often a part is asked for, and how many seconds storage may go silent.
TRIES, SILENCE = 3, 30
# How many seconds a download may take in all. The steps that start warm have 420,
# and one that is stopped leaves no record, so that its run can keep no output.
DEADLINE = 300


class Cold(Exception):
    """There is nothing to start from, for the reason given."""


def artifact_name(lane, workflow=WORKFLOW):
    if workflow == RELEASE_WORKFLOW:
        return f"release-warm-{lane}"
    return f"rust-warm-{'compile-' if workflow == COMPILE_WORKFLOW else ''}{lane}"


def contents(root, ref="HEAD"):
    """Every tracked file and directory below ROOT at REF, with what identifies its content."""
    def git(*arguments):
        return subprocess.run(["git", "-C", str(root), *arguments], check=True, capture_output=True, text=True).stdout

    found = {}
    for line in git("ls-tree", "-r", "-t", "-z", "--full-tree", ref).split("\0"):
        if line:
            identity, _, path = line.partition("\t")
            found[path] = identity
    found["."] = git("rev-parse", f"{ref}^{{tree}}").strip()
    return found


def times(found, before, now):
    """When each of FOUND got its content: as BEFORE says of the same content, or NOW."""
    return {path: [identity, before[path][1] if before.get(path, [None])[0] == identity else now]
            for path, identity in found.items()}


def give(root, dated):
    """Gives the files below ROOT their times. One that this checkout leaves out has none."""
    root = Path(root).resolve()
    for path, (_, when) in dated.items():
        if path == ".":
            target = root
        else:
            parts = Path(path).parts
            if not parts or Path(path).is_absolute() or ".." in parts:
                raise ValueError(f"unsafe path in warm state: {path}")
            target = root / path
            parent = target.parent
            if parent != root and not parent.resolve().is_relative_to(root):
                raise ValueError(f"unsafe symlink parent in warm state: {path}")
        try:
            os.utime(target, ns=(when, when), follow_symlinks=False)
        except FileNotFoundError:
            pass


def give_state(root, state):
    """Applies the file times recorded in STATE to ROOT."""
    record = json.loads(Path(state).read_text())
    if record.get("format") != FORMAT or not isinstance(record.get("files"), dict):
        raise ValueError("invalid warm state record")
    give(root, record["files"])


class NotFollowed(urllib.request.HTTPRedirectHandler):
    """Leaves a redirect to the caller."""

    def redirect_request(self, *_):
        return None


class GitHub:
    """What a run may read of the repository's earlier ones."""

    API = "https://api.github.com"

    def __init__(self, repository, workflow=WORKFLOW, *, events=None):
        self.repository, self.workflow = repository, workflow
        if events is None:
            self.events = ("workflow_dispatch",) if workflow == RELEASE_WORKFLOW else ("push", "workflow_run")
        else:
            self.events = tuple(events)

    def read(self, path):
        answer = subprocess.run(["gh", "api", f"repos/{self.repository}/{path}"], capture_output=True, text=True, timeout=60)
        if answer.returncode:
            raise Cold(answer.stderr.strip() or f"gh exited {answer.returncode}")
        return json.loads(answer.stdout)

    def newest(self, lane, branch):
        """The newest artifact for LANE that a run of BRANCH left which this workflow
        recognizes. A fork can name a branch and an artifact like ours, so the run
        itself has to say what it was."""
        listed = self.read(f"actions/artifacts?per_page=20&name={artifact_name(lane, self.workflow)}")["artifacts"]
        for artifact in sorted(listed, key=lambda one: one["created_at"], reverse=True):
            of = artifact["workflow_run"] or {}
            repo_id = of.get("repository_id")
            if (artifact["expired"] or of.get("head_branch") != branch
                    or repo_id is None or of.get("head_repository_id") != repo_id):
                continue
            run = self.read(f"actions/runs/{of['id']}")
            if run["event"] in self.events and run["path"].partition("@")[0] == self.workflow:
                return artifact
        raise Cold(f"no run of {branch} left any output for this lane")

    def stored(self, artifact):
        """Where ARTIFACT can be read for some minutes without a token, which its storage must not see."""
        token = subprocess.run(["gh", "auth", "token"], check=True, capture_output=True, text=True, timeout=60).stdout.strip()
        asked = urllib.request.Request(f"{self.API}/repos/{self.repository}/actions/artifacts/{artifact['id']}/zip",
                                       headers={"Authorization": f"Bearer {token}"})
        try:
            with urllib.request.build_opener(NotFollowed).open(asked, timeout=60) as answer:
                raise Cold(f"GitHub answered {answer.status} and not where the output is")
        except urllib.error.HTTPError as answer:
            with answer:
                if answer.code != 302:
                    raise Cold(f"GitHub did not say where the output is: {answer}") from None
                return answer.headers["Location"]

    def download(self, artifact, path):
        """Writes ARTIFACT to PATH, in parts that arrive at once."""
        ends = time.monotonic() + DEADLINE
        size, url = artifact["size_in_bytes"], self.stored(artifact)

        def in_time():
            if time.monotonic() >= ends:
                raise Cold(f"the download took over {DEADLINE} seconds")

        def fetch(file, start, end):
            """Writes the bytes from START up to END, going on where a connection broke."""
            for left in reversed(range(TRIES)):
                in_time()
                try:
                    asked = urllib.request.Request(url, headers={"Range": f"bytes={start}-{end - 1}"})
                    with urllib.request.urlopen(asked, timeout=SILENCE) as answer:
                        if answer.status != 206:
                            raise Cold(f"storage answered {answer.status} to a request for a part")
                        # `read` would wait for all it asks for, however slowly that comes.
                        while start < end and (chunk := answer.read1(min(1024 * 1024, end - start))):
                            start += os.pwrite(file, chunk, start)
                            in_time()
                    if start == end:
                        return
                    raise OSError(f"storage stopped {end - start} bytes short")
                except (OSError, http.client.HTTPException) as error:
                    if not left:
                        raise Cold(f"storage did not send a part of the output: {error!r}") from error
                    time.sleep(1)

        with open(path, "wb") as file, ThreadPoolExecutor(CONNECTIONS) as parts:
            edges = [size * part // CONNECTIONS for part in range(CONNECTIONS + 1)]
            for _ in parts.map(lambda part: fetch(file.fileno(), *part), zip(edges, edges[1:])):
                pass
        hasher = hashlib.sha256()
        with open(path, "rb") as file:
            for chunk in iter(lambda: file.read(1024 * 1024), b""):
                hasher.update(chunk)
        digest = f"sha256:{hasher.hexdigest()}"
        if digest != artifact["digest"]:
            raise Cold(f"the download is not what GitHub lists: {digest}, not {artifact['digest']}")


def settings(files):
    return {path for path in files if path.rpartition("/")[2] in SETTINGS}


def peek(packed):
    """Reads and validates the record inside PACKED without extracting the archive."""
    with zipfile.ZipFile(packed) as archive:
        record = json.loads(archive.read(RECORD))
        if record["format"] != FORMAT:
            raise Cold("the output was kept in another format")
    return record


def unpack(packed, target):
    """Fills TARGET from the artifact PACKED, and returns its record."""
    if not shutil.which("zstd"):
        raise Cold("zstd is not installed")
    with zipfile.ZipFile(packed) as archive:
        record = json.loads(archive.read(RECORD))
        if record["format"] != FORMAT:
            raise Cold("the output was kept in another format")
        target.mkdir(parents=True)
        with archive.open(ARCHIVE) as source, \
                subprocess.Popen(["zstd", "-d", "-c"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as zstd, \
                subprocess.Popen(["tar", "--extract", "--file", "-", "--directory", str(target)], stdin=zstd.stdout) as tar:
            zstd.stdout.close()
            try:
                shutil.copyfileobj(source, zstd.stdin, 4 * 1024 * 1024)
            except BrokenPipeError:
                pass
            finally:
                zstd.stdin.close()
        if zstd.returncode:
            raise Cold(f"zstd exited {zstd.returncode}")
        if tar.returncode:
            raise Cold(f"tar exited {tar.returncode}")
    return record


def write_state_atomic(state, payload):
    """Atomically writes STATE so an interrupted step never leaves a partial file."""
    pending = state.with_name(f".{state.name}.{os.getpid()}.tmp")
    try:
        pending.write_text(json.dumps(payload))
        os.replace(pending, state)
    except BaseException:
        pending.unlink(missing_ok=True)
        raise


def start(root, target, state, lane, github, *, renews, branch="main", ref="HEAD",
          date_root=None, builder=None, check_settings=True, fallback_lanes=()):
    """Fills TARGET for LANE and dates the files below ROOT (or DATE_ROOT) by it.
    STATE gets what `keep` needs of it. Pass date_root=False when the caller will
    export and date the source later via `give_state`. RENEWS says that this run's
    own output is kept, so that it starts from nothing when that is due."""
    # Packed zip sits beside STATE's parent (not inside the uploaded log dir).
    # Unpack aside on TARGET's filesystem so the final rename is atomic and never EXDEV.
    now = time.time_ns()
    target, state = Path(target).resolve(), Path(state).resolve()
    state.parent.mkdir(parents=True, exist_ok=True)
    target.parent.mkdir(parents=True, exist_ok=True)
    packed = state.parent.with_name("warm.zip")
    aside = target.parent / f".warm-target-{os.getpid()}"
    found = contents(root, ref=ref)
    record = {"clean": now}
    try:
        kept = age = None
        last_reason = None
        for candidate in (lane, *fallback_lanes):
            try:
                artifact = github.newest(candidate, branch)
                github.download(artifact, packed)
                candidate_record = peek(packed)
                candidate_age = (now - candidate_record["clean"]) / 3.6e12
                if renews and candidate_age > CLEAN_HOURS:
                    raise Cold(f"the output goes back {candidate_age:.0f} hours, and main starts over after {CLEAN_HOURS}")
                if builder is not None and candidate_record.get("builder") != builder:
                    raise Cold("the builder changed")
                if check_settings and settings(found) != settings(candidate_record["files"]):
                    raise Cold("Clippy's settings came or went")
                # Aside, so that a step stopped halfway leaves nothing to build on.
                shutil.rmtree(aside, ignore_errors=True)
                kept = unpack(packed, aside)
                age = candidate_age
                break
            except Exception as reason:
                packed.unlink(missing_ok=True)
                shutil.rmtree(aside, ignore_errors=True)
                last_reason = reason
        if kept is None:
            raise last_reason or Cold(f"no run of {branch} left any output for this lane")
        dated = times(found, kept["files"], now)
        if date_root is not False:
            give(root if date_root is None else date_root, dated)
        saved = {"format": FORMAT, "clean": kept["clean"], "files": dated}
        if builder is not None:
            saved["builder"] = builder
        # Persist warm state before publishing target so no interrupt leaves a populated
        # target without its matching source-time record.
        write_state_atomic(state, saved)
        if target.exists():
            shutil.rmtree(target)
        aside.rename(target)
        record, said = kept, f"starting from main's output at {kept['sha']}, first built {age:.1f} hours ago"
    except Exception as reason:  # A lane that can build from nothing must.
        shutil.rmtree(aside, ignore_errors=True)
        if target.exists():
            shutil.rmtree(target)
        dated = times(found, {}, now)
        if date_root is not False:
            give(root if date_root is None else date_root, dated)
        saved = {"format": FORMAT, "clean": record["clean"], "files": dated}
        if builder is not None:
            saved["builder"] = builder
        write_state_atomic(state, saved)
        said = f"building from nothing: {reason}"
    finally:
        packed.unlink(missing_ok=True)
        if aside.exists():
            shutil.rmtree(aside, ignore_errors=True)
    changed = sum(when == now for _, when in dated.values())
    return f"{said}; {changed} of {len(dated)} files and directories are new to it"


def keep(target, state, out, sha, *, left_out=LEFT_OUT):
    """Packs TARGET, and what STATE says of the files it was built from, into OUT."""
    out = Path(out)
    out.mkdir(parents=True, exist_ok=True)
    record = json.loads(Path(state).read_text())
    (out / RECORD).write_text(json.dumps({**record, "sha": sha}))
    # Cargo compares times below a second, which POSIX pax keeps on both GNU and BSD tar.
    tar_command = ["tar", "--create", "--format=pax", "--file", "-", "--directory", str(target),
                   *(f"--exclude=./{path}" for path in left_out), "."]
    tar_env = {**os.environ, "COPYFILE_DISABLE": "1"}
    with subprocess.Popen(tar_command, stdout=subprocess.PIPE, env=tar_env) as tar, \
            subprocess.Popen(["zstd", "-q", "-T0", "-3", "-f", "-o", str(out / ARCHIVE)], stdin=tar.stdout) as zstd:
        tar.stdout.close()
    if tar.returncode:
        raise subprocess.CalledProcessError(tar.returncode, tar_command)
    if zstd.returncode:
        raise subprocess.CalledProcessError(zstd.returncode, ["zstd"])
    return f"kept {(out / ARCHIVE).stat().st_size / 1e6:.0f} MB"
