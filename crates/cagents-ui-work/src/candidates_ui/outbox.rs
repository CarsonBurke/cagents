//! Comments on their way from a pull request's page to the agent that made
//! it. The person goes on to the next one as they send, so what comes of a
//! comment is said on its row, and its text is kept until it has arrived.
use super::{Effect, State};
use crate::candidates::{CommentOutcome, SentComment};
use uuid::Uuid;

/// The outcome of a comment whose answer a closed window never saw.
const CLOSED: &str = "cagents closed before the answer came.";

#[derive(Debug, Default)]
pub(super) struct Outbox {
    /// Those not known to have arrived, oldest first.
    comments: Vec<SentComment>,
    /// The pull requests whose last comment arrived, until another commit is
    /// pushed to them.
    arrived: Vec<Arrived>,
    /// Those whose text is in the comment box again. They are kept until the
    /// box is sent or emptied, so that their row goes on saying they failed.
    put_back: Vec<Uuid>,
}

#[derive(Debug)]
struct Arrived {
    /// The pull request's address.
    pull_request: String,
    /// The commit it was at, once the list has it.
    commit: Option<String>,
}

/// What a row says of its pull request's last comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing<'a> {
    Sending,
    NotSent(&'a str),
    Unsure,
    Arrived,
}

impl Outbox {
    /// Takes what a window saved.
    pub(super) fn restore(mut comments: Vec<SentComment>) -> Self {
        for comment in &mut comments {
            if comment.outcome == CommentOutcome::Sending {
                comment.outcome = CommentOutcome::Unsure(CLOSED.to_owned());
            }
        }
        Self {
            comments,
            ..Self::default()
        }
    }

    pub(super) fn is_sending(&self) -> bool {
        self.comments
            .iter()
            .any(|comment| comment.outcome == CommentOutcome::Sending)
    }

    pub(super) fn unsent(&self) -> impl Iterator<Item = &SentComment> {
        self.comments
            .iter()
            .filter(|comment| comment.outcome != CommentOutcome::Sending)
    }

    /// Forgets that comments arrived on pull requests that got another commit
    /// since. `commit` is the one that the pull request at an address is at.
    pub(super) fn settle<'a>(&mut self, commit: impl Fn(&str) -> Option<&'a str>) {
        self.arrived.retain_mut(|arrived| {
            let Some(now) = commit(&arrived.pull_request) else {
                return true;
            };
            arrived.commit.get_or_insert_with(|| now.to_owned()) == now
        });
    }

    /// What is most in need of saying about the comments on `pull_request`.
    pub(super) fn standing(&self, pull_request: &str) -> Option<Standing<'_>> {
        self.comments
            .iter()
            .filter(|comment| comment.pull_request == pull_request)
            .map(|comment| match &comment.outcome {
                CommentOutcome::NotSent(why) => Standing::NotSent(why),
                CommentOutcome::Unsure(_) => Standing::Unsure,
                CommentOutcome::Sending => Standing::Sending,
            })
            .min_by_key(|standing| match standing {
                Standing::NotSent(_) => 0,
                Standing::Unsure => 1,
                Standing::Sending => 2,
                Standing::Arrived => 3,
            })
            .or_else(|| {
                self.arrived
                    .iter()
                    .any(|arrived| arrived.pull_request == pull_request)
                    .then_some(Standing::Arrived)
            })
    }
}

impl State {
    /// Keeps a comment on `pull_request`, an address, that is now being sent,
    /// and names it for [`Self::comment_answered`].
    pub fn send_comment(&mut self, pull_request: String, text: String) -> Uuid {
        let id = Uuid::new_v4();
        self.outbox
            .arrived
            .retain(|arrived| arrived.pull_request != pull_request);
        self.outbox.comments.push(SentComment {
            id,
            pull_request,
            text,
            outcome: CommentOutcome::Sending,
        });
        id
    }

