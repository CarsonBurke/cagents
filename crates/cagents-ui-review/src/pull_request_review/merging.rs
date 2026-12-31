//! The open pull request's Merge button, with what stands against merging it.
//! The shell asks before it merges, and says once it has.

use super::*;
use crate::{
    github::{
        Objection,
        merging::{Against, Asked, Held, Standing, said},
    },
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
        match self.load {
            LoadState::Ready => {
                // In place of a read already under way, which began before the merge.
                self.refreshing = true;
                self.start_load()
            }
            LoadState::Loading if !self.cache_loading => {
                // Supersede the pre-merge initial load so its reply cannot
                // revert the pull request back to OPEN.
                self.start_load()
            }
            LoadState::Loading | LoadState::Idle | LoadState::Failed(_) => ActionTask::none(),
        }
    }

    /// Where the open pull request stood when it was last read, if GitHub
    /// said. A device's review says nothing of it.
    pub(super) fn standing(&self) -> Option<&Standing> {
        self.loaded_snapshot.as_ref()?.merging.as_ref()
    }

    /// Whether there is a merge to offer: of an open pull request, by a shell
    /// that merges.
    fn offers_merging(&self) -> bool {
        self.merges && self.is_unsettled()
    }

    pub(super) fn is_unsettled(&self) -> bool {
        self.target
            .as_ref()
            .is_some_and(|target| target.pull_request.state.0 == "OPEN")
    }

    /// Whether merging is what the page offers first, rather than reviewing:
    /// it is the reader's own, which they can't approve, nothing stands
    /// against it, and no comments wait to be submitted.
    pub(super) fn merging_leads(&self) -> bool {
        self.offers_merging()
            && self
                .context
                .as_ref()
                .is_some_and(|context| context.viewer_is_author)
            && self.has_discussion_authority()
            && self.pending_count() == 0
            && self
                .standing()
                .is_some_and(|standing| standing.held.is_none() && standing.against.is_empty())
    }

    /// Whether GitHub, once read, left open whether it can be merged. That is
    /// no reason not to ask: the question reads it again.
    fn unsaid(&self) -> bool {
        self.load == LoadState::Ready
            && !self.refreshing
            && self.has_discussion_authority()
            && self
                .standing()
                .is_none_or(|standing| standing.held == Some(Held::Settling))
    }

    /// Why it can't be merged now, as far as GitHub said.
    fn held(&self) -> Option<String> {
        let standing = self.standing()?;
        standing
            .held
            .as_ref()
            .filter(|held| **held != Held::Settling)
            .map(|held| held.reason(&standing.base))
    }

    /// What pressing Merge asks for: the pull request at the commit the page
    /// shows.
    fn asked_to_merge(&self) -> Option<Asked> {
        let target = self.target.as_ref()?;
        Some(Asked {
            pull_request: PullRequestKey::new(
                target.repository.clone(),
                target.pull_request.number,
            )
            .ok()?,
            shown: self
                .loaded_snapshot
                .as_ref()
                .map(|loaded| loaded.context.head_oid.clone()),
        })
    }

    pub(super) fn merge_control(&self, modal_open: bool) -> Option<Element<'_, Action>> {
        if !self.offers_merging() {
            return None;
        }
        let target = self.target.as_ref()?;
        let asked = self.asked_to_merge()?;
        let control = if self.merging_leads() {
            button::primary("Merge")
        } else {
            button::secondary("Merge")
        };
        let blocked = if self.has_discussion_authority() {
            self.held()
        } else {
            Some("Merging needs this pull request loaded from GitHub".into())
        };
        Some(match blocked {
            Some(reason) => control.disabled_reason(reason).into(),
            None => control
                .description(format!("Merge into {}", target.pull_request.base_ref_name))
                .on_press_maybe((!modal_open).then_some(Action::Merge(asked)))
                .into(),
        })
    }

    /// Where it stood, if checks failed that the shell can ask an agent about.
    pub(super) fn failed_checks(&self) -> Option<&Standing> {
        self.standing()
            .filter(|standing| self.agents && !standing.failed.is_empty())
    }

    /// What stands against merging it, and why it can't be, a line each.
    pub(super) fn merge_notes(&self) -> Vec<Element<'_, Action>> {
        if !self.offers_merging() {
            return Vec::new();
        }
        let line =
            |text: String| design::caption(text).wrapping(iced::widget::text::Wrapping::Word);
        // The page of the checks names them, unless they couldn't be read.
        let paged = self.description.is_some();
        let checks_named =
            paged && (self.activity.read.is_some() || self.activity.failed.is_none());
        let of_checks = |against: &Against| {
            matches!(
                against,
                Against::FailedCheck(_) | Against::RunningCheck(_) | Against::Checks
            )
        };
        let without_checks = self
            .standing()
            .is_some_and(|standing| standing.held.is_none() && standing.without_checks)
            && !paged;
        let against = self
            .standing()
            .map_or(&[][..], |standing| &standing.against);
        let objections = against.iter().filter_map(|against| match against {
            Against::Objection(objection) => Some(objection),
            _ => None,
        });
        let others: Vec<Against> = against
            .iter()
            .filter(|against| {
                !matches!(against, Against::Objection(_)) && !(checks_named && of_checks(against))
            })
            .cloned()
            .collect();
        let warning =
            |text: String| line(text).class(cosmic::theme::Text::Custom(design::warning_text));
        objections
            .map(|objection| {
                let shown = warning(objected(objection));
                match &objection.head {
                    Some(head) => {
                        let commit = head.get(..12).unwrap_or(head);
                        crate::interaction::tooltip(shown, format!("At commit {commit}"))
                    }
                    None => shown.into(),
                }
            })
            .chain(said(&others).into_iter().map(|text| warning(text).into()))
            .chain(self.held().map(|held| line(held).into()))
            .chain(self.unsaid().then(|| {
                line("GitHub hasn't said whether this can be merged. Merge asks it.".into()).into()
            }))
            .chain(without_checks.then(|| line("No checks".into()).into()))
            .collect()
    }
}

