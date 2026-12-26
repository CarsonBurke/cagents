//! What was said about an item of the Work board, by the person or by an agent
//! with Full approvals, and when the person last looked at it. A comment is
//! only kept: it is sent to nobody and starts nothing.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    model::TerminalId,
    work::{ItemKey, PullRequest, PullRequestState},
};

/// How much of what a comment is about is kept with it, in bytes: what the
/// lines said, or what describes the picture. The daemon cuts what is longer.
pub const MAX_QUOTE_BYTES: usize = 4 * 1024;

/// How many items one request can name, which is more than a list shows.
pub const MAX_ITEMS: usize = 500;

/// Names an item of the board.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemRef {
    /// The project as the board names it. Empty to name a pull request by
    /// itself; see [`Self::of_pull_request`].
    pub project: PathBuf,
    pub key: ItemKey,
    /// The address of the pull request the item's work is in. What the person
    /// did is found under it from every project that shows it, and after its
    /// branch is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
}

impl ItemRef {
    /// Names a pull request by itself, as for a page about it: one from a
    /// fork can have a branch with the name of another here, and one that is
    /// finished a branch that went on to other work. What the person did with
    /// it is also found from the board, as long as [`Self::of`] names it there.
    pub fn of_pull_request(address: String, head_branch: &str) -> Self {
        Self {
            project: PathBuf::new(),
            key: ItemKey::Branch(head_branch.to_owned()),
            pull_request: Some(address),
        }
    }

    /// Names `item`. A branch whose pull request is finished shows it until
    /// another is opened, though what was committed or changed there since is
    /// other work and is named without it. To find what was left on the pull
    /// request it shows then, name that one by itself as well.
    pub fn of<S>(item: &cagents_repository::work::Item<S>) -> Self {
        let has_all = |pull_request: &&PullRequest| {
            (item.head.is_none() || pull_request.contains_local_head)
                && match &item.dirty {
                    Some(dirty) => dirty.paths == 0,
                    // Nothing says whether a checkout that can't be read has changes.
                    None => item.worktree.is_none(),
                }
        };
        Self {
            project: item.project.clone(),
            key: item.key.clone(),
            pull_request: item
                .pull_request
                .as_ref()
                .filter(|pull_request| {
                    pull_request.state == PullRequestState::Open || has_all(pull_request)
                })
                .map(|pull_request| pull_request.url.clone()),
        }
    }
}

/// A request of `candidate.items.v1`. Each but [`Self::Waiting`] is answered
/// with the record of every item it names, in that order, as it is
/// afterwards. Any session can read them. The person writes, and so do agents
/// with Full approvals, in their own name; only the person has [`Self::Seen`]
/// an item.
///
/// A comment is known by its ID alone: changing or removing one works
/// whichever item it is filed under by now, and the records of several items
/// can have the same one, as when two projects show one pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemRequest {
    /// At most [`MAX_ITEMS`] items. Refused when their records don't
    /// fit in one reply, which takes thousands of comments; a single item's
    /// always do.
    Read { items: Vec<ItemRef> },
    /// The items that have comments that wait, on the board or not: a branch
    /// leaves it once its pull request is finished, with whatever is left on
    /// it. The answer has a record for each, with its [`ItemRecord::item`]
    /// and only the comments filed under exactly that, so a pull request that
    /// was named in several ways has several. It holds as many as fit; ask
    /// again `after` the last of them until none are left.
    Waiting {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<ItemRef>,
    },
    /// Keeps a comment. A repeated `id` with the same comment changes
    /// nothing, not even once it was reworded or removed, so a request whose
    /// answer was lost can be sent again.
    Comment {
        item: ItemRef,
        id: Uuid,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        place: Option<Place>,
        /// The full ID of the commit the item was at when the person said it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
    },
    /// Changes what a comment says. `revision` is the one the person saw;
    /// refused when it was changed since, unless to this very `text`.
    Reword {
        item: ItemRef,
        id: Uuid,
        revision: u32,
        text: String,
    },
    /// Takes a comment back, if `revision` is still what it says. One that is
    /// already gone stays gone.
    Remove {
        item: ItemRef,
        id: Uuid,
        revision: u32,
    },
    /// An agent was given these comments, to be sent once the message with
    /// them was accepted. One that was changed since its revision keeps
    /// waiting, as nobody was given what it says now, and one that an agent
    /// has already stays that one's. So it can be sent again. Answered with
    /// no records.
    Give {
        comments: Vec<GivenComment>,
        /// The chat or terminal that got them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<TerminalId>,
    },
    /// The person has seen the item, to be sent when they open it. Changes
    /// nothing when they looked at it later than this.
    Seen {
        item: ItemRef,
        /// The full ID of the commit they were shown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
        /// When they did, for a request that could not be sent at once. The
        /// daemon takes the time it arrives when this is absent or later.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_unix_ms: Option<u64>,
    },
}

impl ItemRequest {
    /// Whether asking twice does no more than asking once.
    pub fn only_reads(&self) -> bool {
        matches!(self, Self::Read { .. } | Self::Waiting { .. })
    }
}