    /// Takes what came of a comment. The person has gone on to another pull
    /// request, so they hear of one that didn't arrive.
    pub fn comment_answered(
        &mut self,
        id: Uuid,
        result: Result<(), CommentOutcome>,
    ) -> Option<Effect> {
        let place = (self.outbox.comments.iter()).position(|comment| comment.id == id)?;
        let Err(outcome) = result else {
            let pull_request = self.outbox.comments.remove(place).pull_request;
            self.outbox
                .arrived
                .retain(|arrived| arrived.pull_request != pull_request);
            let commit = self.commit_of(&pull_request).map(str::to_owned);
            self.outbox.arrived.push(Arrived {
                pull_request,
                commit,
            });
            return None;
        };
        let comment = &mut self.outbox.comments[place];
        let (said, why) = match &outcome {
            CommentOutcome::Sending => return None,
            CommentOutcome::NotSent(why) => {
                ("wasn’t sent. Its text is on the pull request’s page.", why)
            }
            CommentOutcome::Unsure(why) => (
                "may not have arrived. Look in its chat before you send it again.",
                why,
            ),
        };
        let effect = Effect::Notice {
            text: format!("Your comment on {} {said}", name(&comment.pull_request)),
            details: Some(why.clone()),
            warning: true,
        };
        comment.outcome = outcome;
        Some(effect)
    }

    /// The oldest comment on `pull_request` that surely didn't arrive, to go
    /// back where it was written.
    pub fn comment_to_return(&self, pull_request: &str) -> Option<&SentComment> {
        self.outbox.comments.iter().find(|comment| {
            comment.pull_request == pull_request
                && matches!(comment.outcome, CommentOutcome::NotSent(_))
        })
    }

    /// The oldest comment on `pull_request` that may or may not have arrived.
    pub fn unsure_comment(&self, pull_request: &str) -> Option<&SentComment> {
        self.outbox.comments.iter().find(|comment| {
            comment.pull_request == pull_request
                && matches!(comment.outcome, CommentOutcome::Unsure(_))
        })
    }

