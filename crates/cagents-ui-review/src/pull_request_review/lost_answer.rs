//! Finding out from GitHub what became of a write whose answer was lost, so
//! that nobody has to go and look, and nothing is sent twice.

use super::*;
use crate::github::{
    Happened, PullRequestActivity, PullRequestComment, PullRequestConversation, ReviewDiffSide,
    ReviewEvent,
};
use jiff::{SignedDuration, Timestamp};

/// How long GitHub may take to finish, and to list, a write whose answer this
/// window no longer waits for.
const LISTED_WITHIN: Duration = Duration::from_secs(10);
/// The same of one that another window, or this one before it was closed, sent
/// and may still wait for.
const ANSWERED_WITHIN: Duration = Duration::from_secs(150);
/// How long after a read that failed the only other one is made.
const READ_AGAIN: Duration = Duration::from_secs(5);

/// How far this computer's clock and GitHub's may be apart while nothing is
/// wrong with either.
const CLOCKS_AGREE: SignedDuration = SignedDuration::from_secs(5);
/// What is older than this by GitHub's clock was there before, however wrong
/// this computer's clock is.
const CLOCKS_DIFFER: SignedDuration = SignedDuration::from_hours(24);

/// How soon after it was sent GitHub dates what it wrote.
const WRITTEN_WITHIN: SignedDuration = SignedDuration::from_secs(20);
/// The same at the latest. What says the same later was written anew.
const WRITTEN_BY: SignedDuration = SignedDuration::from_mins(10);

// Why GitHub doesn't tell, with the question that leaves.
const EDITED: &str =
    "You wrote something else there at the same moment. Is that this one, edited since?";
const ANOTHER: &str =
    "One of yours on GitHub says the same, but may be from another time. Is this one there?";
pub(super) const ELSEWHERE: &str =
    "You wrote the same elsewhere in that file around that time. Is this one there?";
const REVIEWED: &str =
    "Your review there has other words or another verdict. Is it the one you sent?";
const TOO_MANY: &str = "This pull request has more comments than can be read here. Is it there?";

/// Whether GitHub's `said` is what was sent as `body`, whatever became of the
/// room around it.
fn same(said: &str, body: &str) -> bool {
    discussion::same_text(said.trim(), body.trim())
}

/// The states a review submitted as `event` can have. One dismissed since was
/// there all the same.
fn answers(event: ReviewEvent) -> [&'static str; 2] {
    let submitted = match event {
        ReviewEvent::Approve => "APPROVED",
        ReviewEvent::Comment => "COMMENTED",
        ReviewEvent::RequestChanges => "CHANGES_REQUESTED",
    };
    [submitted, "DISMISSED"]
}

/// What to look for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Sought {
    /// A comment on the pull request itself.
    Comment {
        body: String,
    },
    /// A new thread on `path`, on a line of one of its sides unless it is on
    /// the whole file.
    Thread {
        path: String,
        on: Option<(ReviewDiffSide, u64)>,
        body: String,
    },
    Reply {
        thread: String,
        body: String,
    },
    Edit {
        comment: String,
        body: String,
    },
    Review {
        /// The pending one that was submitted, where that is known.
        id: Option<String>,
        event: ReviewEvent,
        body: String,
    },
    /// This comment is to be gone.
    Delete {
        comment: String,
    },
    /// This pending review is to be gone.
    Discard {
        review: String,
    },
    Resolve {
        thread: String,
        resolved: bool,
    },
}

impl Sought {
    /// The draft that says it, if one does.
    pub fn draft(&self) -> Option<cache::Sent> {
        match self {
            Self::Comment { .. } => Some(cache::Sent::Comment),
            Self::Review { body, .. } => (!body.trim().is_empty()).then_some(cache::Sent::Summary),
            Self::Thread { .. } | Self::Reply { .. } | Self::Edit { .. } => {
                Some(cache::Sent::Composer)
            }
            Self::Delete { .. } | Self::Discard { .. } | Self::Resolve { .. } => None,
        }
    }

