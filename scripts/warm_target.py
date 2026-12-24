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
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import time
import tomllib
import zipfile

CLEAN_HOURS = 24
FORMAT = 1
ARCHIVE, RECORD = "target.tar.zst", "warm.json"
WORKFLOW = ".github/workflows/rust.yml"
# What no later build reads: tests' scratch space.
LEFT_OUT = ("tmp/*",)
INCREMENTAL = "debug/incremental"
# Clippy's settings. Cargo follows one only once a build has read it.
SETTINGS = ("clippy.toml", ".clippy.toml")


class Cold(Exception):
    """There is nothing to start from, for the reason given."""


def artifact_name(lane):
    return f"rust-warm-{lane}"


def contents(root):
    """Every tracked file and directory below ROOT, with what identifies its content."""
    def git(*arguments):
        return subprocess.run(["git", "-C", str(root), *arguments], check=True, capture_output=True, text=True).stdout

    found = {}
    for line in git("ls-tree", "-r", "-t", "-z", "--full-tree", "HEAD").split("\0"):
        if line:
            identity, _, path = line.partition("\t")
            found[path] = identity
    found["."] = git("rev-parse", "HEAD^{tree}").strip()
    return found


def times(found, before, now):
    """When each of FOUND got its content: as BEFORE says of the same content, or NOW."""
    return {path: [identity, before[path][1] if before.get(path, [None])[0] == identity else now]
            for path, identity in found.items()}


def give(root, dated):
    """Gives the files below ROOT their times. One that this checkout leaves out has none."""
    for path, (_, when) in dated.items():
        try:
            os.utime(root / path, ns=(when, when), follow_symlinks=False)
        except FileNotFoundError:
            pass


class GitHub:
    """What a run may read of the repository's earlier ones."""

    def __init__(self, repository):
        self.repository = repository

    def read(self, path):
        answer = subprocess.run(["gh", "api", f"repos/{self.repository}/{path}"], capture_output=True, text=True, timeout=60)
        if answer.returncode:
            raise Cold(answer.stderr.strip() or f"gh exited {answer.returncode}")
        return json.loads(answer.stdout)

    def newest(self, lane, branch):
        """The newest artifact for LANE that a push to BRANCH left. A fork can name a
        branch and an artifact like ours, so the run itself has to say what it was."""
        listed = self.read(f"actions/artifacts?per_page=20&name={artifact_name(lane)}")["artifacts"]
        for artifact in sorted(listed, key=lambda one: one["created_at"], reverse=True):
            of = artifact["workflow_run"] or {}
            if artifact["expired"] or of.get("head_branch") != branch or of.get("head_repository_id") != of.get("repository_id"):
                continue
            run = self.read(f"actions/runs/{of['id']}")
            if run["event"] == "push" and run["path"].partition("@")[0] == WORKFLOW:
                return artifact
        raise Cold(f"no run of {branch} left any output for this lane")

    def download(self, artifact, path):
        with open(path, "wb") as file:
            subprocess.run(["gh", "api", f"repos/{self.repository}/actions/artifacts/{artifact['id']}/zip"],
                           stdout=file, check=True, timeout=300)
        with open(path, "rb") as file:
            digest = f"sha256:{hashlib.file_digest(file, 'sha256').hexdigest()}"
        if digest != artifact["digest"]:
            raise Cold(f"the download is not what GitHub lists: {digest}, not {artifact['digest']}")


def settings(files):
    """Clippy's settings among FILES. A changed one can leave rustc's state replaying what
    Clippy said by the old one."""
    return {path: identity for path, identity in files.items() if path.rpartition("/")[2] in SETTINGS}


def unpack(packed, target):
    """Fills TARGET from the artifact PACKED, and returns its record."""
    with zipfile.ZipFile(packed) as archive:
        record = json.loads(archive.read(RECORD))
        if record["format"] != FORMAT:
            raise Cold("the output was kept in another format")
        target.mkdir()
        with archive.open(ARCHIVE) as source, subprocess.Popen(
                ["tar", "--extract", "--use-compress-program=zstd -d", "--directory", str(target)],
                stdin=subprocess.PIPE) as tar:
            shutil.copyfileobj(source, tar.stdin, 4 * 1024 * 1024)
            tar.stdin.close()
        if tar.returncode:
            raise Cold(f"tar exited {tar.returncode}")
    return record