    /// The text of comments on `pull_request` that surely didn't arrive and
    /// aren't in its comment box again, which now holds `written`: it is to go
    /// back there. Those that were in it are forgotten once the person
    /// `emptied` it; one that came back without its text gets them again.
    pub fn text_to_put_back(
        &mut self,
        pull_request: &str,
        written: &str,
        emptied: bool,
    ) -> Option<String> {
        let Outbox {
            comments, put_back, ..
        } = &mut self.outbox;
        let blank = written.trim().is_empty();
        if blank && emptied {
            comments.retain(|comment| {
                comment.pull_request != pull_request || !put_back.contains(&comment.id)
            });
        }
        put_back.retain(|id| {
            (comments.iter()).any(|comment| {
                comment.id == *id && !(blank && comment.pull_request == pull_request)
            })
        });
        let written = format!("\n\n{}\n\n", written.trim());
        let mut texts = Vec::new();
        for comment in comments.iter() {
            if comment.pull_request == pull_request
                && matches!(comment.outcome, CommentOutcome::NotSent(_))
                && !put_back.contains(&comment.id)
            {
                put_back.push(comment.id);
                // A window that closed since has it among its drafts.
                if !written.contains(&format!("\n\n{}\n\n", comment.text.trim())) {
                    texts.push(comment.text.as_str());
                }
            }
        }
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// Drops a comment whose text is somewhere else now, or isn't wanted.
    pub fn forget_comment(&mut self, id: Uuid) {
        self.outbox.comments.retain(|comment| comment.id != id);
    }

    /// Whether any comment isn't known to have arrived.
    pub fn keeps_comments(&self) -> bool {
        !self.outbox.comments.is_empty()
    }

    /// The comments not known to have arrived, for the window to save, without
    /// those the person gave up with it.
    pub fn unsent_comments(&self) -> Vec<SentComment> {
        (self.outbox.comments.iter())
            .filter(|comment| !self.given_up.comments.contains(comment))
            .cloned()
            .collect()
    }

    /// Takes the comments a window saved, as it comes back.
    pub fn restore_comments(&mut self, comments: Vec<SentComment>) {
        self.outbox = Outbox::restore(comments);
    }

    /// The oldest comment that didn't surely arrive on a pull request that
    /// has no row, as once it merged, so that nothing else says so.
    pub(super) fn comment_without_row(&self) -> Option<&SentComment> {
        self.board.as_ref()?;
        self.outbox
            .unsent()
            .find(|comment| self.row_of(&comment.pull_request).is_none())
    }

    /// Forgets that a comment arrived once its pull request got another commit.
    pub(super) fn settle_comments(&mut self) {
        let mut outbox = std::mem::take(&mut self.outbox);
        outbox.settle(|pull_request| self.commit_of(pull_request));
        self.outbox = outbox;
    }

    /// The commit that the listed pull request at this address is at.
    fn commit_of(&self, pull_request: &str) -> Option<&str> {
        let item = self.item(self.row_of(pull_request)?)?;
        Some(&item.pull_request.as_ref()?.head_oid)
    }

    fn row_of(&self, pull_request: &str) -> Option<&super::Row> {
        self.rows.iter().find(|row| {
            row.pull_request
                && self
                    .item(row)
                    .and_then(|item| item.pull_request.as_ref())
                    .is_some_and(|shown| shown.url == pull_request)
        })
    }
}

/// How a sentence names the pull request at `address`.
pub(super) fn name(address: &str) -> String {
    match address.rsplit_once("/pull/") {
        Some((_, number)) => format!("pull request #{number}"),
        None => "a pull request".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = "https://github.com/o/r/pull/1";
    const TWO: &str = "https://github.com/o/r/pull/2";

    fn failed(why: &str) -> Result<(), CommentOutcome> {
        Err(CommentOutcome::NotSent(why.to_owned()))
    }

    #[test]
    fn a_comment_is_kept_until_it_has_arrived() {
        let mut state = State::default();
        let first = state.send_comment(ONE.into(), "Split this".into());
        let second = state.send_comment(TWO.into(), "Rename it".into());
        assert_eq!(state.outbox.standing(ONE), Some(Standing::Sending));
        assert!(state.close_blocker().is_some());

        assert!(state.comment_answered(first, Ok(())).is_none());
        assert_eq!(state.outbox.standing(ONE), Some(Standing::Arrived));
        assert!(state.comment_to_return(ONE).is_none());

        let Some(Effect::Notice { text, details, .. }) =
            state.comment_answered(second, failed("no agent"))
        else {
            panic!("the person hears of it");
        };
        assert!(text.contains("pull request #2"), "{text}");
        assert_eq!(details.as_deref(), Some("no agent"));
        assert_eq!(
            state.outbox.standing(TWO),
            Some(Standing::NotSent("no agent"))
        );
        let kept = state.comment_to_return(TWO).expect("its text is kept");
        assert_eq!(kept.text, "Rename it");
        assert!(state.close_blocker().is_none());
        assert!(state.unsent_blocker().is_some());

        // Its row says so until the box it went back to is sent or emptied.
        let put_back = state.text_to_put_back(TWO, "Rename items", false);
        assert_eq!(put_back.as_deref(), Some("Rename it"));
        let lost = state.text_to_put_back(TWO, "", false);
        assert_eq!(lost.as_deref(), Some("Rename it"));
        assert_eq!(state.text_to_put_back(TWO, "Rename it", false), None);
        assert_eq!(state.text_to_put_back(ONE, "", true), None);
        assert!(state.comment_to_return(TWO).is_some());
        assert_eq!(state.text_to_put_back(TWO, "", true), None);
        assert_eq!(state.outbox.standing(TWO), None);
        assert!(state.unsent_blocker().is_none());
    }

    #[test]
    fn a_comment_that_may_have_arrived_is_never_put_back_by_itself() {
        let mut state = State::default();
        state.send_comment(ONE.into(), "Split this".into());
        let mut back = State::default();
        back.restore_comments(state.unsent_comments());

        assert_eq!(back.outbox.standing(ONE), Some(Standing::Unsure));
        assert!(back.comment_to_return(ONE).is_none());
        assert_eq!(
            back.unsure_comment(ONE).map(|comment| &*comment.text),
            Some("Split this")
        );
        assert!(back.close_blocker().is_none());
    }

    #[test]
    fn closing_the_list_keeps_what_was_sent() {
        let mut state = State::default();
        let id = state.send_comment(ONE.into(), "Split this".into());
        state.reset();
        state.comment_answered(id, failed("no agent"));
        assert!(state.comment_to_return(ONE).is_some());
        assert!(state.give_up_unsent());
        assert!(state.unsent_comments().is_empty());
        // The window stays, so it is there to send again.
        state.keep_unsent();
        assert_eq!(state.unsent_comments().len(), 1);
        assert!(state.comment_to_return(ONE).is_some());
    }
}
