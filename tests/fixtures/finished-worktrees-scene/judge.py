#!/usr/bin/python3
"""What finished-worktrees-scene.sh expects of each worktree, and what became of it.

    judge.py board REPOSITORY <BOARD.json     is each card as its case means it?
    judge.py finished REPOSITORY NAME <BOARD.json   does the board call it finished?
    judge.py record REPOSITORY DIRECTORY      write down all there is to lose
    judge.py seen REPOSITORY LOG BOARD.json   has the daemon said all it should?
    judge.py report REPOSITORY LOG BOARD.json BEFORE AFTER

BOARD.json is what `cagents work --json --limit 0` printed, BEFORE and AFTER
are directories `record` wrote. Fails unless everything is as expected.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys

DELETED = "deleted a finished worktree and kept its branch"
STAYS = "a finished worktree stays"
IN_USE = "a session is open in it"
SAVED = "a pane, an agent or an automation opens in it"

# By name: what the board alone keeps it for, or None if it calls it finished,
# and then what the daemon says of it, in part.
CASES = {
    "plain": (None, DELETED),
    "node-modules": (None, DELETED),
    "modified": ("1 changed path", None),
    "staged": ("1 changed path", None),
    "untracked": ("1 changed path", None),
    "env-file": (None, "it holds ignored files: .env"),
    "build-file": (None, "it holds ignored files: build/settings.local"),
    "stash": (None, "changes stashed on its branch"),
    "pinned": ("pinned", None),
    "locked": ("locked", None),
    "terminal": (IN_USE, None),
    "agent": (None, SAVED),
    "process": (None, "is using this worktree"),
    "later-commit": ("a commit its pull request lacks", None),
    "other-base": (None, "it landed in origin/release, not in the default branch"),
    "today": (None, "something in it changed within the last day"),
    "nested": (None, "Removal would lose changes that are in no landing target"),
}


def git(directory, *arguments):
    # Reading must not refresh an index it is about to compare.
    return subprocess.run(["git", "-C", str(directory), *arguments], check=True, stdout=subprocess.PIPE,
                          env={**os.environ, "GIT_OPTIONAL_LOCKS": "0"}).stdout


def cards(board, repository):
    """The project's cards by their worktree's name."""
    trees = repository / ".worktrees"
    return {Path(card["worktree"]).name: card for card in board["data"]["cards"]
            if "worktree" in card and Path(card["worktree"]).parent == trees}


def kept_for(card):
    """Everything on the card for which the daemon wouldn't look further."""
    pull_request = card.get("pull_request", {})
    if pull_request.get("state") != "merged":
        return "no merged pull request"
    changed = card.get("changed_paths", 0)
    found = [reason for reason, holds in (
        ("pinned", card.get("pinned")),
        ("locked", card.get("locked")),
        (IN_USE, card.get("sessions")),
        (f"{changed} changed path" + "s" * (changed != 1), changed),
        ("a commit its pull request lacks", pull_request.get("unpushed")),
        (f"unreadable: {card.get('error')}", card.get("error")),
    ) if holds]
    column = card.get("derived", card["column"])
    if not found and column != "landed":
        found.append(f"in the column {column}")
    return ", ".join(found) or None


def expects(name, card):
    """The board's reason and the daemon's, for the case as it came out: a
    stopped agent that cagents resumed is one at work."""
    board, daemon = CASES[name]
    if name == "agent" and kept_for(card) == IN_USE:
        return IN_USE, None
    return board, daemon


def check_board(repository, board):
    found = cards(board, repository)
    wrong = []
    for name in CASES:
        reason = kept_for(found[name]) if name in found else "not on the board"
        if name not in found or reason != expects(name, found[name])[0]:
            wrong.append(f"{name}: expected {CASES[name][0] or 'finished'}, the board has {reason or 'finished'}")
    return wrong


