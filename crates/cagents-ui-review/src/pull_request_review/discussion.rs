//! Immutable review operations and their last-moment authority checks.
//!
//! UI generations fence responses; this layer also rechecks the repository,
//! viewer and exact diff head before any write crosses the GitHub boundary.

use super::*;
use crate::github::{
    AddReviewThreadRequest, PendingReview, PullRequestConversation, ReplyToThreadRequest,
    ReviewDiffSide, ReviewEvent, ReviewThreadSubject, SubmitReviewRequest,
};

pub use cagents::review_cache::Anchor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mutation {
    /// A comment on the pull request itself, outside any review.
    OnPullRequest {
        body: String,
    },
    Comment {
        anchor: Anchor,
        body: String,
        single: bool,
    },
    /// A thread on the file as a whole rather than any line of its diff.
    FileComment {
        path: String,
        body: String,
        single: bool,
    },
    Reply {
        thread: String,
        body: String,
        add_to_review: bool,
    },
    Discard {
        review_id: String,
    },
    Edit {
        comment: String,
        /// The comment's text as the person last saw it, if that is known.
        original: Option<String>,
        body: String,
    },
    Delete {
        comment: String,
    },
    Resolve {
        thread: String,
        resolved: bool,
    },
    Submit {
        request: SubmitReviewRequest,
        comments: Vec<PendingComment>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingComment {
    id: String,
    body: String,
    path: String,
    side: ReviewDiffSide,
    line: Option<u64>,
    start_line: Option<u64>,
    start_side: Option<ReviewDiffSide>,
}

pub fn pending_snapshot(
    conversation: &PullRequestConversation,
    pending: Option<&PendingReview>,
) -> Result<Vec<PendingComment>, Outcome> {
    let expected = pending.map_or(0, |review| review.comment_count);
    if expected == 0 {
        return Ok(Vec::new());
    }
    // The exact pending-review count and unique IDs below prove whether its
    // comments are complete, independent of unrelated conversation page caps.
    let mut comments = Vec::new();
    for thread in &conversation.threads {
        for comment in &thread.comments {
            if !comment.viewer_did_author || !comment.is_pending() {
                continue;
            }
            let id = comment.id.clone().ok_or_else(|| {
                Outcome::Refused(
                    "GitHub hasn't confirmed a pending comment yet, so nothing was submitted. Check the updated review, then submit again.".into(),
                )
            })?;
            comments.push(PendingComment {
                id,
                body: comment.body.clone(),
                path: thread.path.clone(),
                side: thread.side,
                line: thread.line,
                start_line: thread.start_line,
                start_side: thread.start_side,
            });
        }
    }
    // Reading again would find no more of them.
    if (comments.len() as u64) < expected
        && (conversation.threads_truncated
            || conversation.threads.iter().any(|thread| thread.truncated))
    {
        return Err(Outcome::Refused(
            "This pull request has more comments than can be read here, some of your pending ones among them, so nothing was submitted. Submit the review on GitHub.".into(),
        ));
    }
    comments.sort_by(|a, b| a.id.cmp(&b.id));
    if comments.len() as u64 != expected || comments.windows(2).any(|pair| pair[0].id == pair[1].id)
    {
        return Err(Outcome::Refused(
            "The pending comment list changed or was incomplete, so nothing was submitted. Check the updated review, then submit again.".into(),
        ));
    }
    Ok(comments)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Authority {
    pub target: ReviewTarget,
    pub context: ReviewContext,
    pub merge_base: Option<Oid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    /// The app sent nothing, or can tell that it didn't arrive.
    Refused(String),
    /// GitHub answered that it won't do it.
    Declined(String),
    /// GitHub was never asked, because the draft couldn't first be saved as
    /// being sent: another window may have sent it.
    Unsent(String),
    /// GitHub was never asked, because what was sent before may be there, for
    /// this reason. Only the person can tell.
    Unclear(String),
    /// A write may have crossed the process boundary. Never automatically
    /// resend it; the UI must reconcile the pending review first.
    Unknown(String),
}

fn outcome<T>(
    result: Result<ReviewMutationOutcome<T>, crate::github::GitHubError>,
) -> Result<T, Outcome> {
    match result {
        Ok(ReviewMutationOutcome::Applied(value)) => Ok(value),
        Ok(ReviewMutationOutcome::NotApplied { failure }) if failure.started => {
            Err(Outcome::Declined(failure.to_string()))
        }
        Ok(ReviewMutationOutcome::NotApplied { failure }) => {
            Err(Outcome::Refused(failure.to_string()))
        }
        Ok(ReviewMutationOutcome::OutcomeUnknown { failure }) => {
            Err(Outcome::Unknown(failure.to_string()))
        }
        Err(error) => Err(Outcome::Refused(error.to_string())),
    }
}

pub(super) fn same_identity(
    expected: &ReviewContext,
    current: &ReviewContext,
) -> Result<(), Outcome> {
    if expected.pull_request_id != current.pull_request_id || expected.viewer != current.viewer {
        return Err(Outcome::Refused(
            "The pull request or signed-in account changed. Check the updated review, then try again."
                .into(),
        ));
    }
    Ok(())
}
fn same_authority(expected: &ReviewContext, current: &ReviewContext) -> Result<(), Outcome> {
    same_identity(expected, current)?;
    if expected.head_oid != current.head_oid || expected.base_oid != current.base_oid {
        return Err(Outcome::Refused(
            "The diff revision changed. Check the updated review, then try again.".into(),
        ));
    }
    Ok(())
}
fn mutation_authority(
    expected: &ReviewContext,
    current: &ReviewContext,
    mutation: &Mutation,
) -> Result<(), Outcome> {
    same_identity(expected, current)?;
    match mutation {
        Mutation::Submit { .. } if expected.head_oid != current.head_oid => Err(Outcome::Refused(
            "New commits were pushed. Check them, then submit again.".into(),
        )),
        Mutation::Comment { .. } | Mutation::FileComment { .. } if expected.head_oid != current.head_oid => {
            Err(Outcome::Refused("The pull request changed. Your draft is kept; bring it up to the latest changes before posting.".into()))
        }
        _ => Ok(()),
    }
}

/// Why a comment cannot join a pending review of an older head.
pub const OLD_HEAD_REVIEW: &str = "Your pending review is on an older commit, so nothing was added to it. Submit or discard it from Finish review to start one on this head, or comment now.";

/// Why an edit isn't saved over text the person hasn't seen.
pub const CHANGED_ELSEWHERE: &str = "This comment was changed on GitHub since you started. Your text is still here; read the comment above it, then save again.";

/// Whether two texts of a comment say the same. GitHub's own page ends lines
/// with CRLF.
pub(super) fn same_text(a: &str, b: &str) -> bool {
    a.trim_end().lines().eq(b.trim_end().lines())
}

/// The commit a submission is for: the pending review's own, which a push
/// leaves behind, or else the head.
pub(super) fn submitted_commit(context: &ReviewContext) -> &str {
    (context.pending.as_ref())
        .and_then(|pending| pending.commit_oid.as_deref())
        .unwrap_or(&context.head_oid)
}

fn pending_review(
    api: &dyn GitHubReviewApi,
    repository: &GitHubRepoKey,
    context: &ReviewContext,
    cancellation: &CancellationToken,
) -> Result<PendingReview, Outcome> {
    let pending = match &context.pending {
        Some(pending) => pending.clone(),
        None => outcome(api.start_review(
            repository,
            &context.pull_request_id,
            &context.head_oid,
            cancellation,
        ))?,
    };
    if pending.commit_oid.as_deref() != Some(context.head_oid.as_str()) {
        return Err(Outcome::Refused(OLD_HEAD_REVIEW.into()));
    }
    Ok(pending)
}

/// Called only on the blocking pool. The captured authority is also the text
/// rendered in the submission confirmation, rather than a mutable selection.
pub fn execute(
    api: &dyn GitHubReviewApi,
    git: &dyn crate::repository::PullRequestGit,
    authority: &Authority,
    mutation: &Mutation,
    cancellation: &CancellationToken,
) -> Outcome {
    let run = || -> Result<(), Outcome> {
        let (key, current) = verify_identity(api, git, authority, cancellation)?;
        mutation_authority(&authority.context, &current, mutation)?;
        verify_anchor_base(api, &key, authority, &current, mutation, cancellation)?;
        let target = &authority.target;
        execute_current(
            api,
            &target.repository,
            &key,
            &current,
            &authority.context,
            mutation,
            cancellation,
        )
    };
    match run() {
        Ok(()) => Outcome::Applied,
        Err(result) => result,
    }
}

fn verify_anchor_base(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    authority: &Authority,
    current: &ReviewContext,
    mutation: &Mutation,
    cancellation: &CancellationToken,
) -> Result<(), Outcome> {
    if matches!(
        mutation,
        Mutation::Comment {
            anchor: Anchor {
                side: ReviewDiffSide::Left,
                ..
            },
            ..
        }
    ) && !same_merge_base(api, key, authority, current, cancellation)?
    {
        return Err(Outcome::Refused("The changes this comment was written on have moved. Your draft is kept; bring it up to the latest changes, then post it.".into()));
    }
    Ok(())
}

/// Whether the pull request still starts from the commit it did. The base
/// branch moving on by itself doesn't change that, and so not the diff;
/// giving the pull request another base usually does.
fn same_merge_base(
    api: &dyn GitHubReviewApi,
    key: &PullRequestKey,
    authority: &Authority,
    current: &ReviewContext,
    cancellation: &CancellationToken,
) -> Result<bool, Outcome> {
    if authority.context.base_oid == current.base_oid {
        return Ok(true);
    }
    let merge_base = api
        .review_merge_base(key, &current.base_oid, &current.head_oid, cancellation)
        .map_err(|error| Outcome::Refused(error.to_string()))?;
    Ok(authority
        .merge_base
        .as_ref()
        .is_some_and(|expected| expected.as_str() == merge_base))
}

/// Checks that the pull request, its diff and the account are the ones the
/// person saw.
pub(super) fn verify_authority(
    api: &dyn GitHubReviewApi,
    git: &dyn crate::repository::PullRequestGit,
    authority: &Authority,
    cancellation: &CancellationToken,
) -> Result<(PullRequestKey, ReviewContext), Outcome> {
    let (key, current) = verify_identity(api, git, authority, cancellation)?;
    if authority.context.head_oid != current.head_oid
        || !same_merge_base(api, &key, authority, &current, cancellation)?
    {
        same_authority(&authority.context, &current)?;
    }
    Ok((key, current))
}

fn verify_identity(
    api: &dyn GitHubReviewApi,
    git: &dyn crate::repository::PullRequestGit,
    authority: &Authority,
    cancellation: &CancellationToken,
) -> Result<(PullRequestKey, ReviewContext), Outcome> {
    if cancellation.is_cancelled() {
        return Err(Outcome::Refused(
            "The review was closed before sending.".into(),
        ));
    }
    let target = &authority.target;
    if git
        .matching_remote(&target.worktree, &target.repository, cancellation)
        .map_err(|error| Outcome::Refused(error.to_string()))?
        .is_none()
    {
        return Err(Outcome::Refused(
            "This worktree no longer points at the reviewed GitHub repository.".into(),
        ));
    }
    let key = PullRequestKey::new(target.repository.clone(), target.pull_request.number)
        .map_err(|error| Outcome::Refused(error.to_string()))?;
    let current = api
        .review_context(&key, cancellation)
        .map_err(|error| Outcome::Refused(error.to_string()))?;
    same_identity(&authority.context, &current)?;
    Ok((key, current))
}

fn execute_current(
    api: &dyn GitHubReviewApi,
    repository: &GitHubRepoKey,
    key: &PullRequestKey,
    current: &ReviewContext,
    expected: &ReviewContext,
    mutation: &Mutation,
    cancellation: &CancellationToken,
) -> Result<(), Outcome> {
    if cancellation.is_cancelled() {
        return Err(Outcome::Refused(
            "The review was closed before sending.".into(),
        ));
    }
    mutation_authority(expected, current, mutation)?;
    if let Mutation::OnPullRequest { body } = mutation {
        return outcome(api.add_comment(repository, &current.pull_request_id, body, cancellation));
    }
    if let Mutation::Discard { review_id } = mutation {
        if current.pending.as_ref().map(|p| &p.id) != Some(review_id)
            || expected.pending != current.pending
        {
            return Err(Outcome::Refused(
                "The pending review changed. Check the updated review, then discard it again."
                    .into(),
            ));
        }
        return outcome(api.discard_review(repository, review_id, cancellation));
    }
    if let Mutation::Submit { request, comments } = mutation {
        if request.event == ReviewEvent::Comment
            && request.body.trim().is_empty()
            && comments.is_empty()
        {
            return Err(Outcome::Refused("Write a review summary or add a pending comment before submitting a Comment review.".into()));
        }
        if request.pull_request_id != current.pull_request_id
            || request.commit_oid != submitted_commit(current)
            || request.review_id.as_deref()
                != current.pending.as_ref().map(|review| review.id.as_str())
            || expected.pending != current.pending
        {
            return Err(Outcome::Refused(
                "Your pending review changed. Check the updated review, then confirm its comments again."
                    .into(),
            ));
        }
        if current.viewer_is_author && request.event != ReviewEvent::Comment {
            return Err(Outcome::Refused("You can comment on your own pull request, but cannot approve it or request changes.".into()));
        }
        if current
            .pending
            .as_ref()
            .is_some_and(|pending| pending.comment_count > 0)
        {
            let conversation = api
                .conversation(key, cancellation)
                .map_err(|error| Outcome::Refused(error.to_string()))?;
            if pending_snapshot(&conversation, current.pending.as_ref())? != *comments {
                return Err(Outcome::Refused("Your pending comments changed after confirmation. Check them in the updated review, then submit.".into()));
            }
        } else if !comments.is_empty() {
            return Err(Outcome::Refused(
                "Your pending comments changed after confirmation.".into(),
            ));
        }
        return outcome(api.submit_review(repository, request, cancellation)).map(drop);
    }
    let thread = match mutation {
        Mutation::Comment { anchor, body, .. } => Some(AddReviewThreadRequest {
            review_id: "pending".into(),
            path: anchor.path.clone(),
            subject: ReviewThreadSubject::Lines {
                line: anchor.line,
                side: anchor.side,
                start_line: (anchor.start_line != anchor.line).then_some(anchor.start_line),
                start_side: (anchor.start_line != anchor.line).then_some(anchor.side),
            },
            body: body.clone(),
        }),
        Mutation::FileComment { path, body, .. } => Some(AddReviewThreadRequest {
            review_id: "pending".into(),
            path: path.clone(),
            subject: ReviewThreadSubject::File,
            body: body.clone(),
        }),
        _ => None,
    };
    if let Some(mut request) = thread {
        // Validate before creating a pending review, so a blank composer or
        // invalid range never leaves an empty remote draft behind.
        request
            .validate()
            .map_err(|error| Outcome::Refused(error.to_string()))?;
        let single = matches!(
            mutation,
            Mutation::Comment { single: true, .. } | Mutation::FileComment { single: true, .. }
        );
        if single {
            return outcome(api.add_single_review_thread(
                key,
                &current.head_oid,
                &request,
                cancellation,
            ))
            .map(drop);
        }
        request.review_id = pending_review(api, repository, current, cancellation)?.id;
        return outcome(api.add_review_thread(repository, &request, cancellation)).map(drop);
    }
    let conversation = api
        .conversation(key, cancellation)
        .map_err(|error| Outcome::Refused(error.to_string()))?;
    match mutation {
        Mutation::Reply {
            thread,
            body,
            add_to_review,
        } => {
            // One GitHub left out of a long list may still take an answer, which
            // GitHub then decides. The draft was begun on it in this pull
            // request, as this account: both were just checked again.
            if !conversation.threads_truncated
                && !conversation
                    .threads
                    .iter()
                    .any(|candidate| candidate.id == *thread)
            {
                return Err(Outcome::Refused(
                    "That review thread is no longer available.".into(),
                ));
            }
            let mut request = ReplyToThreadRequest {
                thread_id: thread.clone(),
                review_id: None,
                body: body.clone(),
            };
            request
                .validate()
                .map_err(|error| Outcome::Refused(error.to_string()))?;
            if *add_to_review {
                request.review_id =
                    Some(pending_review(api, repository, current, cancellation)?.id);
            }
            outcome(api.reply_to_thread(repository, &request, cancellation)).map(drop)
        }
        Mutation::Edit {
            comment,
            original,
            body,
        } => {
            let candidate = own_comment(&conversation, comment)?;
            if same_text(&candidate.body, body) {
                return Ok(());
            }
            if !candidate.viewer_can_update {
                return Err(Outcome::Refused(
                    "GitHub no longer permits editing that comment.".into(),
                ));
            }
            // A draft that doesn't say what it began from may only replace a
            // pending comment, which nobody but the person can have changed.
            let seen = (original.as_ref()).map_or(candidate.is_pending(), |original| {
                same_text(original, &candidate.body)
            });
            if !seen {
                return Err(Outcome::Refused(CHANGED_ELSEWHERE.into()));
            }
            outcome(api.update_comment(repository, comment, body, cancellation)).map(drop)
        }
        Mutation::Delete { comment } => {
            let candidate = own_pending_comment(&conversation, comment)?;
            if !candidate.viewer_can_delete {
                return Err(Outcome::Refused(
                    "GitHub no longer permits deleting that comment.".into(),
                ));
            }
            outcome(api.delete_comment(repository, comment, cancellation))
        }
        Mutation::Resolve { thread, resolved } => {
            let candidate = conversation
                .threads
                .iter()
                .find(|candidate| candidate.id == *thread)
                .ok_or_else(|| {
                    Outcome::Refused("That review thread is no longer available.".into())
                })?;
            if (*resolved && !candidate.viewer_can_resolve)
                || (!*resolved && !candidate.viewer_can_unresolve)
            {
                return Err(Outcome::Refused(
                    "GitHub no longer permits changing this thread's resolution.".into(),
                ));
            }
            outcome(api.set_thread_resolved(repository, thread, *resolved, cancellation))
        }
        Mutation::OnPullRequest { .. }
        | Mutation::Comment { .. }
        | Mutation::FileComment { .. }
        | Mutation::Submit { .. }
        | Mutation::Discard { .. } => {
            unreachable!()
        }
    }
}

fn own_comment<'a>(
    conversation: &'a PullRequestConversation,
    id: &str,
) -> Result<&'a crate::github::PullRequestComment, Outcome> {
    let refused = |why: &str| Err(Outcome::Refused(why.into()));
    let mut comments = (conversation.threads.iter()).flat_map(|thread| &thread.comments);
    match comments.find(|comment| comment.id.as_deref() == Some(id)) {
        Some(comment) if comment.viewer_did_author => Ok(comment),
        Some(_) => refused("Only your own comments can be changed here."),
        None if conversation.threads_truncated
            || conversation.threads.iter().any(|thread| thread.truncated) =>
        {
            refused(
                "GitHub didn’t return this comment, so it can’t be checked that it is still yours to change.",
            )
        }
        None => refused("That comment is no longer on GitHub."),
    }
}

fn own_pending_comment<'a>(
    conversation: &'a PullRequestConversation,
    id: &str,
) -> Result<&'a crate::github::PullRequestComment, Outcome> {
    let comment = own_comment(conversation, id)?;
    if !comment.is_pending() {
        return Err(Outcome::Refused(
            "Only your own pending comments can be deleted here.".into(),
        ));
    }
    Ok(comment)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> ReviewContext {
        ReviewContext {
            pull_request_id: "PR_1".into(),
            head_oid: "a".repeat(40),
            base_oid: "b".repeat(40),
            viewer: "reviewer".into(),
            viewer_is_author: false,
            pending: Some(PendingReview {
                id: "REVIEW_1".into(),
                comment_count: 2,
                commit_oid: Some("a".repeat(40)),
            }),
        }
    }
    fn repository() -> GitHubRepoKey {
        GitHubRepoKey {
            host: "github.com".into(),
            port: None,
            owner: "owner".into(),
            name: "repo".into(),
        }
    }

    #[test]
    fn left_anchor_accepts_unrelated_base_move_but_refuses_a_new_merge_base() {
        let api = ScriptedApi::new();
        let expected = context();
        let mut current = expected.clone();
        current.base_oid = "c".repeat(40);
        let base = "b".repeat(40);
        *api.merge_base.lock().unwrap() = Some(base.clone());
        let target = super::super::test_support::target(1);
        let key = PullRequestKey::new(target.repository.clone(), 1).unwrap();
        let authority = Authority {
            target,
            context: expected,
            merge_base: Some(Oid::parse(&base).unwrap()),
        };
        let mutation = Mutation::Comment {
            anchor: Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Left,
                start_line: 1,
                line: 1,
            },
            body: "Anchored".into(),
            single: false,
        };
        assert_eq!(
            verify_anchor_base(
                &api,
                &key,
                &authority,
                &current,
                &mutation,
                &CancellationToken::new()
            ),
            Ok(())
        );
        *api.merge_base.lock().unwrap() = Some("d".repeat(40));
        assert!(matches!(
            verify_anchor_base(
                &api,
                &key,
                &authority,
                &current,
                &mutation,
                &CancellationToken::new()
            ),
            Err(Outcome::Refused(_))
        ));
    }

    #[test]
    fn only_github_declines_a_write() {
        use crate::process::{ProcessFailure, ProcessFailureKind};
        let not_applied = |started| {
            outcome::<()>(Ok(ReviewMutationOutcome::NotApplied {
                failure: ProcessFailure {
                    kind: ProcessFailureKind::Exit,
                    program: "gh".into(),
                    exit_code: Some(1),
                    signal: None,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    message: "No.".into(),
                    started,
                },
            }))
        };
        assert!(matches!(not_applied(true), Err(Outcome::Declined(_))));
        assert!(matches!(not_applied(false), Err(Outcome::Refused(_))));
    }

    #[test]
    fn mutation_authority_uses_identity_for_existing_comments_and_head_for_new_anchors() {
        let expected = context();
        let mutations = [
            Mutation::Reply {
                thread: "thread".into(),
                body: "reply".into(),
                add_to_review: false,
            },
            Mutation::Resolve {
                thread: "thread".into(),
                resolved: true,
            },
            Mutation::Edit {
                comment: "comment".into(),
                original: Some("comment".into()),
                body: "edit".into(),
            },
            Mutation::Delete {
                comment: "comment".into(),
            },
        ];
        let line = Mutation::Comment {
            anchor: Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 1,
                line: 1,
            },
            body: "comment".into(),
            single: false,
        };
        let submission = Mutation::Submit {
            request: SubmitReviewRequest {
                pull_request_id: expected.pull_request_id.clone(),
                review_id: Some("REVIEW_1".into()),
                commit_oid: expected.head_oid.clone(),
                event: ReviewEvent::Approve,
                body: String::new(),
            },
            comments: Vec::new(),
        };
        for changed in ["base", "head", "viewer", "pr"] {
            let mut current = expected.clone();
            match changed {
                "base" => current.base_oid = "c".repeat(40),
                "head" => current.head_oid = "c".repeat(40),
                "viewer" => current.viewer = "other".into(),
                _ => current.pull_request_id = "PR_other".into(),
            }
            for mutation in &mutations {
                assert_eq!(
                    mutation_authority(&expected, &current, mutation).is_ok(),
                    matches!(changed, "base" | "head"),
                    "{changed}: {mutation:?}"
                );
            }
            for mutation in [&line, &submission] {
                assert_eq!(
                    mutation_authority(&expected, &current, mutation).is_ok(),
                    changed == "base",
                    "{changed}: {mutation:?}"
                );
            }
        }
    }
    #[test]
    fn immediate_reply_sends_no_review_id_after_head_and_base_move() {
        let api = ScriptedApi::new();
        let expected = context();
        let mut current = expected.clone();
        current.base_oid = "c".repeat(40);
        current.head_oid = "d".repeat(40);
        api.conversation
            .lock()
            .unwrap()
            .threads
            .push(crate::github::PullRequestReviewThread {
                id: "thread".into(),
                path: "file.rs".into(),
                line: Some(1),
                start_line: None,
                side: ReviewDiffSide::Right,
                start_side: None,
                outdated: true,
                resolved: false,
                collapsed: false,
                viewer_can_resolve: true,
                viewer_can_unresolve: false,
                comments: vec![],
                truncated: false,
            });
        let repo = repository();
        assert_eq!(
            execute_current(
                &api,
                &repo,
                &PullRequestKey::new(repo.clone(), 1).unwrap(),
                &current,
                &expected,
                &Mutation::Reply {
                    thread: "thread".into(),
                    body: "Visible immediately".into(),
                    add_to_review: false
                },
                &CancellationToken::new()
            ),
            Ok(())
        );
        let replies = api.replies.lock().unwrap();
        assert_eq!(replies.len(), 1);
        assert!(replies[0].review_id.is_none());
    }
    /// GitHub returns only so many discussions. An answer to another one goes
    /// out, while an edit needs to know whose comment it changes.
    #[test]
    fn a_discussion_github_left_out_can_be_answered_but_not_edited() {
        let repo = repository();
        let key = PullRequestKey::new(repo.clone(), 1).unwrap();
        let current = context();
        let mut other = current.clone();
        other.viewer = "another".into();
        let reply = |add_to_review| Mutation::Reply {
            thread: "thread".into(),
            body: "Agreed".into(),
            add_to_review,
        };
        let edit = Mutation::Edit {
            comment: "comment".into(),
            original: Some("Why?".into()),
            body: "Agreed".into(),
        };
        let send = |api: &ScriptedApi, expected: &ReviewContext, mutation: &Mutation| {
            execute_current(
                api,
                &repo,
                &key,
                &current,
                expected,
                mutation,
                &CancellationToken::new(),
            )
        };

        // Every one was returned, so this one is gone.
        let api = ScriptedApi::new();
        assert!(matches!(
            send(&api, &current, &reply(false)),
            Err(Outcome::Refused(_))
        ));
        assert!(api.replies.lock().unwrap().is_empty());

        api.conversation.lock().unwrap().threads_truncated = true;
        for (add_to_review, review) in [(false, None), (true, Some("REVIEW_1"))] {
            assert_eq!(send(&api, &current, &reply(add_to_review)), Ok(()));
            let sent = api.replies.lock().unwrap().pop().unwrap();
            assert_eq!(sent.thread_id, "thread");
            assert_eq!(sent.review_id.as_deref(), review);
        }
        assert!(matches!(
            send(&api, &other, &reply(false)),
            Err(Outcome::Refused(_))
        ));
        assert!(api.replies.lock().unwrap().is_empty());

        let Err(Outcome::Refused(why)) = send(&api, &current, &edit) else {
            panic!("whose comment it is isn't known");
        };
        assert!(why.contains("GitHub didn’t return"), "{why}");
        assert!(api.updates.lock().unwrap().is_empty());
    }

    /// The viewer's published comment, "Rename this".
    fn published() -> PullRequestConversation {
        let comment = serde_json::from_value(serde_json::json!({
            "id":"comment", "author":{"login":"reviewer"}, "body":"Rename this", "createdAt":"2026-09-01T00:00:00Z",
            "url":"https://github.com/owner/repo/pull/1#comment", "viewerDidAuthor":true, "viewerCanUpdate":true,
            "commentState":"SUBMITTED"
        })).unwrap();
        PullRequestConversation {
            threads: vec![crate::github::PullRequestReviewThread {
                id: "thread".into(),
                path: "file.rs".into(),
                line: Some(7),
                start_line: None,
                side: ReviewDiffSide::Right,
                start_side: None,
                outdated: false,
                resolved: false,
                collapsed: false,
                viewer_can_resolve: true,
                viewer_can_unresolve: false,
                comments: vec![comment],
                truncated: false,
            }],
            ..Default::default()
        }
    }

    /// What saving "Rename that", begun from `original`, comes to and sends.
    fn edit(
        conversation: PullRequestConversation,
        original: Option<&str>,
    ) -> (Result<(), Outcome>, Vec<(String, String)>) {
        let api = ScriptedApi::new();
        *api.conversation.lock().unwrap() = conversation;
        let repo = repository();
        let result = execute_current(
            &api,
            &repo,
            &PullRequestKey::new(repo.clone(), 1).unwrap(),
            &context(),
            &context(),
            &Mutation::Edit {
                comment: "comment".into(),
                original: original.map(str::to_owned),
                body: "Rename that".into(),
            },
            &CancellationToken::new(),
        );
        let sent = std::mem::take(&mut *api.updates.lock().unwrap());
        (result, sent)
    }

    #[test]
    fn an_edit_changes_the_persons_own_published_comment() {
        let sent = vec![("comment".to_owned(), "Rename that".to_owned())];
        assert_eq!(edit(published(), Some("Rename this")), (Ok(()), sent));

        let mut there = published();
        there.threads[0].comments[0].body = "Rename that\r\n".into();
        assert_eq!(edit(there, Some("Rename this")), (Ok(()), Vec::new()));
    }

    #[test]
    fn an_edit_is_refused_when_the_comment_changed_or_went_elsewhere() {
        let with = |change: &dyn Fn(&mut crate::github::PullRequestComment)| {
            let mut conversation = published();
            change(&mut conversation.threads[0].comments[0]);
            conversation
        };
        let changed = with(&|comment| comment.body = "Rename both".into());
        for (conversation, original, why) in [
            (changed, Some("Rename this"), CHANGED_ELSEWHERE),
            // A draft an older version saved doesn't say what it began from.
            (published(), None, CHANGED_ELSEWHERE),
            (
                PullRequestConversation::default(),
                Some("Rename this"),
                "That comment is no longer on GitHub.",
            ),
            (
                with(&|comment| comment.viewer_did_author = false),
                Some("Rename this"),
                "Only your own comments can be changed here.",
            ),
            (
                with(&|comment| comment.viewer_can_update = false),
                Some("Rename this"),
                "GitHub no longer permits editing that comment.",
            ),
        ] {
            assert_eq!(
                edit(conversation, original),
                (Err(Outcome::Refused(why.into())), Vec::new())
            );
        }

        let lines = with(&|comment| comment.body = "Rename\r\nthis\r\n".into());
        let (result, sent) = edit(lines, Some("Rename\nthis"));
        assert_eq!((result, sent.len()), (Ok(()), 1));
        let pending = with(&|comment| {
            comment.comment_state = Some(crate::github::RemoteValue("PENDING".into()));
        });
        assert_eq!(edit(pending, None).0, Ok(()));
    }

    #[test]
    fn stale_review_can_be_discarded_without_current_head_match() {
        let api = ScriptedApi::new();
        let mut current = context();
        current.head_oid = "c".repeat(40);
        let repo = repository();
        assert_eq!(
            execute_current(
                &api,
                &repo,
                &PullRequestKey::new(repo.clone(), 1).unwrap(),
                &current,
                &current,
                &Mutation::Discard {
                    review_id: "REVIEW_1".into()
                },
                &CancellationToken::new()
            ),
            Ok(())
        );
        assert_eq!(&*api.discarded.lock().unwrap(), &["REVIEW_1"]);
    }

    /// GitHub submits a pending review on the commit it was written on, so a
    /// push doesn't stand in its way. Confirmed on one head, it isn't sent
    /// once there is another.
    #[test]
    fn a_pending_review_is_submitted_on_its_own_commit_after_a_push() {
        let api = ScriptedApi::new();
        let mut current = context();
        current.head_oid = "c".repeat(40);
        current.pending.as_mut().unwrap().comment_count = 0;
        assert_eq!(submitted_commit(&current), "a".repeat(40));
        let repo = repository();
        let submit = |expected: &ReviewContext| {
            execute_current(
                &api,
                &repo,
                &PullRequestKey::new(repo.clone(), 1).unwrap(),
                &current,
                expected,
                &Mutation::Submit {
                    request: SubmitReviewRequest {
                        pull_request_id: expected.pull_request_id.clone(),
                        review_id: Some("REVIEW_1".into()),
                        commit_oid: submitted_commit(expected).to_owned(),
                        event: ReviewEvent::Approve,
                        body: String::new(),
                    },
                    comments: Vec::new(),
                },
                &CancellationToken::new(),
            )
        };
        let mut before_the_push = current.clone();
        before_the_push.head_oid = "a".repeat(40);
        assert!(matches!(submit(&before_the_push), Err(Outcome::Refused(_))));
        assert!(api.submitted.lock().unwrap().is_empty());
        assert_eq!(submit(&current), Ok(()));
        assert_eq!(api.submitted.lock().unwrap()[0].commit_oid, "a".repeat(40));
    }

    #[test]
    fn discard_refuses_changed_pending_scope_but_allows_an_unchanged_review_after_diff_moves() {
        let mut expected = context();
        expected.pending.as_mut().unwrap().comment_count = 1;
        let repo = repository();
        let key = PullRequestKey::new(repo.clone(), 1).unwrap();
        let mutation = Mutation::Discard {
            review_id: "REVIEW_1".into(),
        };
        for changed in [
            "added comment",
            "removed comment",
            "commit",
            "identity",
            "absent",
        ] {
            let api = ScriptedApi::new();
            let mut current = expected.clone();
            match changed {
                "added comment" => current.pending.as_mut().unwrap().comment_count = 2,
                "removed comment" => current.pending.as_mut().unwrap().comment_count = 0,
                "commit" => current.pending.as_mut().unwrap().commit_oid = Some("c".repeat(40)),
                "identity" => current.pending.as_mut().unwrap().id = "REVIEW_other".into(),
                "absent" => current.pending = None,
                _ => unreachable!(),
            }
            assert!(
                matches!(
                    execute_current(
                        &api,
                        &repo,
                        &key,
                        &current,
                        &expected,
                        &mutation,
                        &CancellationToken::new(),
                    ),
                    Err(Outcome::Refused(_))
                ),
                "{changed} must require a new discard confirmation"
            );
            assert!(api.discarded.lock().unwrap().is_empty(), "{changed}");
        }
        let api = ScriptedApi::new();
        let mut current = expected.clone();
        current.head_oid = "c".repeat(40);
        current.base_oid = "d".repeat(40);
        assert_eq!(
            execute_current(
                &api,
                &repo,
                &key,
                &current,
                &expected,
                &mutation,
                &CancellationToken::new(),
            ),
            Ok(()),
            "unchanged pending work can be discarded even after its diff moves"
        );
        assert_eq!(&*api.discarded.lock().unwrap(), &["REVIEW_1"]);
    }

    #[test]
    fn changed_head_base_viewer_or_pull_request_refuses_captured_authority() {
        let expected = context();
        assert_eq!(same_authority(&expected, &expected), Ok(()));
        for changed in 0..4 {
            let mut current = expected.clone();
            match changed {
                0 => current.head_oid = "c".repeat(40),
                1 => current.base_oid = "c".repeat(40),
                2 => current.viewer = "different-account".into(),
                _ => current.pull_request_id = "PR_other".into(),
            }
            assert!(matches!(
                same_authority(&expected, &current),
                Err(Outcome::Refused(_))
            ));
        }
    }

    #[test]
    fn adopts_existing_pending_review_only_at_the_rendered_commit() {
        let api = ScriptedApi::new(); // Every review write panics: adoption must perform none.
        let mut current = context();
        let cancellation = CancellationToken::new();
        assert_eq!(
            pending_review(&api, &repository(), &current, &cancellation)
                .unwrap()
                .id,
            "REVIEW_1"
        );
        current.pending.as_mut().unwrap().commit_oid = Some("c".repeat(40));
        assert!(matches!(
            pending_review(&api, &repository(), &current, &cancellation),
            Err(Outcome::Refused(_))
        ));
        current.pending.as_mut().unwrap().commit_oid = None;
        assert!(matches!(
            pending_review(&api, &repository(), &current, &cancellation),
            Err(Outcome::Refused(_))
        ));
    }

    #[test]
    fn changed_pending_review_cannot_silently_add_comments_to_confirmed_submission() {
        let api = ScriptedApi::new();
        let expected = context();
        let mut current = expected.clone();
        current.pending.as_mut().unwrap().comment_count += 1;
        let repo = repository();
        let request = SubmitReviewRequest {
            pull_request_id: expected.pull_request_id.clone(),
            review_id: Some("REVIEW_1".into()),
            commit_oid: expected.head_oid.clone(),
            event: ReviewEvent::Approve,
            body: "Reviewed".into(),
        };
        assert!(matches!(
            execute_current(
                &api,
                &repo,
                &PullRequestKey::new(repo.clone(), 1).unwrap(),
                &current,
                &expected,
                &Mutation::Submit {
                    request,
                    comments: Vec::new()
                },
                &CancellationToken::new()
            ),
            Err(Outcome::Refused(_))
        ));
    }

    #[test]
    fn same_count_edit_or_incomplete_evidence_cannot_change_confirmed_comments() {
        let api = ScriptedApi::new();
        let mut current = context();
        current.pending.as_mut().unwrap().comment_count = 1;
        let comment = serde_json::from_value(serde_json::json!({
            "id":"comment-1", "author":{"login":"reviewer"}, "body":"Confirmed text", "createdAt":"2026-09-01T00:00:00Z",
            "url":"https://github.com/owner/repo/pull/1#comment-1", "viewerDidAuthor":true, "commentState":"PENDING"
        })).unwrap();
        let mut conversation = PullRequestConversation {
            threads: vec![crate::github::PullRequestReviewThread {
                id: "thread-1".into(),
                path: "file.rs".into(),
                line: Some(7),
                start_line: Some(4),
                side: ReviewDiffSide::Right,
                start_side: Some(ReviewDiffSide::Right),
                outdated: false,
                resolved: false,
                collapsed: false,
                viewer_can_resolve: true,
                viewer_can_unresolve: false,
                comments: vec![comment],
                truncated: false,
            }],
            ..Default::default()
        };
        let comments = pending_snapshot(&conversation, current.pending.as_ref()).unwrap();
        let request = SubmitReviewRequest {
            pull_request_id: current.pull_request_id.clone(),
            review_id: Some("REVIEW_1".into()),
            commit_oid: current.head_oid.clone(),
            event: ReviewEvent::Approve,
            body: "Summary".into(),
        };
        let mutation = Mutation::Submit { request, comments };
        let repo = repository();
        let key = PullRequestKey::new(repo.clone(), 1).unwrap();
        let cancellation = CancellationToken::new();
        conversation.threads[0].comments[0].body = "Changed in another client".into();
        *api.conversation.lock().unwrap() = conversation.clone();
        assert!(matches!(
            execute_current(
                &api,
                &repo,
                &key,
                &current,
                &current,
                &mutation,
                &cancellation
            ),
            Err(Outcome::Refused(_))
        ));
        assert!(api.submitted.lock().unwrap().is_empty());
        conversation.threads[0].comments[0].body = "Confirmed text".into();
        conversation.threads_truncated = true;
        let saved_comment = conversation.threads[0].comments.pop().unwrap();
        *api.conversation.lock().unwrap() = conversation.clone();
        assert!(matches!(
            execute_current(
                &api,
                &repo,
                &key,
                &current,
                &current,
                &mutation,
                &cancellation
            ),
            Err(Outcome::Refused(message)) if message.contains("Submit the review on GitHub")
        ));
        assert!(api.submitted.lock().unwrap().is_empty());
        conversation.threads[0].comments.push(saved_comment);
        // Unrelated threads may be left out while every confirmed pending
        // comment is still present and uniquely identified.
        conversation.threads_truncated = true;
        conversation.truncated = true;
        *api.conversation.lock().unwrap() = conversation;
        assert_eq!(
            execute_current(
                &api,
                &repo,
                &key,
                &current,
                &current,
                &mutation,
                &cancellation
            ),
            Ok(())
        );
        assert_eq!(api.submitted.lock().unwrap().len(), 1);
    }

    #[test]
    fn blank_line_comment_does_not_create_a_remote_pending_review() {
        let api = ScriptedApi::new();
        let mut current = context();
        current.pending = None;
        let repo = repository();
        let mutation = Mutation::Comment {
            anchor: Anchor {
                path: "file.rs".into(),
                side: ReviewDiffSide::Right,
                start_line: 1,
                line: 1,
            },
            body: "  \n".into(),
            single: false,
        };
        assert!(matches!(
            execute_current(
                &api,
                &repo,
                &PullRequestKey::new(repo.clone(), 1).unwrap(),
                &current,
                &current,
                &mutation,
                &CancellationToken::new()
            ),
            Err(Outcome::Refused(_))
        ));
    }

    #[test]
    fn blank_or_escaping_file_comment_does_not_create_a_remote_pending_review() {
        let api = ScriptedApi::new();
        let mut current = context();
        current.pending = None;
        let repo = repository();
        for (path, body) in [("file.rs", " \n"), ("../outside.rs", "Looks good")] {
            let mutation = Mutation::FileComment {
                path: path.into(),
                body: body.into(),
                single: false,
            };
            assert!(matches!(
                execute_current(
                    &api,
                    &repo,
                    &PullRequestKey::new(repo.clone(), 1).unwrap(),
                    &current,
                    &current,
                    &mutation,
                    &CancellationToken::new()
                ),
                Err(Outcome::Refused(_))
            ));
        }
    }
}

