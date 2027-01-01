//! Why an Actions check failed, shown beneath it, with what can be done about
//! it: its jobs run again, or an agent asked.

use super::*;
use crate::{
    github::{LogPart, ReviewMutationOutcome, names_a_problem},
    pull_request_review::quotation,
};

/// How long GitHub has to show a run that was asked to run again as running.
const RERUN_SHOWS_WITHIN: Duration = Duration::from_secs(180);

#[derive(Default)]
pub(super) struct Log {
    open: bool,
    loading: bool,
    /// What the steps that failed said.
    steps: Option<Vec<FailedStep>>,
    failed: Option<String>,
}

pub(super) struct Rerun {
    /// The failed job it was asked for from, which the run replaces.
    job: u64,
    state: RerunState,
}

/// Runs asked to run again, by the pull request they were asked for in.
pub(super) type RerunsLeft = Vec<(GitHubRepoKey, u64, HashMap<u64, Rerun>)>;

enum RerunState {
    Asking,
    /// GitHub took it, and doesn't show it yet.
    Asked(Instant),
    Failed(String),
    /// Whether GitHub took it isn't known, only `why`, until the checks were
    /// read since.
    Unsure {
        why: String,
        read_since: bool,
    },
}

/// Why a run isn't known to run again.
#[derive(Debug, Clone)]
pub enum NotAsked {
    Refused(String),
    /// It may, all the same.
    Unsure(String),
}

impl NotAsked {
    pub(super) fn said(&self) -> &str {
        match self {
            Self::Refused(why) | Self::Unsure(why) => why,
        }
    }
}

impl Rerun {
    fn is_under_way(&self) -> bool {
        match &self.state {
            RerunState::Asking => true,
            RerunState::Asked(at) => at.elapsed() < RERUN_SHOWS_WITHIN,
            RerunState::Failed(_) | RerunState::Unsure { .. } => false,
        }
    }

    /// Whether it is still being found out if GitHub took it.
    fn is_unsure(&self) -> bool {
        matches!(
            self.state,
            RerunState::Unsure {
                read_since: false,
                ..
            }
        )
    }

    /// Whether asking again now could run the jobs twice.
    fn is_unsettled(&self) -> bool {
        self.is_under_way() || self.is_unsure()
    }
}

/// Whether `link` is to a page of `repository`. A check's author chooses its
/// link, which could name another's run.
pub(super) fn is_of(link: &Url, repository: &GitHubRepoKey) -> bool {
    let Ok(home) = Url::parse(&format!(
        "https://{}/{}/{}",
        repository.authority(),
        repository.owner,
        repository.name
    )) else {
        return false;
    };
    let named = |url: &Url| {
        url.path_segments()
            .map(|parts| parts.take(2).map(str::to_lowercase).collect::<Vec<_>>())
    };
    link.origin() == home.origin() && named(link) == named(&home)
}

/// What GitHub said, without the name of the program that asked it.
fn said(error: String) -> String {
    match error.strip_prefix("gh: ") {
        Some(said) => said.to_owned(),
        None => error,
    }
}

/// What GitHub said as it failed, or else what became of asking it.
fn reason(failure: &crate::process::ProcessFailure) -> String {
    said(
        failure
            .stderr_reason()
            .unwrap_or_else(|| failure.message.clone()),
    )
}

/// What `step` said, as it was printed, with the lines that name a problem in
/// red. A long line goes on beneath itself, since its end is often what says
/// where.
fn log_view(step: &FailedStep) -> Element<'_, super::super::Action> {
    use iced::widget::text::{Span, Wrapping};
    let theme = cosmic::theme::active();
    let mut spans: Vec<Span<'_, ()>> = Vec::new();
    for part in &step.parts {
        match part {
            LogPart::Lines(lines) => {
                for line in lines {
                    spans.push(Span::new(format!("{line}\n")).color_maybe(
                        names_a_problem(line).then(|| design::destructive_color(&theme)),
                    ));
                }
            }
            LogPart::LeftOut(_) => spans
                .push(Span::new(format!("{part}\n")).color_maybe(design::muted_text(&theme).color)),
        }
    }
    if let Some(last) = spans.last_mut() {
        last.text = last.text.trim_end().to_owned().into();
    }
    let text = crate::text_selection::rich::<(), super::super::Action>(spans)
        .font(iced::Font::MONOSPACE)
        .size(design::text_description())
        .wrapping(Wrapping::WordOrGlyph);
    crate::text_selection::scope(
        widget::container(text)
            .padding([space::S, space::M])
            .width(Length::Fill)
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_S; 4],
                true,
            )),
    )
}