    /// Whether `other` asks for the same, though only one of them may know
    /// which review it submits, and the line may have moved.
    pub fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Review { event, body, .. },
                Self::Review {
                    event: other_event,
                    body: other_body,
                    ..
                },
            ) => event == other_event && body == other_body,
            (
                Self::Thread { path, body, .. },
                Self::Thread {
                    path: other_path,
                    body: other_body,
                    ..
                },
            ) => path == other_path && body == other_body,
            _ => self == other,
        }
    }

    /// Whether `other`, which asks for the same, asks for it on another line.
    pub fn is_moved(&self, other: &Self) -> bool {
        matches!((self, other), (Self::Thread { on, .. }, Self::Thread { on: other, .. }) if on != other)
    }

    /// What `mutation` asks for, where none of the drafts says it.
    pub fn besides_drafts(mutation: &discussion::Mutation) -> Option<Self> {
        use discussion::Mutation;
        Some(match mutation {
            Mutation::Submit { request, .. } => Self::Review {
                id: request.review_id.clone(),
                event: request.event,
                body: request.body.clone(),
            },
            Mutation::Delete { comment } => Self::Delete {
                comment: comment.clone(),
            },
            Mutation::Discard { review_id } => Self::Discard {
                review: review_id.clone(),
            },
            Mutation::Resolve { thread, resolved } => Self::Resolve {
                thread: thread.clone(),
                resolved: *resolved,
            },
            Mutation::OnPullRequest { .. }
            | Mutation::Comment { .. }
            | Mutation::FileComment { .. }
            | Mutation::Reply { .. }
            | Mutation::Edit { .. } => return None,
        })
    }
}

/// What GitHub shows of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    There,
    Absent,
    /// GitHub was read, and doesn't tell, for this reason.
    Unclear(String),
    /// GitHub couldn't be read.
    Unread(String),
}

/// How far the looking is, while an answer is missing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum Lookup {
    /// It begins once the review has been read.
    #[default]
    Due,
    Looking,
    /// It begins again once the review has been.
    Unread(String),
    /// Only the person can tell.
    Unclear(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Search {
    pub key: PullRequestKey,
    pub sought: Sought,
    pub sending: cache::Sending,
}

/// A write that turned out not to be on GitHub. Should it turn up there after
/// all, it isn't sent again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Missed {
    pub search: Search,
    /// Whether the person said so, where GitHub didn't tell.
    pub told: bool,
}

/// What something the sender wrote is next to what was sent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Likeness {
    Same,
    /// It says the same, on another line.
    Elsewhere,
    Other,
}

impl Likeness {
    fn of(said: &str, body: &str) -> Self {
        if same(said, body) {
            Self::Same
        } else {
            Self::Other
        }
    }
}

impl Search {
    pub fn look(&self, api: &dyn GitHubReviewApi, cancellation: &CancellationToken) -> Found {
        let found = match &self.sought {
            Sought::Comment { .. } | Sought::Review { .. } => api
                .activity(&self.key, cancellation)
                .map(|activity| self.in_activity(&activity)),
            Sought::Discard { review } => {
                api.review_context(&self.key, cancellation).map(|context| {
                    match context.pending.filter(|pending| pending.id == *review) {
                        Some(_) => Found::Absent,
                        None => self.unless_hidden(Some(&context.viewer), Found::There),
                    }
                })
            }
            _ => api
                .conversation(&self.key, cancellation)
                .map(|conversation| self.in_conversation(&conversation)),
        };
        found.unwrap_or_else(|error| Found::Unread(error.reported_detail()))
    }

    fn in_activity(&self, activity: &PullRequestActivity) -> Found {
        // A review is one and the same before and after it is submitted,
        // which the person may have done elsewhere since.
        if let Sought::Review {
            id: Some(pending),
            event,
            body,
        } = &self.sought
        {
            let submitted = activity.entries.iter().find_map(|entry| match &entry.what {
                Happened::Reviewed {
                    id, state, body, ..
                } if id == pending => Some((state.0.as_str(), body)),
                _ => None,
            });
            if let Some((state, said)) = submitted {
                return if answers(*event).contains(&state) && same(said, body) {
                    Found::There
                } else {
                    Found::Unclear(REVIEWED.into())
                };
            }
        }
        let by_sender = (activity.entries.iter())
            .filter(|entry| entry.by.as_deref() == Some(self.sending.by.as_str()));
        let written = by_sender.filter_map(|entry| {
            let likeness = match (&self.sought, &entry.what) {
                (Sought::Comment { body }, Happened::Commented { body: said, .. }) => {
                    Likeness::of(said, body)
                }
                (
                    Sought::Review {
                        id: None,
                        event,
                        body,
                    },
                    Happened::Reviewed {
                        state, body: said, ..
                    },
                ) => {
                    if !answers(*event).contains(&state.0.as_str()) {
                        return None;
                    }
                    Likeness::of(said, body)
                }
                _ => return None,
            };
            Some((entry.at.as_str(), likeness))
        });
        // What was sent is newer than the first that was read. A commit says
        // when it was made, not when it was pushed.
        let whole = !activity.earlier
            || (activity.entries.iter())
                .find(|entry| !matches!(entry.what, Happened::Committed { .. }))
                .and_then(|first| first.at.parse::<Timestamp>().ok())
                .is_some_and(|first| first < self.sent_at() - CLOCKS_AGREE);
        self.judge(written, whole)
    }

