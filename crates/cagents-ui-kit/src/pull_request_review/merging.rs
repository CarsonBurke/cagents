//! The open pull request's Merge button, with what stands against merging it.
//! The shell asks before it merges, and says once it has.

use super::*;
use crate::{
    github::merging::{Held, Standing, said},
    ui_controls::button,
};

impl State {
    /// Has the review offer to merge the open pull request, for a shell that
    /// carries out [`Effect::Merge`].
    #[must_use]
    pub fn with_merging(mut self) -> Self {
        self.merges = true;
        self
    }

    /// The person merged `key`, as `merged`: the review says so at once, and
    /// reads the rest of it again.
    pub fn merged(&mut self, key: &PullRequestKey, merged: &PullRequest) -> ActionTask {
        let Some(target) = self.target.as_mut().filter(|target| {
            target.pull_request.number == key.number
                && target.repository.same_repository(&key.repository)
        }) else {
            return ActionTask::none();
        };
        let shown = Arc::make_mut(&mut target.pull_request);
        shown.state = merged.state.clone();
        shown.merged_at.clone_from(&merged.merged_at);
        shown.updated_at.clone_from(&merged.updated_at);
        self.cache_dirty = true;
        if self.load != LoadState::Ready {
            return ActionTask::none();
        }
        // In place of a read already under way, which began before the merge.
        self.refreshing = true;
        self.start_load()
    }

    /// Where the open pull request stood when it was last read, if GitHub
    /// said. A device's review says nothing of it.
    fn standing(&self) -> Option<&Standing> {
        self.loaded_snapshot.as_ref()?.merging.as_ref()
    }

    /// Whether there is a merge to offer: of an open pull request, by a shell
    /// that merges.
    fn offers_merging(&self) -> bool {
        self.merges
            && self
                .target
                .as_ref()
                .is_some_and(|target| target.pull_request.state.0 == "OPEN")
    }

    /// Why it can't be merged now. GitHub still working it out is no reason:
    /// it is asked again before the merge.
    fn held(&self) -> Option<String> {
        let standing = self.standing()?;
        standing
            .held
            .as_ref()
            .filter(|held| **held != Held::Settling)
            .map(|held| held.reason(&standing.base))
    }

    pub(super) fn merge_control(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        if !self.offers_merging() {
            return None;
        }
        let target = self.target.as_ref()?;
        let key =
            PullRequestKey::new(target.repository.clone(), target.pull_request.number).ok()?;
        let control = button::secondary("Merge");
        let blocked = if self.has_discussion_authority() {
            self.held()
        } else {
            Some("Merging needs this pull request loaded from GitHub".into())
        };
        Some(match blocked {
            Some(reason) => control.disabled_reason(reason).into(),
            None => control
                .description(format!("Merge into {}", target.pull_request.base_ref_name))
                .on_press_maybe((!modal_open).then_some(Action::Merge(key)))
                .into(),
        })
    }

    /// What stands against merging it, and why it can't be, a line each.
    pub(super) fn merge_notes(&self) -> Vec<Element<'_, Action>> {
        let Some(standing) = self.standing().filter(|_| self.offers_merging()) else {
            return Vec::new();
        };
        let line =
            |text: String| design::caption(text).wrapping(iced::widget::text::Wrapping::Word);
        said(&standing.against)
            .into_iter()
            .map(|against| {
                line(against)
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into()
            })
            .chain(self.held().map(|held| line(held).into()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::github::{
        Objection,
        merging::{Against, MergeMethod},
    };

    fn standing(against: Vec<Against>, held: Option<Held>) -> Standing {
        Standing {
            head: "a".repeat(40),
            base: "main".into(),
            methods: vec![MergeMethod::Squash],
            against,
            held,
        }
    }

    fn reviewing(standing: Option<Standing>) -> State {
        let mut state = test_support::state().0.with_merging();
        drop(state.update(Action::Open(test_support::target(1))));
        let mut loaded = test_support::loaded(Vec::new(), Vec::new());
        loaded.merging = standing;
        test_support::finish_load(&mut state, loaded);
        state
    }

    #[test]
    fn an_objection_is_shown_and_does_not_hold_the_merge_back() {
        let state = reviewing(Some(standing(
            vec![Against::Objection(Objection {
                review: "PRR_1".into(),
                number: Some(1),
                by: "ann".into(),
                head: Some("b".repeat(40)),
                commits_since: Some(2),
            })],
            None,
        )));
        assert!(state.offers_merging());
        assert_eq!(state.held(), None);
        assert_eq!(state.merge_notes().len(), 1);
    }

    #[test]
    fn a_conflict_holds_it_back_and_one_github_is_working_out_does_not() {
        let held = reviewing(Some(standing(Vec::new(), Some(Held::Conflicts))));
        assert!(held.held().unwrap().contains("conflicts with main"));
        assert_eq!(held.merge_notes().len(), 1);
        let settling = reviewing(Some(standing(Vec::new(), Some(Held::Settling))));
        assert_eq!(settling.held(), None);
        // A device's review says nothing of it; the question does.
        let unsaid = reviewing(None);
        assert!(unsaid.offers_merging() && unsaid.held().is_none());
    }

    #[test]
    fn only_a_shell_that_merges_offers_it_and_only_while_it_is_open() {
        let mut state = reviewing(Some(standing(Vec::new(), None)));
        let key = PullRequestKey::new(test_support::target(1).repository, 1).unwrap();
        drop(state.take_effects());
        drop(state.update(Action::Merge(key.clone())));
        assert_eq!(state.take_effects(), [Effect::Merge(key.clone())]);

        let mut merged = test_support::pull_request(1);
        merged.state.0 = "MERGED".into();
        let load = state.load_generation;
        drop(state.merged(&key, &merged));
        assert!(!state.offers_merging());
        assert_eq!(state.load_generation, load + 1, "it is read again");

        state.merges = false;
        state.target = Some(test_support::target(1));
        assert!(!state.offers_merging());
    }
}