impl Check {
    /// The run and job whose log says why it failed.
    pub(super) fn failed_job(&self) -> Option<(u64, u64)> {
        self.run_and_job
            .filter(|_| self.state == Some(CheckState::Failed))
    }
}

impl Activity {
    /// Whether a run was asked to run again and GitHub doesn't show it yet.
    pub(super) fn awaits_rerun(&self) -> bool {
        self.reruns.values().any(Rerun::is_under_way)
    }

    /// Whether `run` can't be asked to run again just now.
    fn is_rerunning(&self, run: u64) -> bool {
        self.reruns.get(&run).is_some_and(Rerun::is_under_way)
    }

    /// Whether it is still being found out if `run` runs again.
    fn is_unsure_of(&self, run: u64) -> bool {
        self.reruns.get(&run).is_some_and(Rerun::is_unsure)
    }

    /// Keeps what was asked for in pull request `number`, which is left, where
    /// GitHub doesn't show it yet.
    pub(super) fn leave_reruns(&mut self, repository: &GitHubRepoKey, number: u64) {
        self.reruns_left
            .push((repository.clone(), number, std::mem::take(&mut self.reruns)));
        self.reruns_left.retain_mut(|(_, _, reruns)| {
            reruns.retain(|_, rerun| rerun.is_unsettled());
            !reruns.is_empty()
        });
    }

    /// Takes back what [`Self::leave_reruns`] kept of it.
    pub(in crate::pull_request_review) fn return_to_reruns(
        &mut self,
        repository: &GitHubRepoKey,
        number: u64,
    ) {
        let left = self
            .reruns_left
            .iter()
            .position(|(of, other, _)| of.same_repository(repository) && *other == number);
        if let Some(left) = left {
            self.reruns = self.reruns_left.swap_remove(left).2;
            self.reruns.retain(|_, rerun| rerun.is_unsettled());
        }
    }

    /// The `run` asked for, in whichever pull request.
    fn rerun_mut(&mut self, run: u64) -> Option<&mut Rerun> {
        self.reruns.get_mut(&run).or_else(|| {
            self.reruns_left
                .iter_mut()
                .find_map(|(_, _, reruns)| reruns.get_mut(&run))
        })
    }

    /// The checks were read. A read asked for before a rerun came to be in
    /// doubt is never taken, so this one says whether its jobs run.
    pub(super) fn settle_reruns(&mut self) {
        for rerun in self.reruns.values_mut() {
            if let RerunState::Unsure { read_since, .. } = &mut rerun.state {
                *read_since = true;
            }
        }
    }

    /// Forgets what was known of jobs that are no longer among the checks.
    pub(super) fn forget_replaced_jobs(&mut self) {
        let jobs: HashSet<u64> = self
            .checks
            .iter()
            .filter_map(Check::failed_job)
            .map(|(_, job)| job)
            .collect();
        self.logs.retain(|job, _| jobs.contains(job));
        self.reruns.retain(|_, rerun| jobs.contains(&rerun.job));
    }

    fn check_of(&self, job: u64) -> Option<&Check> {
        self.checks
            .iter()
            .find(|check| check.failed_job().is_some_and(|(_, failed)| failed == job))
    }
}

impl State {
    /// The job of the one check that failed, if its log says why.
    pub(super) fn only_failure(&self) -> Option<u64> {
        let mut failed = self
            .activity
            .checks
            .iter()
            .filter(|check| check.state == Some(CheckState::Failed));
        let (only, None) = (failed.next()?, failed.next()) else {
            return None;
        };
        only.failed_job().map(|(_, job)| job)
    }

    /// Shows why the one check that failed did as its page opens, unless the
    /// person hid that before.
    pub(in crate::pull_request_review) fn show_only_failure(&mut self) -> ActionTask {
        if self.shown_page() != Page::Checks || !self.shows_description() {
            return ActionTask::none();
        }
        match self.only_failure() {
            Some(job) if !self.activity.logs.contains_key(&job) => self.show_log(job),
            _ => ActionTask::none(),
        }
    }