    fn in_conversation(&self, conversation: &PullRequestConversation) -> Found {
        let threads = &conversation.threads;
        let every_thread = !conversation.threads_truncated;
        let every_comment = every_thread && threads.iter().all(|thread| !thread.truncated);
        let thread = |id: &str| threads.iter().find(|thread| thread.id == id);
        let comment = |id: &str| {
            (threads.iter().flat_map(|thread| &thread.comments))
                .find(|comment| comment.id.as_deref() == Some(id))
        };
        // `found`, since what was looked for isn't among what was read.
        let missing = |whole: bool, found: Found| {
            if whole {
                self.unless_hidden(conversation.viewer.as_deref(), found)
            } else {
                Found::Unclear(TOO_MANY.into())
            }
        };
        // Each with whether it is where this one went.
        let judge = |written: Vec<(&PullRequestComment, bool)>, body: &str, whole| {
            let by_sender = written.into_iter().filter(|(comment, _)| {
                (comment.author.as_ref()).is_some_and(|author| author.login == self.sending.by)
            });
            let written = by_sender.map(|(comment, here)| {
                let likeness = match Likeness::of(&comment.body, body) {
                    Likeness::Same if !here => Likeness::Elsewhere,
                    likeness => likeness,
                };
                (comment.created_at.as_str(), likeness)
            });
            match self.judge(written, whole) {
                Found::Absent => missing(true, Found::Absent),
                found => found,
            }
        };
        match &self.sought {
            Sought::Thread { path, on, body } => judge(
                (threads.iter())
                    .filter(|thread| thread.path == *path)
                    .filter_map(|thread| {
                        let here = match on {
                            Some((side, line)) => {
                                thread.side == *side && thread.line == Some(*line)
                            }
                            None => thread.line.is_none(),
                        };
                        Some((thread.comments.first()?, here))
                    })
                    .collect(),
                body,
                every_thread,
            ),
            Sought::Reply { thread: id, body } => match thread(id) {
                // The first is what it answers.
                Some(thread) => judge(
                    (thread.comments.iter().skip(1))
                        .map(|comment| (comment, true))
                        .collect(),
                    body,
                    !thread.truncated,
                ),
                None => missing(every_thread, Found::Absent),
            },
            Sought::Edit { comment: id, body } => match comment(id) {
                Some(comment) if same(&comment.body, body) => Found::There,
                Some(_) => Found::Absent,
                None => missing(every_comment, Found::Absent),
            },
            Sought::Delete { comment: id } => match comment(id) {
                Some(_) => Found::Absent,
                None => missing(every_comment, Found::There),
            },
            Sought::Resolve {
                thread: id,
                resolved,
            } => match thread(id) {
                Some(thread) if thread.resolved == *resolved => Found::There,
                Some(_) => Found::Absent,
                None => missing(every_thread, Found::Absent),
            },
            Sought::Comment { .. } | Sought::Review { .. } | Sought::Discard { .. } => {
                unreachable!("found elsewhere")
            }
        }
    }

    /// `found`, which rests on something not being there, unless it may only
    /// be pending: GitHub shows that to nobody but who wrote it.
    fn unless_hidden(&self, viewer: Option<&str>, found: Found) -> Found {
        let by = &self.sending.by;
        match viewer.filter(|viewer| viewer != by) {
            Some(viewer) => Found::Unclear(format!(
                "{by} sent it, and you’re signed in to GitHub as {viewer} now, who can’t see what {by} hasn’t submitted yet. Is it there?"
            )),
            None => found,
        }
    }

