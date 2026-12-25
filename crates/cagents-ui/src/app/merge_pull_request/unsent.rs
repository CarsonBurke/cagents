//! Keeping how a person edited a merge's message until the pull request has
//! merged, however its question or the window went.
use super::*;
use crate::model::{MergeEdit, UnsentMerge};

/// Whether two texts say the same, whatever they end in.
fn same(one: &str, other: &str) -> bool {
    one.trim_end() == other.trim_end()
}

/// As [`same`], of whole messages.
pub(super) fn same_message(one: &MergeMessage, other: &MergeMessage) -> bool {
    same(&one.title, &other.title) && same(&one.body, &other.body)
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

/// The message to show where GitHub suggests `now`, and the person's edits to
/// offer: those it was kept with, and it too if it isn't all in what shows.
/// The title and the description stand apart: a push that changes the one
/// leaves an edit of the other in place.
pub(super) fn put_back_into(
    unsent: &UnsentMerge,
    now: &MergeMessage,
) -> (MergeMessage, Vec<MergeEdit>) {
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
    let mut offered = unsent.earlier.clone();
    if own != shown {
        offered.push(MergeEdit {
            suggested: from.clone(),
            message: own,
        });
    }
    (shown, offered)
}

impl Dialog {
    /// The message as the person has it, if anything in it is theirs.
    pub(super) fn own_edit(&self) -> Option<MergeEdit> {
        let body = self.body.text();
        // No commit goes without a title, so a cleared one isn't kept.
        let title = if self.title.trim().is_empty() {
            &self.suggested.title
        } else {
            &self.title
        };
        let message = MergeMessage {
            title: title.clone(),
            body,
        };
        (!same_message(&message, &self.suggested)).then(|| MergeEdit {
            suggested: self.suggested.clone(),
            message,
        })
    }

    /// What to keep of the open question's message, if anything in it or
    /// offered with it is the person's.
    fn unsent(&self) -> Option<UnsentMerge> {
        let own = self.own_edit();
        (own.is_some() || !self.earlier.is_empty()).then(|| UnsentMerge {
            pull_request: self.key.clone(),
            suggested: self.suggested.clone(),
            message: own.map_or_else(|| self.suggested.clone(), |own| own.message),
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

    /// Lets go of what was written for pull requests `seen` to have merged,
    /// wherever they did. A closed one may be opened again, so its edit stays.
    pub(in crate::app) fn forget_merged(
        &mut self,
        seen: &crate::pull_request_observations::Observations,
    ) {
        self.unsent
            .retain(|unsent| !seen.has_merged(&unsent.pull_request));
    }
}

/// Whether both name one pull request, which GitHub may spell another way
/// than a link does.
pub(super) fn is_same(one: &PullRequestKey, other: &PullRequestKey) -> bool {
    one.number == other.number && one.repository.same_repository(&other.repository)
}
