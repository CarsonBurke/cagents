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

/// `edit` where GitHub suggests `now`. A part the person left as it was, or
/// that says by now what they made of it, is GitHub's and follows it.
pub(super) fn following(edit: &MergeEdit, now: &MergeMessage) -> MergeEdit {
    let part = |from: &str, edited: &str, now: &str| {
        if same(edited, from) || same(edited, now) {
            (now.to_owned(), now.to_owned())
        } else {
            (from.to_owned(), edited.to_owned())
        }
    };
    let (from, edited) = (&edit.suggested, &edit.message);
    let (from_title, title) = part(&from.title, &edited.title, &now.title);
    let (from_body, body) = part(&from.body, &edited.body, &now.body);
    MergeEdit {
        suggested: MergeMessage {
            title: from_title,
            body: from_body,
        },
        message: MergeMessage { title, body },
    }
}

/// The message to show where GitHub suggests `now`, and the person's edits to
/// offer: those it was kept with, and it too if it isn't all in what shows,
/// which has GitHub's of a part that both changed. The title and the
/// description stand apart: a push that changes the one leaves an edit of the
/// other in place.
pub(super) fn put_back_into(
    unsent: &UnsentMerge,
    now: &MergeMessage,
) -> (MergeMessage, Vec<MergeEdit>) {
    let own = following(
        &MergeEdit {
            suggested: unsent.suggested.clone(),
            message: unsent.message.clone(),
        },
        now,
    );
    let part = |from: &str, edited: &str, now: &str| {
        let shown = if same(from, now) { edited } else { now };
        shown.to_owned()
    };
    let shown = MergeMessage {
        title: part(&own.suggested.title, &own.message.title, &now.title),
        body: part(&own.suggested.body, &own.message.body, &now.body),
    };
    let mut offered: Vec<_> = (unsent.earlier.iter())
        .map(|edit| following(edit, now))
        // One that GitHub's message has come to say is no edit any more.
        .filter(|edit| !same_message(&edit.message, now))
        .collect();
    if own.message != shown {
        offered.push(own);
    }
    (shown, offered)
}

/// Older merge edits that gave way to a later save, adapted to what GitHub
/// suggests `now`, skipping anything identical to `now`, `shown`, or `earlier`.
pub(super) fn aside_earlier_for(
    aside: &[UnsentMerge],
    key: &PullRequestKey,
    now: &MergeMessage,
    shown: &MergeMessage,
    earlier: &[MergeEdit],
) -> Vec<MergeEdit> {
    let mut added = Vec::new();
    for unsent in aside
        .iter()
        .filter(|unsent| is_same(&unsent.pull_request, key))
    {
        let own = MergeEdit {
            suggested: unsent.suggested.clone(),
            message: unsent.message.clone(),
        };
        for edit in unsent.earlier.iter().cloned().chain(std::iter::once(own)) {
            let edit = following(&edit, now);
            if same_message(&edit.message, now)
                || same_message(&edit.message, shown)
                || earlier
                    .iter()
                    .chain(&added)
                    .any(|known| same_message(&known.message, &edit.message))
            {
                continue;
            }
            added.push(edit);
        }
    }
    added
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

    /// Whether one part of what shows is as `edit` has it, and the other is
    /// GitHub's in place of what `edit` has.
    pub(super) fn shows_part_of(&self, edit: &MergeEdit) -> bool {
        let body = self.body.text();
        let is_edits = |shown: &str, edited: &str, suggested: &str| {
            same(shown, edited) && !same(shown, suggested)
        };
        let is_githubs = |shown: &str, edited: &str, suggested: &str| {
            same(shown, suggested) && !same(shown, edited)
        };
        let title = (&*self.title, &*edit.message.title, &*self.suggested.title);
        let body = (&*body, &*edit.message.body, &*self.suggested.body);
        [(title, body), (body, title)].iter().any(|(one, other)| {
            is_edits(one.0, one.1, one.2) && is_githubs(other.0, other.1, other.2)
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

    pub(in crate::app) fn restore_aside_messages(&mut self, aside: Vec<UnsentMerge>) {
        self.aside = aside;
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
        self.aside
            .retain(|unsent| !is_same(&unsent.pull_request, merged));
    }

    /// Lets go of what was written for pull requests `seen` to have merged,
    /// wherever they did, and answers whether there was any. A closed one may
    /// be opened again, so its edit stays.
    pub(in crate::app) fn forget_merged(
        &mut self,
        seen: &crate::pull_request_observations::Observations,
    ) -> bool {
        let kept = self.unsent.len();
        self.unsent
            .retain(|unsent| !seen.has_merged(&unsent.pull_request));
        self.aside
            .retain(|unsent| !seen.has_merged(&unsent.pull_request));
        self.unsent.len() < kept
    }
}

/// Whether both name one pull request, which GitHub may spell another way
/// than a link does.
pub(super) fn is_same(one: &PullRequestKey, other: &PullRequestKey) -> bool {
    one.number == other.number && one.repository.same_repository(&other.repository)
}