/// What the person did with one item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemRecord {
    /// Which item this is, in an answer to [`ItemRequest::Waiting`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemRef>,
    /// Their last look, if they ever had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen: Option<Look>,
    /// Oldest first.
    pub comments: Vec<Comment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Look {
    pub at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub id: Uuid,
    pub at_unix_ms: u64,
    pub text: String,
    /// How often its text was changed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub revision: u32,
    /// Absent for a comment on the item as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<Place>,
    /// The full ID of the commit its item was at when it was left, if whoever
    /// left it knew. The item can hold other work since: a worktree can be
    /// used for something else, and a branch's name again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The agent whose words it has, in the session it wrote them in. Absent
    /// for the person's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<TerminalId>,
    /// The address of the pull request it is filed under. One left on a
    /// branch gets the first from it that was still open afterwards, once a
    /// poll finds that. It can be another than the item's: what still waits
    /// of an earlier one is shown with the branch.
    ///
    /// Addresses in answers are in lower case, whatever the request said.
    /// Compare them by [`PullRequestKey::canonical`].
    ///
    /// [`PullRequestKey::canonical`]: crate::github_identity::PullRequestKey::canonical
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<String>,
    /// The last time an agent was given it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub given: Option<Given>,
}

impl Comment {
    /// Whether no agent was given what it says now.
    pub fn waits(&self) -> bool {
        self.given
            .as_ref()
            .is_none_or(|given| given.revision != self.revision)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Given {
    /// What it said then; see [`Comment::revision`].
    pub revision: u32,
    pub at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<TerminalId>,
}

/// A comment as an agent was told it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenComment {
    pub id: Uuid,
    pub revision: u32,
}

fn is_zero(revision: &u32) -> bool {
    *revision == 0
}

/// What part of an item a comment is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Place {
    /// A file in its changes.
    File {
        /// The file by its path in the repository, or by the path it had when
        /// the change deletes it.
        path: PathBuf,
        /// Absent for a comment on the whole file.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<Lines>,
        /// The full ID of the head commit whose changes were shown. Absent for
        /// changes that were not committed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<String>,
    },
    /// A picture in its description.
    Picture {
        /// The address the description gives for it.
        address: String,
        /// What the description says it shows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// Absent for a comment on the whole picture.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spot: Option<Spot>,
    },
    /// A kind that was added later.
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lines {
    pub side: Side,
    /// The first line, counted from one.
    pub first: u32,
    /// The last line, which is also part of the comment.
    pub last: u32,
    /// What those lines said, so the comment still makes sense once they
    /// have moved or changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// A point on a picture, in percent of its width from the left and of its
/// height from the top.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spot {
    pub across: u8,
    pub down: u8,
}

/// Which side of a change a line number counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Old,
    New,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::{Dirty, Item};

    fn item(state: &str, contains_local_head: bool) -> Item {
        serde_json::from_value(serde_json::json!({
            "project": "/app/.git",
            "project_name": "app",
            "key": {"branch": "fix"},
            "branch": "fix",
            "worktree": null,
            "head": {"oid": "a", "committed_at_unix_ms": null},
            "comparison": null,
            "dirty": null,
            "pull_request": {
                "number": 7,
                "title": "Fix",
                "url": "https://github.com/me/app/pull/7",
                "state": state,
                "draft": false,
                "head_oid": "a",
                "contains_local_head": contains_local_head,
                "checks": null,
                "review": null,
                "updated_at": "2026-10-01T00:00:00Z"
            },
            "linear": null,
            "sessions": [],
            "last_activity": null,
            "error": null,
            "column": "in_progress",
            "derived": "in_progress",
            "pinned": false
        }))
        .unwrap()
    }