    pub(super) fn show_log(&mut self, job: u64) -> ActionTask {
        if self.activity.check_of(job).is_none() {
            return ActionTask::none();
        }
        let log = self.activity.logs.entry(job).or_default();
        log.open = !log.open;
        if log.open {
            self.read_log(job)
        } else {
            ActionTask::none()
        }
    }

    /// Reads why `job` failed, unless that is known or on its way.
    pub(super) fn read_log(&mut self, job: u64) -> ActionTask {
        let (Some(target), Some(log)) = (&self.target, self.activity.logs.get_mut(&job)) else {
            return ActionTask::none();
        };
        // GitHub may not have it yet, so that there is none isn't final.
        if log.loading || log.steps.as_ref().is_some_and(|steps| !steps.is_empty()) {
            return ActionTask::none();
        }
        log.loading = true;
        log.steps = None;
        log.failed = None;
        let generation = self.generation;
        let repository = target.repository.clone();
        let api = Arc::clone(&self.api);
        let cancellation = self.cancellation.clone();
        ActionTask::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    api.failed_log(&repository, job, &cancellation)
                        .map_err(|error| said(error.reported_detail()))
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                super::super::Action::Activity(Action::LogRead {
                    generation,
                    job,
                    result,
                })
            },
            |action| action,
        )
    }

    pub(super) fn log_read(
        &mut self,
        generation: u64,
        job: u64,
        result: Result<Vec<FailedStep>, String>,
    ) -> ActionTask {
        if generation != self.generation {
            return ActionTask::none();
        }
        if let Some(log) = self.activity.logs.get_mut(&job) {
            log.loading = false;
            match result {
                Ok(steps) => log.steps = Some(steps),
                Err(error) => log.failed = Some(error),
            }
        }
        ActionTask::none()
    }

    /// The runs with jobs that failed, each with one of them.
    fn failed_runs(&self) -> std::collections::BTreeMap<u64, u64> {
        self.activity
            .checks
            .iter()
            .filter_map(Check::failed_job)
            .collect()
    }

    /// Whether a job of `run` is still to finish. GitHub takes no more of a run
    /// than it is through with.
    fn is_unfinished(&self, run: u64) -> bool {
        self.activity.checks.iter().any(|check| {
            check.state == Some(CheckState::Pending)
                && check.run_and_job.is_some_and(|(other, _)| other == run)
        })
    }

    fn can_rerun(&self, run: u64) -> bool {
        !self.activity.is_rerunning(run)
            && !self.activity.is_unsure_of(run)
            && !self.is_unfinished(run)
    }

    /// Has every run that failed and can run its failed jobs again do so.
    pub(super) fn rerun_failed(&mut self) -> ActionTask {
        let runs = self.failed_runs();
        ActionTask::batch(
            runs.into_iter()
                .filter(|(run, _)| self.can_rerun(*run))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|(_, job)| self.rerun(job)),
        )
    }

    /// What runs the failed jobs again, where there are any.
    pub(super) fn rerun_control(&self) -> Option<Element<'_, super::super::Action>> {
        let runs = self.failed_runs();
        if runs.is_empty() {
            return None;
        }
        let ready = runs.keys().any(|run| self.can_rerun(*run));
        let under_way = !ready && runs.keys().any(|run| self.activity.is_rerunning(*run));
        let unsure =
            !ready && !under_way && runs.keys().any(|run| self.activity.is_unsure_of(*run));
        let again = crate::ui_controls::button::secondary("Re-run failed jobs")
            .instead("Running again…", under_way)
            .instead("Checking…", unsure)
            .on_press_maybe(ready.then_some(super::super::Action::Activity(Action::Rerun)));
        Some(if ready || under_way || unsure {
            again.into()
        } else {
            again
                .disabled_reason("The rest of its run hasn’t finished")
                .into()
        })
    }

    /// Why GitHub runs no jobs again, or may not, each reason once.
    pub(super) fn rerun_refused(&self) -> Option<Element<'_, super::super::Action>> {
        let reasons: std::collections::BTreeSet<&str> = self
            .activity
            .reruns
            .values()
            .filter_map(|rerun| match &rerun.state {
                RerunState::Failed(why) | RerunState::Unsure { why, .. } => Some(why.as_str()),
                RerunState::Asking | RerunState::Asked(_) => None,
            })
            .collect();
        (!reasons.is_empty()).then(|| {
            widget::column::with_children(reasons.into_iter().map(|why| {
                design::body(why)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into()
            }))
            .spacing(space::XS)
            .padding([0.0, space::S])
            .into()
        })
    }

    fn rerun(&mut self, job: u64) -> ActionTask {
        let Some(target) = &self.target else {
            return ActionTask::none();
        };
        let Some((run, _)) = self.activity.check_of(job).and_then(Check::failed_job) else {
            return ActionTask::none();
        };
        if self.activity.is_rerunning(run) || self.activity.is_unsure_of(run) {
            return ActionTask::none();
        }
        self.activity.reruns.insert(
            run,
            Rerun {
                job,
                state: RerunState::Asking,
            },
        );
        let generation = self.generation;
        let number = target.pull_request.number;
        let repository = target.repository.clone();
        let api = Arc::clone(&self.api);
        // Leaving the page doesn't take back what was asked for.
        let cancellation = CancellationToken::new();
        ActionTask::perform(
            async move {
                let refused = |why: String| {
                    NotAsked::Refused(format!("GitHub didn’t run the jobs again: {why}"))
                };
                let unsure = |why: String| {
                    NotAsked::Unsure(format!(
                        "Couldn’t confirm that GitHub is running the jobs again. {why}"
                    ))
                };
                let result = tokio::task::spawn_blocking(move || {
                    match api.rerun_failed_jobs(&repository, run, &cancellation) {
                        Ok(ReviewMutationOutcome::Applied(())) => Ok(()),
                        Ok(ReviewMutationOutcome::NotApplied { failure }) => {
                            Err(refused(reason(&failure)))
                        }
                        Ok(ReviewMutationOutcome::OutcomeUnknown { failure }) => {
                            Err(unsure(reason(&failure)))
                        }
                        Err(error) => Err(refused(said(error.reported_detail()))),
                    }
                })
                .await
                .unwrap_or_else(|error| Err(unsure(error.to_string())));
                super::super::Action::Activity(Action::RerunAnswered {
                    generation,
                    number,
                    run,
                    result,
                })
            },
            |action| action,
        )
    }

    pub(super) fn rerun_answered(
        &mut self,
        generation: u64,
        number: u64,
        run: u64,
        result: Result<(), NotAsked>,
    ) -> ActionTask {
        // The pull request may have been left, and may be open again since.
        let here = self.activity.reruns.contains_key(&run);
        if generation != self.generation
            && !here
            && let Err(why) = &result
        {
            self.effects.push(super::super::Effect::Refused(
                super::super::viewed::refused_in(number, why.said()),
            ));
        }
        let Some(rerun) = self.activity.rerun_mut(run) else {
            return ActionTask::none();
        };
        match result {
            Ok(()) => {
                rerun.state = RerunState::Asked(Instant::now());
                if !here {
                    return ActionTask::none();
                }
                // In place of a read under way, which may have begun before.
                self.activity.outdate();
                self.refresh_activity(true)
            }
            Err(NotAsked::Refused(error)) => {
                rerun.state = RerunState::Failed(error);
                ActionTask::none()
            }
            Err(NotAsked::Unsure(error)) => {
                rerun.state = RerunState::Unsure {
                    why: error,
                    read_since: false,
                };
                if !here {
                    return ActionTask::none();
                }
                // In place of a read under way, which may have begun before.
                self.load_activity()
            }
        }
    }

    /// The logs that are open and read, quoted for an agent.
    pub(in crate::pull_request_review) fn logs_shown(&self) -> Option<String> {
        let target = self.target.as_ref()?;
        let quotes: Vec<String> = self
            .open_logs()
            .map(|(check, steps)| quotation::failed_log(&check.name, &check.link, steps, target))
            .collect();
        (!quotes.is_empty()).then(|| quotes.join("\n"))
    }

    /// Whether [`Self::logs_shown`] has any.
    pub(in crate::pull_request_review) fn shows_logs(&self) -> bool {
        self.open_logs().next().is_some()
    }

    fn open_logs(&self) -> impl Iterator<Item = (&Check, &Vec<FailedStep>)> {
        self.activity.checks.iter().filter_map(|check| {
            let (_, job) = check.failed_job()?;
            let log = self.activity.logs.get(&job).filter(|log| log.open)?;
            let steps = log.steps.as_ref().filter(|steps| !steps.is_empty())?;
            Some((check, steps))
        })
    }

    /// `check`, and beneath one that failed why it did, once that is open.
    pub(super) fn check_view<'a>(&'a self, check: &'a Check) -> Element<'a, super::super::Action> {
        let Some((_, job)) = check.failed_job() else {
            return check.view(None);
        };
        let log = self.activity.logs.get(&job).filter(|log| log.open);
        let row = check.view(Some((job, log.is_some())));
        let Some(log) = log else {
            return row;
        };
        let words = |text: &'a str| {
            design::body(text)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .class(cosmic::theme::Text::Custom(design::muted_text))
        };
        let empty = log.steps.as_ref().is_some_and(Vec::is_empty);
        let first = log.steps.as_ref().and_then(|steps| steps.first());
        let head = if log.loading {
            "Reading the log…"
        } else if log.failed.is_some() {
            "Couldn’t read the log."
        } else if empty {
            "GitHub kept no log of what failed."
        } else {
            first.map_or("", |step| step.name.as_str())
        };
        // What it is of, with the whole of it a press away.
        let head = widget::row::with_capacity(2)
            .push(words(head).width(Length::Fill))
            .push(
                icon_button(Icon::PopOut, "Open on GitHub")
                    .compact()
                    .on_press(super::super::Action::OpenUrl(check.link.clone())),
            )
            .spacing(space::S)
            .align_y(Alignment::Center);
        let mut shown = widget::column::with_capacity(4)
            .push(head)
            .spacing(space::XS);
        if let Some(error) = log.failed.as_ref().filter(|_| !log.loading) {
            shown = shown.push(words(error));
        }
        for (index, step) in log.steps.iter().flatten().enumerate() {
            if index > 0 && !step.name.is_empty() {
                shown = shown.push(words(&step.name));
            }
            shown = shown.push(log_view(step));
        }
        if !log.loading && (log.failed.is_some() || empty) {
            shown = shown.push(
                crate::ui_controls::button::secondary("Try again")
                    .on_press(super::super::Action::Activity(Action::ReadLogAgain(job))),
            );
        }
        // Beneath the check's name.
        widget::column::with_capacity(2)
            .push(row)
            .push(widget::container(shown).padding(iced::Padding {
                top: 0.0,
                right: space::S,
                bottom: space::M,
                left: 4.0 * space::S,
            }))
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::{super::super::test_support, *};
    use crate::github::{PullRequestCheck, RemoteValue};

    fn check(job: u64, state: &str) -> PullRequestCheck {
        PullRequestCheck {
            name: "test".into(),
            link: Url::parse(&format!("https://github.com/o/r/actions/runs/5/job/{job}")).unwrap(),
            started_at: None,
            completed_at: None,
            bucket: RemoteValue(
                if state == "FAILURE" {
                    "fail"
                } else {
                    "pending"
                }
                .into(),
            ),
            description: String::new(),
            event: String::new(),
            state: RemoteValue(state.into()),
            workflow: "CI".into(),
            workflow_id: None,
        }
    }

    fn with_checks(state: &mut State, checks: Vec<PullRequestCheck>) {
        state.show_activity_now(PullRequestActivity {
            head_oid: "a".repeat(40),
            labels: Vec::new(),
            assignees: Vec::new(),
            milestone: None,
            reviewers: Vec::new(),
            closes: Vec::new(),
            checks,
            unlisted_checks: 0,
            entries: Vec::new(),
            earlier: false,
        });
    }

    fn act(state: &mut State, action: Action) {
        drop(state.update(super::super::super::Action::Activity(action)));
    }

    #[test]
    fn a_failed_check_shows_its_log_runs_again_and_is_forgotten_once_replaced() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true).with_agents();
        state.target = Some(test_support::target(7));
        with_checks(&mut state, vec![check(8, "FAILURE")]);

        act(&mut state, Action::ShowLog(8));
        assert!(state.activity.logs[&8].loading);
        let generation = state.generation;
        act(
            &mut state,
            Action::LogRead {
                generation,
                job: 8,
                result: Ok(vec![FailedStep {
                    name: "Run tests".into(),
                    parts: vec![LogPart::Lines(vec!["thread panicked at a.rs".into()])],
                }]),
            },
        );
        let quote = state.logs_shown().unwrap();
        assert!(
            quote.contains("Step Run tests:\nthread panicked at a.rs\n"),
            "{quote}"
        );
        assert!(quote.contains("https://github.com/o/r/actions/runs/5/job/8"));

        act(&mut state, Action::Rerun);
        assert!(state.activity.awaits_rerun());
        act(
            &mut state,
            Action::RerunAnswered {
                generation,
                number: 7,
                run: 5,
                result: Err(NotAsked::Refused(
                    "This workflow run cannot be rerun".into(),
                )),
            },
        );
        assert!(!state.activity.is_rerunning(5), "it can be asked for again");
        act(&mut state, Action::Rerun);
        act(
            &mut state,
            Action::RerunAnswered {
                generation,
                number: 7,
                run: 5,
                result: Err(NotAsked::Unsure("unexpected EOF".into())),
            },
        );
        assert!(state.activity.is_unsure_of(5));
        act(&mut state, Action::Rerun);
        assert!(
            !state.activity.is_rerunning(5),
            "not before the checks are read again"
        );
        let read = |state: &State, result| Action::Loaded {
            generation: state.generation,
            read: state.activity.asked,
            result,
        };
        let failed = read(&state, Err("offline".into()));
        act(&mut state, failed);
        assert!(state.activity.is_unsure_of(5), "that read says nothing");
        let same = Arc::clone(state.activity.read.as_ref().unwrap());
        drop(state.load_activity());
        let answered = read(&state, Ok(same));
        act(&mut state, answered);
        assert!(!state.activity.is_unsure_of(5));
        act(&mut state, Action::Rerun);
        assert!(state.activity.is_rerunning(5));
        act(
            &mut state,
            Action::RerunAnswered {
                generation,
                number: 7,
                run: 5,
                result: Ok(()),
            },
        );
        assert!(state.activity.is_due(Instant::now()));

        // The job GitHub runs in its place has another number.
        with_checks(&mut state, vec![check(9, "IN_PROGRESS")]);
        assert!(state.activity.logs.is_empty());
        assert!(!state.activity.awaits_rerun());
    }

    /// Leaving a pull request doesn't take back what was asked for there, so
    /// coming back before GitHub shows it offers no second run.
    #[test]
    fn a_run_asked_for_again_is_still_under_way_on_coming_back() {
        use super::super::super::Action as Review;
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        let open = |state: &mut State, number: u64| {
            drop(state.update(Review::Open(test_support::target(number))));
        };
        let answer = |state: &mut State, generation: u64, result| {
            act(
                state,
                Action::RerunAnswered {
                    generation,
                    number: 7,
                    run: 5,
                    result,
                },
            );
        };
        open(&mut state, 7);
        with_checks(&mut state, vec![check(8, "FAILURE")]);
        act(&mut state, Action::Rerun);
        let asked_in = state.generation;

        // Another's checks say nothing of it, and wait for none.
        open(&mut state, 8);
        with_checks(&mut state, vec![check(20, "FAILURE")]);
        assert!(!state.activity.awaits_rerun());
        open(&mut state, 7);
        with_checks(&mut state, vec![check(8, "FAILURE")]);
        assert!(state.activity.is_rerunning(5), "not answered yet");
        assert!(!state.can_rerun(5));

        // GitHub takes it while the pull request is left again.
        open(&mut state, 8);
        answer(&mut state, asked_in, Ok(()));
        open(&mut state, 7);
        with_checks(&mut state, vec![check(8, "FAILURE")]);
        assert!(!state.can_rerun(5), "GitHub doesn’t show it yet");
        with_checks(&mut state, vec![check(9, "FAILURE")]);
        assert!(state.can_rerun(5), "it ran, and failed again");

        // Refused meanwhile, the pull request is named with what went wrong,
        // and the jobs can be asked for again.
        act(&mut state, Action::Rerun);
        let asked_in = state.generation;
        open(&mut state, 8);
        drop(state.take_effects());
        answer(
            &mut state,
            asked_in,
            Err(NotAsked::Refused("Not allowed".into())),
        );
        assert_eq!(
            state.take_effects(),
            [super::super::super::Effect::Refused(
                "Pull request #7: Not allowed".into()
            )]
        );
        open(&mut state, 7);
        with_checks(&mut state, vec![check(9, "FAILURE")]);
        assert!(state.can_rerun(5));
    }

    #[test]
    fn the_only_failure_is_open_as_the_checks_are_shown_until_it_is_hidden() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        state.target = Some(test_support::target(7));
        let show = |state: &mut State, page| {
            drop(state.update(super::super::super::Action::ShowPage(7, page)));
        };
        with_checks(&mut state, vec![check(8, "FAILURE"), check(9, "FAILURE")]);
        show(&mut state, Page::Checks);
        assert!(state.activity.logs.is_empty(), "neither is chosen for them");
        show(&mut state, Page::Conversation);
        with_checks(
            &mut state,
            vec![check(8, "FAILURE"), check(9, "IN_PROGRESS")],
        );
        assert!(state.activity.logs.is_empty());
        show(&mut state, Page::Checks);
        assert!(state.activity.logs[&8].open);
        act(&mut state, Action::ShowLog(8));
        show(&mut state, Page::Conversation);
        show(&mut state, Page::Checks);
        assert!(!state.activity.logs[&8].open);
    }

    #[test]
    fn a_log_that_could_not_be_read_says_why_and_is_read_again() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        state.target = Some(test_support::target(7));
        with_checks(&mut state, vec![check(8, "FAILURE")]);
        act(&mut state, Action::ShowLog(8));
        let generation = state.generation;
        act(
            &mut state,
            Action::LogRead {
                generation,
                job: 8,
                result: Err(said("gh: Must have admin rights (HTTP 403)".into())),
            },
        );
        let texts = crate::pull_request_review::tests::element_texts(
            state.check_view(&state.activity.checks[0]),
        );
        for shown in ["Must have admin rights (HTTP 403)", "Try again"] {
            assert!(texts.iter().any(|text| text == shown), "{shown}: {texts:?}");
        }
        act(&mut state, Action::ReadLogAgain(8));
        assert!(state.activity.logs[&8].loading && state.activity.logs[&8].failed.is_none());
        // GitHub may not have it yet.
        act(
            &mut state,
            Action::LogRead {
                generation,
                job: 8,
                result: Ok(Vec::new()),
            },
        );
        act(&mut state, Action::ReadLogAgain(8));
        assert!(state.activity.logs[&8].loading);
    }

    #[test]
    fn only_this_repository_s_runs_are_read_and_run_again() {
        let repository = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
        let of = |link: &str| is_of(&Url::parse(link).unwrap(), &repository);
        assert!(of("https://github.com/O/r/actions/runs/1/job/2"));
        assert!(!of("https://github.com/o/other/actions/runs/1/job/2"));
        assert!(!of("https://ci.example/o/r/actions/runs/1/job/2"));
    }

    #[test]
    fn every_run_that_failed_runs_again_at_once_but_one_that_goes_on() {
        let (state, _) = test_support::state();
        let mut state = state.with_descriptions(true);
        state.target = Some(test_support::target(7));
        let of = |run: u64, job: u64, state: &str| {
            let mut check = check(job, state);
            check.link = Url::parse(&format!(
                "https://github.com/o/r/actions/runs/{run}/job/{job}"
            ))
            .unwrap();
            check
        };
        with_checks(&mut state, vec![check(8, "IN_PROGRESS")]);
        assert!(state.rerun_control().is_none(), "nothing failed");
        with_checks(
            &mut state,
            vec![
                of(1, 10, "FAILURE"),
                of(1, 11, "FAILURE"),
                of(2, 20, "FAILURE"),
                of(3, 30, "FAILURE"),
                of(3, 31, "IN_PROGRESS"),
            ],
        );
        act(&mut state, Action::Rerun);
        let mut asked: Vec<u64> = state.activity.reruns.keys().copied().collect();
        asked.sort_unstable();
        assert_eq!(asked, [1, 2]);
    }
}
