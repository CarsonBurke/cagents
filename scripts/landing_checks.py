"""What a pull request says it finishes, read the way GitHub reads it.

`scripts/land-pr` asks these before it merges. They take text and return text
or numbers; reading GitHub and refusing a landing are the caller's.
"""

from __future__ import annotations

import re

# Code spans and blocks do not close issues on GitHub. A block opens at the
# start of a line, so backticks quoted mid-sentence don't hide what follows.
CODE = r"(?ms:^ {0,3}(?P<fence>```|~~~).*?(?:^ {0,3}(?P=fence)|\Z))|`[^`\n]*`"
CLOSES = r"close[sd]?|fix(?:e[sd])?|resolve[sd]?"
# Says a pull request fixes what a main sentinel reports, which GitHub takes
# for nothing: only the sentinel's own pass closes its issue.
REPAIRS = r"repair(?:s|ed)?"


def naming(repository):
    """Matches what comes before the number of an issue of REPOSITORY."""
    repository = re.escape(repository)
    return rf"(?:https://github\.com/{repository}/issues/|{repository}#|#|GH-)"


def link(words, repository, issue=r"\d+", code=f"{CODE}|"):
    """Matches code, or one of WORDS linking an issue of REPOSITORY."""
    return re.compile(rf"{code}\b(?P<word>{words})(?P<gap>:?\s+)"
                      rf"(?P<target>{naming(repository)}"
                      rf"(?P<issue>{issue})(?!\d))", re.IGNORECASE)


def closed_issues(text, repository):
    """The issues of REPOSITORY that merging TEXT would close, in order."""
    return list(dict.fromkeys(int(match["issue"]) for match in link(CLOSES, repository).finditer(text)
                              if match["issue"]))


def links_fix(text, repository, issue):
    """Whether TEXT says it fixes ISSUE, by a closing keyword or "Repairs"."""
    return any(match["issue"] for match in link(f"{CLOSES}|{REPAIRS}", repository, issue).finditer(text))


def reverted(text, repository):
    """What TEXT says it reverts: commits, perhaps abbreviated, as `git revert` writes
    them, and pull requests of REPOSITORY as "#N", as GitHub's Revert button does."""
    said = re.compile(rf"^\W*(?:This reverts commit ([0-9a-f]{{7,64}})\b|Reverts (?:{re.escape(repository)})?(#\d+)\b)",
                      re.IGNORECASE | re.MULTILINE)
    return tuple((commit or pull).lower() for commit, pull in said.findall(prose(text)))


def is_reverted(commit, subject, undone):
    """Whether COMMIT, or the pull request main's SUBJECT for it ends with, is in UNDONE."""
    pull = re.search(r"\((#\d+)\)$", subject.strip())
    return commit.startswith(undone) or bool(pull) and pull[1] in undone


ITEM = re.compile(r"^(?P<indent> {0,3})(?:[-*+]|\d+[.)])\s+(?P<text>\S.*)")
# A line that only opens or closes a block, too far in for CODE.
FENCE = re.compile(r"\s+(?:```|~~~)[^\s`]*\s*")
HEADING = re.compile(r"^ {0,3}(?P<level>#{1,6})\s+\S")
# How each line of an account ends: "Stop X: done, tests/x.py", "Y: not done, #12".
# Whatever follows the outcome counts, in any markup.
VERDICT = re.compile(r"[:–—-][\s*_]+(?:not\s+)?done(?![^\W_])[\s*_,.;:()–—-]*[^\s*_,.;:()–—-]", re.IGNORECASE)


def prose(text):
    """TEXT without its code blocks; code spans stay."""
    return re.sub(CODE, lambda code: "" if code["fence"] else code[0], text)


def listed(body):
    """The items of each list with two or more in an issue's BODY.

    Whether they are requests is for people to say: about one in five such
    issues lists causes, steps or options instead, under any heading."""
    lists, current, indent = [], None, 0
    for line in prose(body).splitlines():
        if (item := ITEM.match(line)) and (current is None or len(item["indent"]) <= indent):
            if current is None:
                lists.append(current := [])
                indent = len(item["indent"])
            current.append(item["text"])
        elif line.strip() and not line[0].isspace():
            current = None
    # One item alone is not several, whatever is nested in it.
    return [items for items in lists if len(items) > 1]