/// Who asks for changes, and how long ago in commits: at which one is for
/// those who look for it.
fn objected(objection: &Objection) -> String {
    let by = &objection.by;
    match objection.commits_since.filter(|_| objection.head.is_some()) {
        Some(1) => format!("{by} asked for changes, 1 commit ago"),
        Some(commits) if commits > 1 => format!("{by} asked for changes, {commits} commits ago"),
        None if objection.head.is_some() => {
            format!("{by} asked for changes, before the branch was rewritten")
        }
        _ => format!("{by} asked for changes"),
    }
}

#[cfg(test)]
mod tests {
    use super::{super::test_support, *};
    use crate::github::{PullRequestCheck, RemoteValue, merging::MergeMethod};

    fn standing(against: Vec<Against>, held: Option<Held>) -> Standing {
        Standing {
            head: "a".repeat(40),
            base: "main".into(),
            methods: vec![MergeMethod::Squash],
            against,
            held,
            without_checks: false,
            failed: Vec::new(),
        }
    }

    fn reviewing(standing: Option<Standing>) -> State {
        let mut state = test_support::state().0.with_merging();
        drop(state.update(Action::Open(test_support::target(1))));
        let mut loaded = test_support::loaded(Vec::new(), Vec::new());
        loaded.merging = standing;
        test_support::finish_load(&mut state, loaded);
        // Merging leads only on the reader's own.
        state.context.as_mut().unwrap().viewer_is_author = true;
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
        let [note] = <[_; 1]>::try_from(state.merge_notes()).ok().unwrap();
        assert_eq!(
            super::super::tests::element_texts(note),
            ["ann asked for changes, 2 commits ago"]
        );
        assert!(!state.merging_leads(), "reviewing comes first");

        // Over the tabs too: the conversation doesn't always say who.
        let mut paged = state.with_descriptions(false);
        assert_eq!(paged.merge_notes().len(), 1);
        paged.show_activity_now(super::super::activity::tests::nothing_said());
        assert_eq!(paged.merge_notes().len(), 1);
    }

    #[test]
    fn checks_are_named_over_the_tabs_only_while_their_page_cannot() {
        let failing = standing(vec![Against::FailedCheck("test".into())], None);
        let mut state = reviewing(Some(failing)).with_descriptions(false);
        assert!(state.merge_notes().is_empty());
        state.activity.failed = Some("offline".into());
        assert_eq!(state.merge_notes().len(), 1);
        state.show_activity_now(super::super::activity::tests::nothing_said());
        assert!(state.merge_notes().is_empty());
    }

    /// An agent is told of the checks that failed, as they stand by now.
    #[test]
    fn an_agent_is_asked_about_the_checks_that_failed() {
        let mut failing = standing(
            vec![
                Against::FailedCheck("test".into()),
                Against::RunningCheck("lint".into()),
            ],
            None,
        );
        failing.failed.push(PullRequestCheck {
            bucket: RemoteValue("fail".into()),
            completed_at: None,
            description: String::new(),
            event: String::new(),
            link: Url::parse("https://github.com/o/r/actions/runs/1/job/2").unwrap(),
            name: "test".into(),
            started_at: None,
            state: RemoteValue("FAILURE".into()),
            workflow: "CI".into(),
            workflow_id: None,
        });
        let mut state = reviewing(Some(failing)).with_agents();
        drop(state.take_effects());
        drop(state.update_discussion(discussion_ui::Action::AskAboutChecks));
        let effects = state.take_effects();
        let [Effect::AskAbout(quote)] = &effects[..] else {
            panic!("{effects:?}");
        };
        assert!(quote.starts_with(
            "About 1 check that didn't pass, in the failed checks of pull request #1:\n"
        ));

        // They run again, which the page of the checks knows before the review
        // does.
        let mut state = state.with_descriptions(true);
        drop(state.update(Action::ShowPage(1, Page::Checks)));
        let asked = |state: &mut State| {
            drop(state.take_effects());
            drop(state.update_discussion(discussion_ui::Action::AskAboutChecks));
            state.take_effects()
        };
        assert_eq!(asked(&mut state), [Effect::AskAbout(quote.clone())]);
        state.show_activity_now(super::super::activity::tests::nothing_said());
        assert!(asked(&mut state).is_empty());
    }