/// Map an anchored range only when its surrounding text is unique and unchanged.
/// Ambiguous or changed content stays a draft until the reader chooses a line.
fn map_range(old: &str, new: &str, start: u64, end: u64) -> Result<(u64, u64), String> {
    let old_lines: Vec<_> = old.lines().collect();
    let new_lines: Vec<_> = new.lines().collect();
    let first = usize::try_from(start.saturating_sub(1)).map_err(|_| "Invalid draft range")?;
    let last = usize::try_from(end).map_err(|_| "Invalid draft range")?;
    if start == 0 || first >= last || last > old_lines.len() {
        return Err("The original line can't be found. Pick the new line beside the code; your draft text is kept.".into());
    }
    let from = first.saturating_sub(3);
    let to = last.saturating_add(3).min(old_lines.len());
    let context = &old_lines[from..to];
    let matches: Vec<_> = new_lines
        .windows(context.len())
        .enumerate()
        .filter(|(_, lines)| *lines == context)
        .map(|(i, _)| i)
        .take(2)
        .collect();
    if matches.len() != 1 {
        return Err("The line has changed, or matches several places. Pick the new line beside the code; your draft is kept.".into());
    }
    let mapped = matches[0] + first - from + 1;
    Ok((mapped as u64, (mapped + last - first - 1) as u64))
}

