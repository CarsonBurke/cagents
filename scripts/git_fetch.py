"""Fetches branches of origin in a repository whose worktrees share its refs.

`git fetch` reads `refs/remotes/origin/main` before the transfer and sets it
after, so it fails when another worktree's fetch moves the ref in between. Its
forced update can also put the ref back: a fetch that heard from origin first
and read the ref last sets it to an older commit than it had.

So each fetch here goes into refs of its own, which nothing else moves, and the
shared one is only brought up to what was fetched. That costs no second transfer
when another fetch gets there first.
"""
import os
import random
import subprocess
import time

# How often the shared ref is tried, each time after it moved or was locked.
TRIES = 10


def fetch(root, *branches, env=None, timeout=None):
    """Fetches BRANCHES from origin into the repository at ROOT, and returns the
    commit each was at. `refs/remotes/origin/BRANCH` is then at that commit, or
    at a newer one that another fetch found. Raises CalledProcessError, with
    what Git said, or TimeoutExpired once the transfer has taken TIMEOUT."""
    # So that `bring_up` can read what Git says.
    env = {**(os.environ if env is None else env), "LC_ALL": "C"}

    def git(*arguments, check=True, timeout=None):
        return subprocess.run(["git", "-C", str(root), *arguments], check=check, text=True, capture_output=True,
                              stdin=subprocess.DEVNULL, env=env, timeout=timeout)

    def commit(ref):
        return git("rev-parse", "--verify", "--quiet", ref, check=False).stdout.strip()

    shared = {branch: f"refs/remotes/origin/{branch}" for branch in branches}
    before = {branch: commit(ref) for branch, ref in shared.items()}
    # Refs of this worktree alone, so what a killed fetch leaves goes with it.
    own = f"refs/worktree/fetch-{os.getpid()}-{os.urandom(4).hex()}"
    try:
        # An empty --refmap keeps Git from setting the shared refs as well.
        git("fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--refmap=", "origin",
            *(f"+refs/heads/{branch}:{own}/{branch}" for branch in branches), timeout=timeout)
        fetched = {branch: git("rev-parse", "--verify", f"{own}/{branch}").stdout.strip() for branch in branches}
        for branch, ref in shared.items():
            bring_up(git, commit, ref, before[branch], fetched[branch])
    finally:
        for branch in branches:
            git("update-ref", "-d", f"{own}/{branch}", check=False)
    return [fetched[branch] for branch in branches]


def bring_up(git, commit, ref, before, fetched):
    """Sets REF, which was at BEFORE as the fetch began, to FETCHED, unless
    another fetch has set it to a newer commit since. What was there before is
    older, even if origin's branch was set back to an ancestor of it."""
    for _ in range(TRIES):
        # An empty old value says that there must be none.
        update = git("update-ref", ref, fetched, before, check=False)
        if update.returncode == 0:
            return
        now = commit(ref)
        if now == before:
            # "Unable to create '….lock': File exists": another process is
            # setting it. Any other failure stays one.
            if "File exists" not in update.stderr:
                break
            time.sleep(random.uniform(0.05, 0.25))
        elif now and git("merge-base", "--is-ancestor", fetched, now, check=False).returncode == 0:
            return
        before = now
    update.check_returncode()
