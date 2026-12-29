"""Workspaces written out by hand, for pictures people look at closely.

Most profiles draw their projects' work at random, which is right for size
and shape but gives an API project a tokenizer to speed up. A scene instead
says what each project is working on: its worktrees, the channels open on
them and the conversations before those. A profile names its scene with the
`scene` knob, and `Planner.plan_scene` lays it out.

The website's scene is also what tests/fixtures/website-scene.py puts on the
Work board, so a worktree's branch, card and channel tell one story.

Everything is invented. Keep each title a task somebody would hand over, used
once in the scene and at most LONGEST_TITLE characters: the app shows a title
that short whole, and cuts a longer request. tests/fixture_workspace.py holds
the scenes to that.
"""

from __future__ import annotations

import dataclasses

# The longest request the app takes as a title whole; see SHORT_WHOLE in
# src/workspace_model/conversation_titles.rs.
LONGEST_TITLE = 45

MINUTE = 60
HOUR = 60 * MINUTE
DAY = 24 * HOUR


@dataclasses.dataclass(frozen=True)
class PullRequest:
    number: int
    draft: bool = False
    approved: bool = False
    merged: bool = False


@dataclasses.dataclass(frozen=True)
class Worktree:
    title: str  # Its commit's subject and its pull request's title, so its card's.
    about: str  # What it does, in a sentence: the commit's and the pull request's text.
    age: int  # Seconds since its last change.
    dirty: bool = False
    pull_request: PullRequest | None = None


@dataclasses.dataclass(frozen=True)
class Chat:
    title: str
    provider: str
    reply: str
    unread: bool = False


@dataclasses.dataclass(frozen=True)
class Channel:
    title: str
    # The worktree its panes work in. A chat needs one: an agent in a project's
    # main checkout would put `main` on the Work board.
    branch: str | None = None
    chats: tuple = ()
    # Commands that show only the worktree. They run on the computer taking the
    # pictures, so a process list, or a plain shell, whose prompt names the
    # person and the computer, would be published with them.
    terminals: tuple = ()


@dataclasses.dataclass(frozen=True)
class Past:
    """A finished conversation, which Resume conversation lists."""
    title: str
    provider: str
    days: float
    reply: str


@dataclasses.dataclass(frozen=True)
class Project:
    owner: str | None = None  # On GitHub, for its remote and avatar.
    worktrees: dict = dataclasses.field(default_factory=dict)  # By branch.
    channels: tuple = ()
    past: tuple = ()


def one_chat(title, branch, provider, reply, unread=False, terminals=()):
    """A channel named after the one chat it holds."""
    return Channel(title, branch, (Chat(title, provider, reply, unread),), terminals)


