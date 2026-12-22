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


def link(words, repository, issue=r"\d+", code=f"{CODE}|"):
    """Matches code, or one of WORDS linking an issue of REPOSITORY."""
    repository = re.escape(repository)
    return re.compile(rf"{code}\b(?P<word>{words})(?P<gap>:?\s+)"
                      rf"(?P<target>(?:https://github\.com/{repository}/issues/|{repository}#|#|GH-)"
                      rf"(?P<issue>{issue})(?!\d))", re.IGNORECASE)


def closed_issues(text, repository):
    """The issues of REPOSITORY that merging TEXT would close, in order."""
    return list(dict.fromkeys(int(match["issue"]) for match in link(CLOSES, repository).finditer(text)
                              if match["issue"]))


def links_fix(text, repository, issue):
    """Whether TEXT says it fixes ISSUE, by a closing keyword or "Repairs"."""
    return any(match["issue"] for match in link(f"{CLOSES}|{REPAIRS}", repository, issue).finditer(text))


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