def start(root, target, state, lane, github, *, renews, branch="main"):
    """Fills TARGET for LANE and dates the files below ROOT by it. STATE gets what
    `keep` needs of it. RENEWS says that this run's own output is kept, so that
    it starts from nothing when that is due."""
    # Not beside STATE, whose directory is uploaded with the logs.
    now, packed, aside = time.time_ns(), state.parent.with_name("warm.zip"), state.parent.with_name("warm-target")
    found = contents(root)
    record = {"clean": now}
    try:
        artifact = github.newest(lane, branch)
        github.download(artifact, packed)
        # Aside, so that a step stopped halfway leaves nothing to build on.
        kept = unpack(packed, aside)
        age = (now - kept["clean"]) / 3.6e12
        if renews and age > CLEAN_HOURS:
            raise Cold(f"the output goes back {age:.0f} hours, and main starts over after {CLEAN_HOURS}")
        if settings(found) != settings({path: identity for path, (identity, _) in kept["files"].items()}):
            raise Cold("Clippy's settings changed")
        dated = times(found, kept["files"], now)
        give(root, dated)
        aside.rename(target)
        record, said = kept, f"starting from main's output at {kept['sha']}, first built {age:.1f} hours ago"
    except Exception as reason:  # A lane that can build from nothing must.
        shutil.rmtree(aside, ignore_errors=True)
        dated = times(found, {}, now)
        give(root, dated)
        said = f"building from nothing: {reason}"
    finally:
        packed.unlink(missing_ok=True)
    state.write_text(json.dumps({"format": FORMAT, "clean": record["clean"], "files": dated}))
    changed = sum(when == now for _, when in dated.values())
    return f"{said}; {changed} of {len(dated)} files and directories are new to it"


def vendored(root):
    """The crates below ROOT's vendor/, as rustc names them."""
    for manifest in sorted((root / "vendor").glob("*/Cargo.toml")):
        said = tomllib.loads(manifest.read_text())
        yield said.get("lib", {}).get("name", said["package"]["name"]).replace("-", "_")


def superseded(target):
    """The incremental sessions below TARGET that a later one of their crate replaced,
    or that never ended."""
    for crate in (target / INCREMENTAL).glob("*"):
        ended = [session for session in crate.glob("s-*") if session.is_dir() and not session.name.endswith("-working")]
        newest = max(ended, key=lambda session: session.stat().st_mtime_ns, default=None)
        yield from (session for session in crate.glob("s-*") if session.is_dir() and session != newest)


def without(root, target, built):
    """What of rustc's incremental state is not kept, for a build of ROOT into TARGET
    that succeeded if BUILT. A compiler that was killed can leave state that a later one
    would trust or crash on, run after run, so any other build keeps none. Vendored
    crates hardly change, and theirs is large."""
    if not built:
        return [INCREMENTAL]
    return [*(f"{INCREMENTAL}/{crate}-*" for crate in vendored(root)),
            *(str(session.relative_to(target)) for session in superseded(target))]


def keep(root, target, state, out, sha, *, built):
    """Packs TARGET, built from ROOT, and what STATE says of the files it was built
    from, into OUT. BUILT says that all of the build succeeded."""
    out.mkdir(parents=True)
    record = json.loads(state.read_text())
    (out / RECORD).write_text(json.dumps({**record, "sha": sha}))
    # Cargo compares times below a second, which only this format keeps.
    subprocess.run(["tar", "--create", "--format=posix", "--use-compress-program=zstd -T0 -3", "--file", str(out / ARCHIVE),
                    "--directory", str(target), *(f"--exclude=./{path}" for path in (*LEFT_OUT, *without(root, target, built))), "."], check=True)
    return f"kept {(out / ARCHIVE).stat().st_size / 1e6:.0f} MB"