# The Work board shows Active within three hours, Stale after seven days, and
# otherwise In review for a ready pull request, Landed for a merged one and
# Started for the rest. A session at work in a worktree makes its card Active
# whatever its age: tests/fixtures/website-scene.sh starts those, in acme-api's
# first three worktrees, web-dashboard's feat-chart-dark-mode and
# billing-service's feat-invoice-pdf, whose channels it makes itself.
WEBSITE = {
    "acme-api": Project(
        owner="acmecorp",
        worktrees={
            "fix-token-refresh-race": Worktree("Fix the token refresh race",
                                               "One request refreshes the token while the others wait for it.",
                                               HOUR + 10 * MINUTE),
            # website-scene.py gives this one its src/api.rs, for the editor
            # and the review.
            "feat-webhook-retries": Worktree("Announce placed orders to webhook endpoints",
                                             "Each endpoint is tried up to five times, waiting longer each time.",
                                             2 * HOUR + 40 * MINUTE, dirty=True),
            "feat-audit-export": Worktree("Stream the audit log as CSV",
                                          "A year of entries downloads without being held in memory.",
                                          2 * HOUR + 10 * MINUTE),
            "feat-rate-limits": Worktree("Rate-limit the public API per token",
                                         "Each token gets 600 requests a minute, counted in Redis.",
                                         20 * HOUR, pull_request=PullRequest(142, approved=True)),
            "feat-search-facets": Worktree("Facet search results by status and owner",
                                           "One query returns the counts beside the results.",
                                           DAY + 6 * HOUR, dirty=True, pull_request=PullRequest(139, draft=True)),
            "feat-bulk-import": Worktree("Import customers from a spreadsheet",
                                         "Rows that can't be read are listed for the person to fix.",
                                         9 * DAY),
        },
        channels=(
            one_chat("Rate-limit the public API", "feat-rate-limits", "claude",
                     "Each token now gets 600 requests a minute, counted in Redis, and a request over the limit "
                     "gets a 429 with `Retry-After`. The limits are read from the plan, so nothing is hard-coded.\n\n"
                     "The tests pass, and #142 is ready for review.", unread=True),
            one_chat("Add facets to order search", "feat-search-facets", "codex",
                     "Search now returns counts by status and owner beside the results. Both come from one query, so "
                     "the page still loads in under 100 ms on the staging data.\n\n"
                     "#139 is a draft until the empty search has a test."),
        ),
        past=(
            Past("Page the customer list by cursor", "claude", 4,
                 "`GET /customers` now pages by an opaque cursor, and the old `page` parameter answers with a 400."),
            Past("Why is GET /customers slow?", "claude", 5,
                 "Most of the time goes to one address query per customer. Fetching them together brings the slowest "
                 "one percent from 1.9 s to 240 ms."),
            Past("Add request IDs to every log line", "codex", 8,
                 "Each request gets an ID from the middleware, and every log line below it carries that ID."),
            Past("Upgrade axum to 0.8", "claude", 13,
                 "Upgraded. Path parameters use the new `{id}` form, and two extractors needed `#[async_trait]` "
                 "removed."),
            Past("Rotate the session signing keys", "codex", 19,
                 "New sessions are signed with the new key and the old one still verifies for 14 days, so nobody is "
                 "signed out."),
        ),
    ),
    "web-dashboard": Project(
        owner="northwind-ui",
        worktrees={
            "feat-chart-dark-mode": Worktree("Add dark mode to the dashboard's header",
                                             "The header follows the theme the charts already use.",
                                             5 * HOUR),
            "feat-saved-filters": Worktree("Save a table's filters as a view",
                                           "A view keeps the filters, the sort and the columns under a name.",
                                           2 * DAY, dirty=True, pull_request=PullRequest(203, draft=True)),
            "fix-table-columns": Worktree("Remember the table's column widths",
                                          "Widths are kept for each person and table.",
                                          10 * DAY),
        },
        channels=(
            Channel("Saved views for tables", "feat-saved-filters", (
                Chat("Save table filters as a view", "claude",
                     "A table's filters, sort and columns can now be saved as a named view and opened from the "
                     "sidebar. Views belong to one person for now; sharing them needs a decision about permissions.",
                     unread=True),
                Chat("Test saving and renaming a view", "codex",
                     "Added five tests in `SavedViews.test.tsx`: saving, renaming, deleting, a duplicate name and a "
                     "view whose column no longer exists. All five pass."))),
        ),
        past=(
            Past("Replace moment.js with date-fns", "claude", 6,
                 "Replaced in 14 files. The bundle is 61 kB smaller after compression."),
            Past("Why does the settings page flicker?", "claude", 11,
                 "It renders the defaults before the saved settings arrive. It now waits for them."),
            Past("Add an empty state to the billing page", "codex", 16,
                 "The page now explains what invoices are and links to the plan picker when there are none."),
        ),
    ),
    "ml-pipeline": Project(
        owner="kestrel-ml",
        worktrees={
            "feat-held-out-split": Worktree("Hold out a stratified evaluation split",
                                            "A fixed tenth of each class is kept out of training.",
                                            3 * DAY, pull_request=PullRequest(51)),
            "perf-tokenizer": Worktree("Cache tokenized shards between runs",
                                       "A second run prepares its data in 40 seconds instead of 11 minutes.",
                                       DAY + 2 * HOUR),
        },
        channels=(
            one_chat("Hold out an evaluation split", "feat-held-out-split", "claude",
                     "10% of each class is now held out before any sampling, with a fixed seed, so two runs are "
                     "scored on the same rows. #51 is open."),
            one_chat("Speed up the tokenizer", "perf-tokenizer", "codex",
                     "Shards are tokenized once and cached by the hash of the file and the vocabulary. The second "
                     "run's preprocessing takes 40 seconds instead of 11 minutes.", unread=True,
                     terminals=("git log --oneline",)),
        ),
        past=(
            Past("Why did last night's run diverge?", "claude", 5,
                 "The learning rate warmup restarted when the run resumed from its checkpoint. The scheduler's state "
                 "is now saved with the model."),
            Past("Compare the last two checkpoints", "claude", 9,
                 "The newer one gains 1.8 points of macro-F1, nearly all of it on the two rarest classes."),
        ),
    ),
    "billing-service": Project(
        owner="ledgerline",
        worktrees={
            "feat-invoice-pdf": Worktree("Render invoices as PDF",
                                         "The PDF has the same totals and tax lines as the page.",
                                         HOUR + 30 * MINUTE, dirty=True),
            "fix-card-retries": Worktree("Retry declined cards with backoff",
                                         "Soft declines are tried again after 1, 6 and 24 hours.",
                                         2 * DAY, pull_request=PullRequest(88, approved=True)),
        },
        channels=(
            one_chat("Retry declined card payments", "fix-card-retries", "codex",
                     "Soft declines now retry after 1, 6 and 24 hours; hard declines still fail at once. "
                     "#88 is approved and ready to merge.", unread=True),
        ),
        past=(
            Past("Move invoices to the new schema", "claude", 7,
                 "The new columns are filled in batches of 500, and the old ones stay until the next release."),
            Past("Trace last week's duplicate charges", "claude", 12,
                 "A timeout made the client send the charge again without its idempotency key. The key is now made "
                 "before the first attempt."),
        ),
    ),
    "mobile-app": Project(
        owner="northwind-ui",
        worktrees={
            "feat-system-theme": Worktree("Follow the system theme on iOS and Android",
                                          "The app changes with the phone, without a restart.",
                                          6 * HOUR, pull_request=PullRequest(64)),
            "fix-upload-retry": Worktree("Offer a retry when an upload fails",
                                         "The photo stays on the phone until it has arrived.",
                                         DAY + 4 * HOUR, pull_request=PullRequest(61, merged=True)),
        },
        channels=(
            one_chat("Match the phone's light or dark theme", "feat-system-theme", "claude",
                     "The app follows the phone's theme and changes with it, without a restart. The splash screen "
                     "has a dark version too. #64 is ready for review."),
        ),
        past=(
            Past("Shorten the cold start", "codex", 10,
                 "The map now loads after the first screen, which cuts the cold start from 2.8 s to 1.6 s."),
        ),
    ),
    "infra": Project(
        worktrees={
            "chore-staging-certs": Worktree("Renew the staging certificates by DNS",
                                            "Renewal no longer needs a port open to the internet.",
                                            21 * DAY),
        },
        past=(
            Past("Check the backups by restoring one", "claude", 14,
                 "Last night's backup restored into a scratch database in 12 minutes, and its row counts match."),
        ),
    ),
    "search-indexer": Project(
        worktrees={
            "fix-accent-folding": Worktree("Match names without their accents",
                                           "Queries are folded as the documents are, so Zoe finds Zoë.",
                                           4 * HOUR),
        },
        channels=(
            one_chat("Find out why search ignores accents", "fix-accent-folding", "claude",
                     "The index folds accents but the query doesn't, so “Zoë” never matches “Zoe”. Queries now go "
                     "through the same step as documents.", unread=True),
        ),
    ),
    "docs-site": Project(
        worktrees={
            "docs-webhook-signatures": Worktree("Explain how webhooks are signed",
                                                "Shows how to check a signature in Python, Go and TypeScript.",
                                                3 * DAY + 4 * HOUR),
        },
        channels=(
            one_chat("Document webhook signatures", "docs-webhook-signatures", "claude",
                     "The new page shows how to check a signature in Python, Go and TypeScript, and says what to do "
                     "when the secret is rotated."),
        ),
    ),
    "auth-gateway": Project(channels=(Channel("Passkey sign-in"),)),
    "data-warehouse": Project(channels=(Channel("Backfill the orders table"),)),
}

