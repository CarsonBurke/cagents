//! Keeping how a person edited a merge's message until the pull request has
//! merged, however its question or the window went.
use super::*;
use crate::model::UnsentMerge;

/// Whether two texts say the same, whatever they end in.
fn same(one: &str, other: &str) -> bool {
    one.trim_end() == other.trim_end()
}

/// Brings one part of an edited message to what GitHub suggests `now`: what to
/// show of it, and what the person has of it. They differ where GitHub and the
/// person both changed what it was edited `from`.
fn part(from: &str, edited: &str, now: &str) -> (String, String) {
    if same(edited, from) || same(edited, now) {
        (now.to_owned(), now.to_owned())
    } else if same(from, now) {
        (edited.to_owned(), edited.to_owned())
    } else {
        (now.to_owned(), edited.to_owned())
    }
}

/// The message to show where GitHub suggests `now`, and the person's own if
/// that isn't all in it. The title and the description stand apart: a push
/// that changes the one leaves an edit of the other in place.
pub(super) fn put_back_into(
    unsent: &UnsentMerge,
    now: &MergeMessage,
) -> (MergeMessage, Option<MergeMessage>) {
    let (from, edited) = (&unsent.suggested, &unsent.message);
    let (shown_title, own_title) = part(&from.title, &edited.title, &now.title);
    let (shown_body, own_body) = part(&from.body, &edited.body, &now.body);
    let shown = MergeMessage {
        title: shown_title,
        body: shown_body,
    };
    let own = MergeMessage {
        title: own_title,
        body: own_body,
    };
    let offered = if own == shown {
        unsent.earlier.clone()
    } else {
        Some(own)
    };
    (shown, offered)
}

impl Dialog {
    /// What to keep of the open question's message, if anything in it is the
    /// person's.
    fn unsent(&self) -> Option<UnsentMerge> {
        let body = self.body.text();
        // No commit goes without a title, so a cleared one isn't kept.
        let title = if self.title.trim().is_empty() {
            &self.suggested.title
        } else {
            &self.title
        };
        let edited = !same(title, &self.suggested.title) || !same(&body, &self.suggested.body);
        (edited || self.earlier.is_some()).then(|| UnsentMerge {
            pull_request: self.key.clone(),
            suggested: self.suggested.clone(),
            message: MergeMessage {
                title: title.clone(),
                body,
            },
            earlier: self.earlier.clone(),
        })
    }
}

impl State {
    pub(in crate::app) fn unsent_messages(&self) -> Vec<UnsentMerge> {
        self.unsent.clone()
    }

    pub(in crate::app) fn restore_unsent_messages(&mut self, unsent: Vec<UnsentMerge>) {
        self.unsent = unsent;
    }

    /// Keeps the open question's message as the person has just left it.
    pub(super) fn keep_message(&mut self) {
        let Some(dialog) = &self.dialog else {
            return;
        };
        let (key, unsent) = (dialog.key.clone(), dialog.unsent());
        self.forget_message(&key);
        self.unsent.extend(unsent);
    }

    /// Lets go of what was written for a pull request that has merged.
    pub(super) fn forget_message(&mut self, merged: &PullRequestKey) {
        self.unsent
            .retain(|unsent| !is_same(&unsent.pull_request, merged));
    }
}

/// Whether both name one pull request, which GitHub may spell another way
/// than a link does.
pub(super) fn is_same(one: &PullRequestKey, other: &PullRequestKey) -> bool {
    one.number == other.number && one.repository.same_repository(&other.repository)
}