def record(repository, directory):
    directory.mkdir()
    (directory / "worktrees.txt").write_bytes(git(repository, "worktree", "list", "--porcelain"))
    (directory / "refs.txt").write_bytes(git(repository, "for-each-ref"))
    (directory / "stashes.txt").write_bytes(git(repository, "stash", "list", "--format=%H %gs"))
    (directory / "files").mkdir()
    for tree in sorted((repository / ".worktrees").iterdir()):
        lines = [git(tree, "status", "--porcelain=v2", "--branch").decode(errors="surrogateescape")]
        for path in sorted(tree.rglob("*")):
            if path == tree / ".git":
                continue
            if path.is_symlink():
                content = "-> " + os.readlink(path)
            elif path.is_dir():
                content = "directory"
            else:
                content = hashlib.sha256(path.read_bytes()).hexdigest()
            lines.append(f"{path.lstat().st_mode:o} {content} {path.relative_to(tree)}\n")
        (directory / "files" / f"{tree.name}.txt").write_text("".join(lines), errors="surrogateescape")


def said(repository, log):
    """The last thing the daemon said of each worktree, by its name."""
    found = {}
    for line in log.read_text(errors="replace").splitlines():
        path = re.search(r"\bpath=(\S+)", line)
        if not path or Path(path[1]).parent != repository / ".worktrees":
            continue
        if DELETED in line:
            found[Path(path[1]).name] = DELETED
        elif STAYS in line:
            found[Path(path[1]).name] = line.partition(" reason=")[2]
    return found


def report(repository, log, board, before, after):
    on_board = cards(board, repository)
    reasons = said(repository, log)
    read = lambda directory, name: (directory / name).read_text(errors="surrogateescape")
    registered = lambda directory: dict(
        (Path(block.splitlines()[0].removeprefix("worktree ")).name, block)
        for block in read(directory, "worktrees.txt").strip().split("\n\n"))
    had, has = registered(before), registered(after)
    wrong = 0
    print(f"{'':2}{'CASE':14}{'EXPECTED':10}{'HAPPENED':10}WHY")
    for name in CASES:
        by_board, by_daemon = expects(name, on_board.get(name, {"column": "missing"}))
        expected = "deleted" if by_daemon == DELETED else "stays"
        folder, entry = (repository / ".worktrees" / name).exists(), name in has
        happened = "stays" if folder and entry else "half gone" if folder or entry else "deleted"
        problems = []
        if happened != expected:
            problems.append(f"expected it {expected}")
        if happened == "stays":
            if had.get(name) != has[name]:
                problems.append("Git's record of it changed")
            if read(before, f"files/{name}.txt") != read(after, f"files/{name}.txt"):
                problems.append("what it holds changed")
        reason = reasons.get(name)
        if by_daemon is None:
            if reason is not None:
                problems.append("the board should have kept it from being considered")
        elif by_daemon not in (reason or ""):
            problems.append(f"expected the daemon to say: {by_daemon}")
        why = reason or f"not considered: {kept_for(on_board[name]) if name in on_board else 'not on the board'}"
        print(f"{'! ' if problems else '  '}{name:14}{expected:10}{happened:10}{why}")
        for problem in problems:
            print(f"{'':36}! {problem}")
        wrong += bool(problems)
    for what, name in (("branches and other refs", "refs.txt"), ("stashes", "stashes.txt")):
        same = read(before, name) == read(after, name)
        print(f"{'  ' if same else '! '}{what}: {'all as before' if same else 'CHANGED'}")
        wrong += not same
    others = {name for name in had.keys() | has.keys() if name not in CASES}
    if any(had.get(name) != has.get(name) for name in others):
        print("! the main checkout, or a worktree of no case, changed")
        wrong += 1
    print(f"{wrong} differ" if wrong else "everything as expected")
    return wrong


def main():
    command, repository, *rest = sys.argv[1:]
    # The daemon names worktrees with links resolved.
    repository = Path(repository).resolve(strict=True)
    if command == "board":
        wrong = check_board(repository, json.load(sys.stdin))
        print("\n".join(wrong) or "the board has every case as meant")
    elif command == "finished":
        card = cards(json.load(sys.stdin), repository).get(rest[0])
        wrong = card is None or kept_for(card)
    elif command == "record":
        wrong = record(repository, Path(rest[0]))
    elif command == "seen":
        log, board = map(Path, rest)
        found = cards(json.loads(board.read_text()), repository)
        wrong = {name for name in found if name in CASES and expects(name, found[name])[1]} - said(repository, log).keys()
    elif command == "report":
        log, board, before, after = map(Path, rest)
        wrong = report(repository, log, json.loads(board.read_text()), before, after)
    else:
        sys.exit(__doc__)
    raise SystemExit(1 if wrong else 0)


if __name__ == "__main__":
    main()