    /// When it was sent, or long before if that isn't known.
    fn sent_at(&self) -> Timestamp {
        if self.sending.undated {
            return Timestamp::UNIX_EPOCH;
        }
        i64::try_from(self.sending.at_ms)
            .ok()
            .and_then(|at| Timestamp::from_millisecond(at).ok())
            .unwrap_or(Timestamp::MAX)
    }

    /// What the sender wrote there tells of the one sent: when each was
    /// written, and what it says. `whole` is whether every one it can be was
    /// read.
    fn judge<'a>(&self, written: impl Iterator<Item = (&'a str, Likeness)>, whole: bool) -> Found {
        let sent = self.sent_at();
        let (mut another, mut elsewhere, mut edited) = (false, false, false);
        for (at, likeness) in written {
            let at = at.parse::<Timestamp>().ok();
            let since = at.map(|at| at.duration_since(sent));
            let soon = |until| since.is_none_or(|since| (-CLOCKS_AGREE..=until).contains(&since));
            match likeness {
                Likeness::Same if since.is_some() && soon(WRITTEN_BY) => return Found::There,
                Likeness::Same => another |= since.is_none_or(|since| since >= -CLOCKS_DIFFER),
                // It may have moved with the code since.
                Likeness::Elsewhere => elsewhere |= self.sending.undated || soon(WRITTEN_BY),
                Likeness::Other => edited |= since.is_some() && soon(WRITTEN_WITHIN),
            }
        }
        if another {
            Found::Unclear(ANOTHER.into())
        } else if elsewhere {
            Found::Unclear(ELSEWHERE.into())
        } else if edited {
            Found::Unclear(EDITED.into())
        } else if whole {
            Found::Absent
        } else {
            Found::Unclear(TOO_MANY.into())
        }
    }

    /// How long from now it may still turn up. `here` is whether this window
    /// sent it, and so knows that nothing waits for its answer any more.
    pub fn may_turn_up_for(&self, here: bool) -> Duration {
        if here {
            return LISTED_WITHIN;
        }
        let since = crate::live_read::now_ms().saturating_sub(self.sending.at_ms);
        ANSWERED_WITHIN.saturating_sub(Duration::from_millis(since))
    }
}