pub(super) fn reanchor(
    git: &dyn crate::repository::PullRequestGit,
    worktree: &Path,
    old_range: &PullRequestRange,
    new_range: &PullRequestRange,
    anchor: &Anchor,
    cancellation: &CancellationToken,
) -> Result<Anchor, String> {
    let path = RepoPath::parse(&anchor.path).map_err(|error| error.to_string())?;
    let read = |range: &PullRequestRange| {
        let old_path = if anchor.side == ReviewDiffSide::Left {
            git.range_diff_entries(worktree, &range.merge_base, &range.head, cancellation)
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|entry| entry.path == path)
                .and_then(|entry| entry.old_path)
        } else {
            None
        };
        let diff = git
            .diff(
                &crate::repository::DiffRequest {
                    worktree: worktree.to_path_buf(),
                    basis: range.basis(),
                    path: path.clone(),
                    old_path,
                },
                cancellation,
            )
            .map_err(|error| error.to_string())?;
        match diff {
            crate::repository::DiffContent::Comparison { old, new, .. } => {
                let side = if anchor.side == ReviewDiffSide::Left {
                    old
                } else {
                    new
                };
                side.text().map(str::to_owned).ok_or_else(|| {
                    "The file was deleted or isn't text any more, so its line can't be found. Pick a new line beside the code.".to_owned()
                })
            }
            _ => Err("Its line isn't in these changes. Pick a new line beside the code.".into()),
        }
    };
    let (start_line, line) = map_range(
        &read(old_range)?,
        &read(new_range)?,
        anchor.start_line,
        anchor.line,
    )?;
    Ok(Anchor {
        start_line,
        line,
        ..anchor.clone()
    })
}