# What somebody left to the build server: conversations of its own, on the
# same projects, and nothing open.
BUILD_SERVER = {
    "acme-api": Project(owner="acmecorp", past=(
        Past("Find the flaky webhook test", "claude", 1,
             "It read the clock twice and failed across a second's edge. It now uses the test's own clock."),
        Past("Run the load test against staging", "codex", 2,
             "Staging held 1,200 requests a second for ten minutes with no errors."),
        Past("Cut the Docker image under 200 MB", "claude", 6,
             "A second build stage leaves the compiler behind. The image is 148 MB, down from 1.1 GB."),
    )),
    "ml-pipeline": Project(owner="kestrel-ml", past=(
        Past("Watch tonight's training run", "claude", 0.6,
             "The run finished in 5 hours 40 minutes with no restarts, and its loss is still falling slowly."),
        Past("Free space from old checkpoints", "codex", 3,
             "Kept the best and the last checkpoint of each run, which freed 310 GB."),
    )),
    "infra": Project(past=(
        Past("Time a clean build of each service", "codex", 4,
             "billing-service takes 6 minutes, most of it linking. The others take under 2."),
        Past("Clean up old CI caches", "claude", 9,
             "Removed the caches of branches deleted over a month ago."),
    )),
}

SCENES = {"website": WEBSITE, "build-server": BUILD_SERVER}