    #[test]
    fn a_conflict_holds_it_back_and_one_github_is_working_out_does_not() {
        let held = reviewing(Some(standing(Vec::new(), Some(Held::Conflicts))));
        assert!(held.held().unwrap().contains("conflicts with main"));
        assert_eq!(held.merge_notes().len(), 1);
        let settling = reviewing(Some(standing(Vec::new(), Some(Held::Settling))));
        assert_eq!(settling.held(), None);
        assert_eq!(settling.merge_notes().len(), 1, "it isn't shown as ready");
        // A device's review says nothing of it; the question does.
        let unsaid = reviewing(None);
        assert!(unsaid.offers_merging() && unsaid.held().is_none());
        assert_eq!(unsaid.merge_notes().len(), 1);
        assert!(!held.merging_leads() && !settling.merging_leads() && !unsaid.merging_leads());
        let mut ready = reviewing(Some(standing(Vec::new(), None)));
        assert!(ready.merging_leads());
        assert!(ready.merge_notes().is_empty());
        ready.context.as_mut().unwrap().viewer_is_author = false;
        assert!(!ready.merging_leads(), "another's is there to be reviewed");
    }

    #[test]
    fn only_a_shell_that_merges_offers_it_and_only_while_it_is_open() {
        let mut state = reviewing(Some(standing(Vec::new(), None)));
        let key = PullRequestKey::new(test_support::target(1).repository, 1).unwrap();
        drop(state.take_effects());
        let asked = state.asked_to_merge().unwrap();
        assert_eq!(asked.pull_request, key);
        assert_eq!(
            asked.shown,
            Some("a".repeat(40)),
            "the commit the page shows"
        );
        drop(state.update(Action::Merge(asked.clone())));
        assert_eq!(state.take_effects(), [Effect::Merge(asked)]);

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

    #[test]
    fn merging_while_loading_supersedes_pre_merge_load_without_reverting_to_open() {
        let mut state = test_support::state().0.with_merging();
        let target = test_support::target(7);
        let key = PullRequestKey::new(target.repository.clone(), 7).unwrap();
        drop(state.update(Action::Open(target)));
        assert_eq!(state.load, LoadState::Loading);
        assert!(state.offers_merging());

        let stale_load = state.load_generation;
        let mut merged = test_support::pull_request(7);
        merged.state.0 = "MERGED".into();
        merged.updated_at = "2026-01-01T00:05:00Z".into();
        drop(state.merged(&key, &merged));
        assert_eq!(state.target().unwrap().pull_request.state.0, "MERGED");
        assert!(!state.offers_merging());
        assert_eq!(state.load, LoadState::Loading);
        assert!(!state.refreshing);
        assert_eq!(
            state.load_generation,
            stale_load + 1,
            "the pre-merge initial load is superseded"
        );

        let mut pre_merge = test_support::loaded(Vec::new(), Vec::new());
        pre_merge.pull_request = test_support::pull_request(7);
        pre_merge.pull_request.state.0 = "OPEN".into();
        drop(state.update(Action::Loaded {
            generation: state.generation,
            load: stale_load,
            result: Ok(Arc::new(pre_merge)),
        }));
        assert_eq!(
            state.target().unwrap().pull_request.state.0,
            "MERGED",
            "stale pre-merge load must not revert MERGED to OPEN"
        );
        assert!(!state.offers_merging());
        assert_eq!(state.load, LoadState::Loading);

        let mut post_merge = test_support::loaded(Vec::new(), Vec::new());
        post_merge.pull_request = merged;
        test_support::finish_load(&mut state, post_merge);
        assert_eq!(state.load, LoadState::Ready);
        assert_eq!(state.target().unwrap().pull_request.state.0, "MERGED");
        assert!(!state.offers_merging());
    }

    #[test]
    fn without_checks_is_noted_without_holding_back_merging() {
        let mut unchecked = standing(Vec::new(), None);
        unchecked.without_checks = true;
        let state = reviewing(Some(unchecked));
        assert!(state.offers_merging());
        assert!(state.merging_leads());
        assert_eq!(state.held(), None);
        let notes = state.merge_notes();
        assert_eq!(notes.len(), 1);
        let texts: Vec<String> = notes
            .into_iter()
            .flat_map(super::super::tests::element_texts)
            .collect();
        assert_eq!(texts, ["No checks"]);

        let mut held_unchecked = standing(Vec::new(), Some(Held::Conflicts));
        held_unchecked.without_checks = true;
        let held_state = reviewing(Some(held_unchecked));
        assert_eq!(held_state.merge_notes().len(), 1);
    }
}