#[cfg(test)]
mod anchor_tests {
    use super::*;
    use crate::repository::ValidatedRefName;

    fn git(root: &Path, arguments: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Review fixture",
                "-c",
                "user.email=review-fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .arg("-C")
            .arg(root)
            .args(arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "fixture git {arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn range(merge_base: &Oid, head: &Oid) -> PullRequestRange {
        PullRequestRange {
            number: 1,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            head_mirror: ValidatedRefName::parse("refs/cagents/pull/1/head").unwrap(),
            base_mirror: ValidatedRefName::parse("refs/cagents/pull/1/base").unwrap(),
            head: head.clone(),
            base_tip: merge_base.clone(),
            merge_base: merge_base.clone(),
        }
    }

    #[test]
    fn reanchor_maps_unchanged_surroundings_and_refuses_ambiguous_text() {
        assert_eq!(
            map_range(
                "a\nb\nc\nd\ne\nf\ng\nh\n",
                "new\na\nb\nc\nd\ne\nf\ng\nh\n",
                4,
                5
            ),
            Ok((5, 6))
        );
        assert!(map_range("a\nb\nc\n", "a\nb\nc\na\nb\nc\n", 2, 2).is_err());
        assert!(map_range("a\nb\nc\n", "a\nchanged\nc\n", 2, 2).is_err());
    }

    #[test]
    fn reanchor_left_side_uses_old_path_on_renamed_file_across_push_and_rebase() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "--quiet"]);

        let base_text = "line_one\nline_two\nline_three\nline_four\nline_five\nline_six\nline_seven\nline_eight\n";
        std::fs::write(root.join("old.rs"), base_text).unwrap();
        git(root, &["add", "--", "old.rs"]);
        git(root, &["commit", "--quiet", "-m", "base1"]);
        let base1 = Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();

        git(root, &["mv", "old.rs", "new.rs"]);
        std::fs::write(
            root.join("new.rs"),
            "line_one\nline_two\nline_three\nline_four\nline_five\nline_six\nline_seven\nline_eight_pr1\n",
        )
        .unwrap();
        git(root, &["add", "--", "new.rs"]);
        git(root, &["commit", "--quiet", "-m", "rename with edits"]);
        let old_head = Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();

        std::fs::write(
            root.join("new.rs"),
            "line_one\nline_two\nline_three\nline_four\nline_five\nline_six\nline_seven\nline_eight_pr2\n",
        )
        .unwrap();
        git(root, &["add", "--", "new.rs"]);
        git(root, &["commit", "--quiet", "-m", "second commit"]);
        let new_head = Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();

        let service = RepositoryService::system("git");
        let cancellation = CancellationToken::new();
        let anchor = Anchor {
            path: "new.rs".into(),
            side: ReviewDiffSide::Left,
            start_line: 4,
            line: 5,
        };

        // Pushing another commit keeps the same merge_base and rename pair.
        assert_eq!(
            reanchor(
                &service,
                root,
                &range(&base1, &old_head),
                &range(&base1, &new_head),
                &anchor,
                &cancellation,
            ),
            Ok(anchor.clone())
        );

        // Rebasing onto a newer merge_base that shifts lines and renames the base file
        // still remaps the Left-side anchor using each range's own old_path.
        git(root, &["checkout", "--quiet", "--detach", base1.as_str()]);
        git(root, &["mv", "old.rs", "mid.rs"]);
        std::fs::write(root.join("mid.rs"), format!("inserted\n{base_text}")).unwrap();
        git(root, &["add", "--", "mid.rs"]);
        git(root, &["commit", "--quiet", "-m", "base2"]);
        let base2 = Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();

        git(root, &["mv", "mid.rs", "new.rs"]);
        std::fs::write(
            root.join("new.rs"),
            "inserted\nline_one\nline_two\nline_three\nline_four\nline_five\nline_six\nline_seven\nline_eight_rebased\n",
        )
        .unwrap();
        git(root, &["add", "--", "new.rs"]);
        git(root, &["commit", "--quiet", "-m", "rebased"]);
        let rebased_head = Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();

        assert_eq!(
            reanchor(
                &service,
                root,
                &range(&base1, &old_head),
                &range(&base2, &rebased_head),
                &anchor,
                &cancellation,
            ),
            Ok(Anchor {
                start_line: 5,
                line: 6,
                ..anchor.clone()
            })
        );

        // When the new commit no longer pairs new.rs as a rename from old.rs,
        // the new range has no Left side and reanchor refuses it cleanly.
        git(root, &["checkout", "--quiet", "--detach", base1.as_str()]);
        git(root, &["rm", "--quiet", "old.rs"]);
        std::fs::write(
            root.join("new.rs"),
            "alpha_1\nbeta_2\ngamma_3\ndelta_4\nepsilon_5\nzeta_6\neta_7\ntheta_8\n",
        )
        .unwrap();
        git(root, &["add", "--", "new.rs"]);
        git(root, &["commit", "--quiet", "-m", "rewrite without rename"]);
        let rewritten_head = Oid::parse(git(root, &["rev-parse", "HEAD"])).unwrap();

        assert!(
            reanchor(
                &service,
                root,
                &range(&base1, &old_head),
                &range(&base1, &rewritten_head),
                &anchor,
                &cancellation,
            )
            .is_err()
        );
    }
}