/// Reads GitHub for what was sent: once, and once more if that doesn't show it
/// and it may turn up within `turns_up`, or if GitHub couldn't be read or
/// didn't settle it. Each of these has it read again only once.
pub(super) async fn search(
    search: Search,
    turns_up: Duration,
    api: Arc<dyn GitHubReviewApi>,
    cancellation: CancellationToken,
) -> Found {
    let search = Arc::new(search);
    let look = || {
        let (search, api, cancellation) =
            (Arc::clone(&search), Arc::clone(&api), cancellation.clone());
        async move {
            tokio::task::spawn_blocking(move || search.look(api.as_ref(), &cancellation))
                .await
                .unwrap_or_else(|error| Found::Unread(error.to_string()))
        }
    };
    let started = tokio::time::Instant::now();
    let (mut unread, mut unclear) = (false, false);
    loop {
        let found = look().await;
        let left = turns_up.saturating_sub(started.elapsed());
        // The person waits for these two, who can do something about them.
        let soon = left.min(LISTED_WITHIN);
        let wait = match &found {
            Found::Unread(_) if !std::mem::replace(&mut unread, true) => soon.max(READ_AGAIN),
            Found::Unclear(_) if !std::mem::replace(&mut unclear, true) => soon,
            Found::Absent => left,
            _ => return found,
        };
        if wait.is_zero() {
            return found;
        }
        tokio::time::sleep(wait).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{ActivityEntry, GitHubActor, PullRequestReviewThread, RemoteValue};

    const SENT: &str = "2026-01-10T12:00:00Z";

    fn search(sought: Sought) -> Search {
        let sent: Timestamp = SENT.parse().unwrap();
        Search {
            key: PullRequestKey::new(
                GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
                1,
            )
            .unwrap(),
            sought,
            sending: cache::Sending {
                by: "ann".into(),
                at_ms: sent.as_millisecond().cast_unsigned(),
                undated: false,
            },
        }
    }

    fn comment(id: &str, by: &str, at: &str, body: &str) -> PullRequestComment {
        PullRequestComment {
            id: Some(id.into()),
            author: Some(GitHubActor {
                login: by.into(),
                name: None,
                is_bot: false,
            }),
            body: body.into(),
            created_at: at.into(),
            url: "https://github.com/owner/repo/pull/1#discussion_r1"
                .parse()
                .unwrap(),
            viewer_did_author: true,
            viewer_can_update: true,
            viewer_can_delete: true,
            comment_state: Some(RemoteValue("SUBMITTED".into())),
        }
    }

    /// One thread on `a.rs`, as `viewer` reads it.
    fn read(viewer: &str, comments: Vec<PullRequestComment>) -> PullRequestConversation {
        PullRequestConversation {
            viewer: Some(viewer.into()),
            threads: vec![PullRequestReviewThread {
                id: "thread".into(),
                path: "a.rs".into(),
                line: Some(7),
                start_line: None,
                side: ReviewDiffSide::Right,
                start_side: None,
                outdated: false,
                resolved: false,
                collapsed: false,
                viewer_can_resolve: true,
                viewer_can_unresolve: false,
                comments,
                truncated: false,
            }],
            ..Default::default()
        }
    }

    fn unclear(found: &Found) -> bool {
        matches!(found, Found::Unclear(_))
    }

    fn thread(path: &str) -> Search {
        search(Sought::Thread {
            path: path.into(),
            on: Some((ReviewDiffSide::Right, 7)),
            body: "Why?".into(),
        })
    }

    /// The same words posted before, on purpose, are not the ones sent now.
    /// Where the clocks leave that open nobody is told either.
    #[test]
    fn the_same_text_counts_by_when_it_was_written() {
        let look = |at, body| {
            thread("a.rs").in_conversation(&read("ann", vec![comment("c", "ann", at, body)]))
        };
        assert_eq!(look("2026-01-10T12:00:01Z", "Why?\r\n"), Found::There);
        assert_eq!(look("2026-01-10T11:59:57Z", "Why?"), Found::There);
        assert_eq!(look("2026-01-08T12:00:00Z", "Why?"), Found::Absent);
        assert!(unclear(&look("2026-01-10T11:00:00Z", "Why?")));
        assert!(unclear(&look("sometime", "Why?")));
        // Something else of the sender's from that very moment may be it.
        assert!(unclear(&look("2026-01-10T12:00:01Z", "Why, though?")));
        assert_eq!(look("2026-01-10T12:05:00Z", "Why not?"), Found::Absent);
        // Written anew on purpose, maybe, or by hand after this one was lost.
        assert!(unclear(&look("2026-01-10T13:00:00Z", "Why?")));
    }

    /// An older version kept only that it was sent by then.
    #[test]
    fn a_write_that_is_not_dated_is_never_taken_for_another() {
        let look = |at, body| {
            let mut undated = thread("a.rs");
            undated.sending.undated = true;
            undated.in_conversation(&read("ann", vec![comment("c", "ann", at, body)]))
        };
        for at in ["2025-12-01T12:00:00Z", "2026-01-10T12:00:01Z"] {
            assert!(unclear(&look(at, "Why?")));
            assert_eq!(look(at, "Why not?"), Found::Absent);
        }
    }

    #[test]
    fn the_same_text_on_another_line_is_asked_about() {
        let look = |at| {
            let mut there = read("ann", vec![comment("c", "ann", at, "Why?")]);
            there.threads[0].line = Some(9);
            thread("a.rs").in_conversation(&there)
        };
        assert!(unclear(&look("2026-01-10T12:00:01Z")));
        assert_eq!(look("2026-01-10T11:00:00Z"), Found::Absent);
    }

    /// GitHub puts a single comment in a review of its own, without words.
    #[test]
    fn a_submitted_review_is_known_by_its_own_name() {
        let happened = |id: &str, at: &str| ActivityEntry {
            by: Some("ann".into()),
            at: at.into(),
            what: Happened::Reviewed {
                id: id.into(),
                state: RemoteValue("COMMENTED".into()),
                body: String::new(),
                url: "https://github.com/owner/repo/pull/1#pullrequestreview-1".into(),
                comments: 1,
                hidden: false,
            },
        };
        let pending = search(Sought::Review {
            id: Some("pending".into()),
            event: ReviewEvent::Comment,
            body: String::new(),
        });
        let mut activity = PullRequestActivity {
            head_oid: "a".repeat(40),
            labels: Vec::new(),
            assignees: Vec::new(),
            milestone: None,
            reviewers: Vec::new(),
            closes: Vec::new(),
            checks: Vec::new(),
            unlisted_checks: 0,
            entries: vec![happened("another", "2026-01-10T12:00:01Z")],
            earlier: false,
        };
        assert_eq!(pending.in_activity(&activity), Found::Absent);
        (activity.entries).push(happened("pending", "2026-01-10T12:00:02Z"));
        assert_eq!(pending.in_activity(&activity), Found::There);
        // Submitted on GitHub with other words, its own stay here.
        let reworded = search(Sought::Review {
            id: Some("pending".into()),
            event: ReviewEvent::Comment,
            body: "Two things.".into(),
        });
        assert!(unclear(&reworded.in_activity(&activity)));

        // A commit made long before it was pushed says nothing of what was
        // left out before it.
        let comment = search(Sought::Comment {
            body: "Why?".into(),
        });
        activity.earlier = true;
        activity.entries[0].at = "2026-01-10T12:30:00Z".into();
        activity.entries.truncate(1);
        let committed = Happened::Committed {
            oid: "b".repeat(40),
            headline: "Start".into(),
        };
        (activity.entries).insert(
            0,
            ActivityEntry {
                what: committed,
                ..happened("", "2026-01-01T00:00:00Z")
            },
        );
        assert!(unclear(&comment.in_activity(&activity)));
    }

    #[test]
    fn a_comment_counts_by_who_wrote_it_and_where() {
        let at = "2026-01-10T12:00:01Z";
        let mine = read("ann", vec![comment("c", "ann", at, "Why?")]);
        assert_eq!(thread("b.rs").in_conversation(&mine), Found::Absent);
        let anothers = read("ann", vec![comment("c", "bob", at, "Why?")]);
        assert_eq!(thread("a.rs").in_conversation(&anothers), Found::Absent);

        let reply = search(Sought::Reply {
            thread: "thread".into(),
            body: "Why?".into(),
        });
        assert_eq!(
            reply.in_conversation(&mine),
            Found::Absent,
            "it's what was answered"
        );
        let answered = read(
            "ann",
            vec![
                comment("c", "bob", at, "Because."),
                comment("d", "ann", at, "Why?"),
            ],
        );
        assert_eq!(reply.in_conversation(&answered), Found::There);
    }

    /// Nothing is said to be missing that may only be out of sight.
    #[test]
    fn what_may_be_out_of_sight_is_not_called_missing() {
        // Signed in as somebody else since.
        let empty = read("bob", Vec::new());
        assert!(unclear(&thread("a.rs").in_conversation(&empty)));
        let there = read(
            "bob",
            vec![comment("c", "ann", "2026-01-10T12:00:01Z", "Why?")],
        );
        assert_eq!(thread("a.rs").in_conversation(&there), Found::There);

        let mut partly = read("ann", Vec::new());
        partly.threads_truncated = true;
        assert!(unclear(&thread("a.rs").in_conversation(&partly)));
    }

    #[test]
    fn a_change_to_what_was_there_is_read_off_it() {
        let conversation = read(
            "ann",
            vec![comment("c", "ann", "2026-01-01T00:00:00Z", "New words")],
        );
        let look = |sought| search(sought).in_conversation(&conversation);
        let edit = |comment: &str, body: &str| Sought::Edit {
            comment: comment.into(),
            body: body.into(),
        };
        assert_eq!(look(edit("c", "New words")), Found::There);
        assert_eq!(look(edit("c", "Newer words")), Found::Absent);
        let delete = |comment: &str| Sought::Delete {
            comment: comment.into(),
        };
        assert_eq!(look(delete("c")), Found::Absent);
        assert_eq!(look(delete("gone")), Found::There);
        let resolve = |resolved| Sought::Resolve {
            thread: "thread".into(),
            resolved,
        };
        assert_eq!(look(resolve(false)), Found::There);
        assert_eq!(look(resolve(true)), Found::Absent);
    }
}