def shown(code):
    """In place of a code block: a line as far in as all of the block is, or
    nothing when it is empty or doesn't end. Code spans stay."""
    if not code["fence"]:
        return code[0]
    lines = [line for line in code[0].splitlines() if line.strip()]
    if len(lines) < 3 or not lines[-1].lstrip().startswith(code["fence"]):
        return ""
    return " " * min(len(line) - len(line.lstrip(" ")) for line in lines) + "\0"


def accounts(description, repository, issue):
    """The items under each heading of DESCRIPTION that names ISSUE of REPOSITORY,
    down to the next heading of its level."""
    named = re.compile(rf"(?<![\w./-]){naming(repository)}{issue}(?!\d)", re.IGNORECASE)
    found, level, indent, inside = [], 0, 0, 0
    for line in re.sub(CODE, shown, description).splitlines():
        if heading := HEADING.match(line):
            if named.search(line):
                found.append([])
                level = len(heading["level"])
            elif len(heading["level"]) <= level:
                level = 0
        elif not level:
            continue
        elif (item := ITEM.match(line)) and (not found[-1] or len(item["indent"]) <= indent):
            found[-1].append(item["text"])
            indent, inside = len(item["indent"]), item.start("text")
        elif line.endswith("\0"):
            # A block within the item, such as a command's output, is part of what it says.
            if found[-1] and len(line) > inside:
                found[-1][-1] += " (code)"
        elif found[-1] and line.strip() and not FENCE.fullmatch(line):
            found[-1][-1] += " " + line.strip()
    return found


def missing_account(description, repository, issue, title, body):
    """What DESCRIPTION, which closes ISSUE of REPOSITORY, still has to say about it, or None."""
    lists = listed(body)
    if not lists:
        return None
    # Of several headings that name the issue, one is its account.
    unsaid, found = None, accounts(description, repository, issue)
    for items in found:
        left = [item for item in items if not VERDICT.search(item)]
        if len(left) < len(items) and (unsaid is None or len(left) < len(unsaid)):
            unsaid = left
    if unsaid == []:
        return None
    if unsaid:
        return (f"#{issue} ({title}): these lines need an outcome after a colon or a dash, as in "
                "\"Thing: done, tests/x.py\" or \"Thing: not done, #12\". If one belongs to another section, give that "
                "section's heading the level of the one naming the issue:\n"
                + "".join(f"    - {item if len(item) <= 110 else item[:107] + '...'}\n" for item in unsaid))
    asks = [re.sub(r"^\[[ xX]\]\s+", "", item).rstrip(" .:;,") for items in lists for item in items]
    said = "No line under its heading in the description has an outcome yet. " if any(found) else ""
    # From the first column: GitHub reads an indented section as code.
    return (f"#{issue} ({title}) has a list. {said}Put this in the description and end each line with \"done, where to "
            "see it\" or \"not done, why or where it went\". Drop lines the issue doesn't ask for, and add what it asks "
            "for outside its lists. Then ask the reviewer to check them against the issue.\n\n"
            f"## What #{issue} asked for\n\n" + "".join(f"- {item}:\n" for item in asks))


def reword_closing(text, repository, issues, code=True):
    """TEXT with "Repairs #N" for each "Fixes #N" that would close one of ISSUES.

    Leaves quoted code alone unless CODE is false, for a text whose code
    blocks can't be told apart, such as many commit messages in one."""
    def reworded(match):
        if not match["issue"] or int(match["issue"]) not in issues:
            return match[0]
        word = match["word"]
        ending = {"s": "s", "d": "ed"}.get(word[-1].lower(), "")
        return ("Repair" if word[0].isupper() else "repair") + ending + match["gap"] + match["target"]
    return (link(CLOSES, repository) if code else link(CLOSES, repository, code="")).sub(reworded, text)