    /// Daemons and clients of other versions exchange these: a field can be
    /// added, but what is here keeps its name and meaning.
    #[test]
    fn requests_and_records_keep_their_json() {
        let id = Uuid::from_u128(1);
        let named = |key| ItemRef {
            project: "/app/.git".into(),
            key,
            pull_request: None,
        };
        let branch = || named(ItemKey::Branch("fix".into()));
        let branch_json = serde_json::json!({"project": "/app/.git", "key": {"branch": "fix"}});
        let id_json = "00000000-0000-0000-0000-000000000001";
        for (request, json) in [
            (
                ItemRequest::Read {
                    items: vec![
                        named(ItemKey::Worktree("/app/tree".into())),
                        ItemRef::of_pull_request("https://github.com/me/app/pull/7".into(), "fix"),
                    ],
                },
                serde_json::json!({"read": {"items": [
                    {"project": "/app/.git", "key": {"worktree": "/app/tree"}},
                    {
                        "project": "",
                        "key": {"branch": "fix"},
                        "pull_request": "https://github.com/me/app/pull/7"
                    },
                ]}}),
            ),
            (
                ItemRequest::Comment {
                    item: branch(),
                    id,
                    text: "Why?".into(),
                    place: Some(Place::File {
                        path: "a.rs".into(),
                        lines: Some(Lines {
                            side: Side::Old,
                            first: 1,
                            last: 2,
                            quote: None,
                        }),
                        commit: None,
                    }),
                    head: Some("abc".into()),
                },
                serde_json::json!({"comment": {
                    "item": branch_json,
                    "id": id_json,
                    "text": "Why?",
                    "place": {
                        "kind": "file",
                        "path": "a.rs",
                        "lines": {"side": "old", "first": 1, "last": 2}
                    },
                    "head": "abc"
                }}),
            ),
            (
                ItemRequest::Comment {
                    item: branch(),
                    id,
                    text: "Too tight".into(),
                    place: Some(Place::Picture {
                        address: "https://github.com/a.png".into(),
                        description: Some("After".into()),
                        spot: Some(Spot {
                            across: 62,
                            down: 30,
                        }),
                    }),
                    head: None,
                },
                serde_json::json!({"comment": {
                    "item": branch_json,
                    "id": id_json,
                    "text": "Too tight",
                    "place": {
                        "kind": "picture",
                        "address": "https://github.com/a.png",
                        "description": "After",
                        "spot": {"across": 62, "down": 30}
                    }
                }}),
            ),
            (
                ItemRequest::Reword {
                    item: branch(),
                    id,
                    revision: 1,
                    text: "Why now?".into(),
                },
                serde_json::json!({"reword": {
                    "item": branch_json, "id": id_json, "revision": 1, "text": "Why now?"
                }}),
            ),
            (
                ItemRequest::Remove {
                    item: branch(),
                    id,
                    revision: 0,
                },
                serde_json::json!({"remove": {
                    "item": branch_json, "id": id_json, "revision": 0
                }}),
            ),
            (
                ItemRequest::Give {
                    comments: vec![GivenComment { id, revision: 0 }],
                    session: Some(id.into()),
                },
                serde_json::json!({"give": {
                    "comments": [{"id": id_json, "revision": 0}],
                    "session": id_json
                }}),
            ),
            (
                ItemRequest::Waiting { after: None },
                serde_json::json!({"waiting": {}}),
            ),
            (
                ItemRequest::Waiting {
                    after: Some(branch()),
                },
                serde_json::json!({"waiting": {"after": branch_json}}),
            ),
            (
                ItemRequest::Seen {
                    item: branch(),
                    head: Some("abc".into()),
                    at_unix_ms: Some(5),
                },
                serde_json::json!({"seen": {
                    "item": branch_json, "head": "abc", "at_unix_ms": 5
                }}),
            ),
        ] {
            assert_eq!(serde_json::to_value(&request).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<ItemRequest>(json).unwrap(),
                request
            );
        }
        let agents = serde_json::json!({
            "id": id_json, "at_unix_ms": 5, "text": "Why?", "by": id_json,
        });
        let comment: Comment = serde_json::from_value(agents.clone()).unwrap();
        assert_eq!(comment.by, Some(id.into()));
        assert_eq!(serde_json::to_value(comment).unwrap(), agents);
        let later = serde_json::json!({
            "item": branch_json,
            "comments": [{
                "id": id_json,
                "at_unix_ms": 5,
                "text": "Why?",
                "revision": 2,
                "place": {"kind": "added_later", "any": [1]},
                "head": "abc",
                "pull_request": "https://github.com/me/app/pull/6",
                "given": {"revision": 1, "at_unix_ms": 6, "added_later": 1},
                "added_later": 1
            }],
            "added_later": {}
        });
        assert_eq!(
            serde_json::from_value::<ItemRecord>(later).unwrap(),
            ItemRecord {
                item: Some(branch()),
                seen: None,
                comments: vec![Comment {
                    id,
                    at_unix_ms: 5,
                    text: "Why?".into(),
                    revision: 2,
                    place: Some(Place::Other),
                    head: Some("abc".into()),
                    by: None,
                    pull_request: Some("https://github.com/me/app/pull/6".into()),
                    given: Some(Given {
                        revision: 1,
                        at_unix_ms: 6,
                        session: None,
                    }),
                }],
            }
        );
    }

    /// Work that goes on after that is finished is not in the pull request the board
    /// still shows, so a comment on it must not end up with that one.
    #[test]
    fn an_item_is_named_by_the_pull_request_its_work_is_in() {
        let named = |item: &Item| ItemRef::of(item).pull_request.is_some();
        assert!(named(&item("open", false)));
        for finished in ["closed", "merged"] {
            assert!(named(&item(finished, true)));
            assert!(!named(&item(finished, false)), "it has later commits");
        }
        let mut changed = item("merged", true);
        changed.dirty = Some(Dirty {
            paths: 1,
            ..Dirty::default()
        });
        assert!(!named(&changed), "it has later changes");
        changed.dirty = Some(Dirty::default());
        assert!(named(&changed));
        let mut elsewhere = item("merged", false);
        elsewhere.head = None;
        assert!(named(&elsewhere), "nothing of it is here");
        let mut unread = item("merged", true);
        unread.worktree = Some(crate::work::Worktree {
            path: "/app/tree".into(),
            primary: false,
            locked: false,
            created_at_unix_ms: None,
        });
        assert!(!named(&unread), "it may have later changes");
    }
}
