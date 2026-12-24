//! Bounded prompt results, frozen before a deferred provider decision arrives.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    process::ExitStatus,
};

use crate::{
    agent_execution::{
        MAX_DIAGNOSTIC_BYTES, MAX_RESULT_BYTES, ProviderExit, ResultSummary, State, Update,
        taken_into_key,
    },
    chat::{Event, ItemContent, Phase, Role, Usage},
    model::RunId,
    notifications::Kind,
};

#[derive(Default)]
pub(super) struct Tracker {
    active: Option<RunId>,
    runs: BTreeMap<RunId, Capture>,
    /// Runs whose prompts went into another's turn, each with that run. They
    /// end with it, and what the agent answers is only that run's.
    taken: Vec<(RunId, RunId)>,
    /// The run that ended last, and how: the provider can say that it took a
    /// prompt into a turn after it said that the turn ended.
    last: Option<(RunId, State)>,
}

#[derive(Default)]
struct Capture {
    order: Vec<String>,
    text: BTreeMap<String, String>,
    /// Items known to be progress notes, whose later text is not the reply.
    commentary: BTreeSet<String>,
    bytes: usize,
    truncated: bool,
    diagnostic: Option<String>,
    result: Option<ResultSummary>,
    waiting: bool,
    provisional: bool,
}

impl Tracker {
    pub fn active(&self) -> Option<RunId> {
        self.active
    }
    /// Whether `run` has a turn here, or was the last to end.
    pub fn knows(&self, run: RunId) -> bool {
        self.runs.contains_key(&run) || self.last.is_some_and(|(last, _)| last == run)
    }

    /// The agent took the prompts of `runs` into the turn of `into`, one this
    /// [knows](Self::knows).
    pub fn take_into(&mut self, runs: &[RunId], into: RunId) -> Vec<(RunId, Update)> {
        let mut updates = Vec::new();
        for &run in runs.iter().filter(|&&run| run != into) {
            let provider_key = taken_into_key(into);
            updates.push((run, Update::Started { provider_key }));
            self.taken.push((run, into));
        }
        if let Some((last, state)) = self.last
            && last == into
        {
            updates.extend(self.end_taken(into, state));
        }
        updates
    }

    /// Ends what the turn of `into` took in, as that turn ended.
    fn end_taken(&mut self, into: RunId, state: State) -> Vec<(RunId, Update)> {
        self.last = Some((into, state));
        self.taken
            .extract_if(.., |(_, by)| *by == into)
            .map(|(run, _)| {
                let result = ResultSummary::default();
                (run, Update::Finished { state, result })
            })
            .collect()
    }

    pub fn activity(&mut self, state: crate::agent::ActivityState) -> Option<(RunId, Update)> {
        let run = self.active?;
        let capture = self.runs.get_mut(&run)?;
        let waiting = state.waits_on_user();
        if capture.waiting == waiting {
            return None;
        }
        capture.waiting = waiting;
        Some((
            run,
            if waiting {
                Update::Waiting
            } else {
                Update::Resumed
            },
        ))
    }

    /// A known abnormal exit fails unsettled runs. An explicit close takes
    /// precedence, and a clean or unconfirmed exit leaves them interrupted.
    /// `last_error` is the last line the provider wrote to stderr.
    pub fn ended(
        &mut self,
        cancelled: bool,
        exit: Option<ExitStatus>,
        last_error: Option<&str>,
        usage: Usage,
        without_usage: Option<RunId>,
    ) -> Vec<(RunId, Update)> {
        let runs = self.runs.keys().copied().collect::<Vec<_>>();
        if runs.is_empty() {
            return Vec::new();
        }
        let (state, diagnostic) = if cancelled {
            (
                State::Cancelled,
                "The agent was closed before its provider reported a final result".into(),
            )
        } else if let Some(exit) = exit.and_then(ProviderExit::of) {
            let mut diagnostic = exit.diagnostic();
            if let Some(line) = last_error {
                diagnostic.push_str(". Its last error output: ");
                diagnostic.push_str(line);
            }
            (State::Failed, diagnostic)
        } else {
            (
                State::Interrupted,
                "The provider exited before reporting this prompt's final result".into(),
            )
        };
        let mut updates = Vec::new();
        for run in runs {
            if let Some(capture) = self
                .runs
                .get_mut(&run)
                .filter(|capture| capture.provisional)
            {
                capture.discard(None);
            }
            let usage = if without_usage == Some(run) {
                Usage::default()
            } else {
                usage.clone()
            };
            if self.settle(run, usage).is_err() {
                continue;
            }
            if let Some(mut result) = self.runs.remove(&run).and_then(|capture| capture.result) {
                result.diagnostic = Some(diagnostic.clone());
                updates.push((run, Update::Finished { state, result }));
                updates.extend(self.end_taken(run, state));
            }
        }
        updates
    }

    pub fn start(&mut self, run: RunId, key: String) -> Result<Update, String> {
        if self.active.is_some() || self.runs.contains_key(&run) || self.runs.len() >= 8 {
            return Err("Agent execution result capacity or active-turn ownership exceeded".into());
        }
        self.active = Some(run);
        self.runs.insert(run, Capture::default());
        Ok(Update::Started { provider_key: key })
    }

    pub fn set_provisional(&mut self, run: RunId, provisional: bool) -> Result<(), String> {
        self.runs
            .get_mut(&run)
            .ok_or("Unknown provisional agent execution")?
            .provisional = provisional;
        Ok(())
    }

    pub fn discard_capture(&mut self, run: RunId, diagnostic: Option<&str>) -> Result<(), String> {
        self.runs
            .get_mut(&run)
            .ok_or("Unknown agent execution capture")?
            .discard(diagnostic);
        Ok(())
    }

    pub fn observe(&mut self, run: RunId, event: &Event) {
        let Some(capture) = self.runs.get_mut(&run) else {
            return;
        };
        if let Some(result) = &mut capture.result {
            // An exact deferred outcome can supply a missing reason after
            // the run's text and usage have frozen.
            if result.diagnostic.is_none()
                && let Event::Error {
                    message,
                    fatal: false,
                } = event
            {
                let message = bounded(message, MAX_DIAGNOSTIC_BYTES);
                result.diagnostic = (!message.trim().is_empty()).then(|| message.to_owned());
            }
            return;
        }
        match event {
            Event::Item(item) if item.role == Role::Assistant => match &item.content {
                // The agent's progress notes between steps are not its
                // reply. Their streamed text carries no phase, so what it
                // added goes once the item says what it is, and what an
                // item that opened as one goes on to stream stays out.
                ItemContent::Text {
                    phase: Phase::Commentary,
                    ..
                } => capture.mark_commentary(&item.id),
                ItemContent::Text {
                    text,
                    thinking: false,
                    ..
                } => capture.put(&item.id, text, false),
                _ => {}
            },
            Event::TextDelta {
                id,
                role: Role::Assistant,
                thinking: false,
                delta,
            } if !capture.commentary.contains(id) => capture.put(id, delta, true),
            Event::ItemsRemoved { ids } => {
                for id in ids {
                    capture.remove(id);
                    capture.commentary.remove(id);
                }
            }
            Event::Error { message, .. } => {
                capture.diagnostic = Some(bounded(message, MAX_DIAGNOSTIC_BYTES).to_owned());
            }
            _ => {}
        }
    }

    pub fn settle(&mut self, run: RunId, usage: Usage) -> Result<(), String> {
        let capture = self
            .runs
            .get_mut(&run)
            .ok_or("Unknown agent execution settlement")?;
        if capture.result.is_none() {
            let text = capture
                .order
                .iter()
                .filter_map(|id| capture.text.get(id))
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n");
            let mut result = ResultSummary {
                text,
                truncated: capture.truncated,
                usage,
                diagnostic: capture.diagnostic.take(),
            };
            result.bound();
            capture.result = Some(result);
            capture.text.clear();
            capture.order.clear();
            capture.bytes = 0;
        }
        if self.active == Some(run) {
            self.active = None;
        }
        Ok(())
    }

    /// Ends `run`, and with it each run whose prompt its turn took in.
    pub fn finish(&mut self, run: RunId, outcome: Kind) -> Result<Vec<(RunId, Update)>, String> {
        let state = match outcome {
            Kind::Succeeded => State::Succeeded,
            Kind::Failed => State::Failed,
            Kind::Cancelled => State::Cancelled,
            Kind::Interrupted => State::Interrupted,
            Kind::Waiting
            | Kind::ReviewRequested
            | Kind::MessageReceived
            | Kind::AutomationPaused
            | Kind::AutomationBlocked
            | Kind::NotResumed
            | Kind::MergedWorktree => {
                return Err("Attention is not a confirmed provider outcome".into());
            }
        };
        let Entry::Occupied(mut capture) = self.runs.entry(run) else {
            return Err("Unknown agent execution outcome".into());
        };
        let mut result = capture
            .get_mut()
            .result
            .take()
            .ok_or("Agent outcome arrived before settlement")?;
        capture.remove();
        if state == State::Succeeded {
            result.diagnostic = None;
        }
        let mut updates = vec![(run, Update::Finished { state, result })];
        updates.extend(self.end_taken(run, state));
        Ok(updates)
    }
}

impl Capture {
    fn discard(&mut self, diagnostic: Option<&str>) {
        *self = Self {
            result: Some(ResultSummary {
                diagnostic: diagnostic.map(str::to_owned),
                ..ResultSummary::default()
            }),
            ..Self::default()
        };
    }

    fn put(&mut self, id: &str, text: &str, append: bool) {
        if !self.text.contains_key(id) {
            if self.text.len() >= 1024 || id.len() > 1024 {
                self.truncated = true;
                return;
            }
            self.order.push(id.to_owned());
        }
        let entry = self.text.entry(id.to_owned()).or_default();
        if !append {
            self.bytes -= entry.len();
            entry.clear();
        }
        let remaining = MAX_RESULT_BYTES.saturating_sub(self.bytes);
        let part = bounded(text, remaining);
        self.truncated |= part.len() != text.len();
        entry.push_str(part);
        self.bytes += part.len();
    }

    /// Marks `id` a progress note, leaving its text out of the reply. As
    /// many notes are remembered as messages are kept; past that, what a
    /// note streams later may reach the reply, which then says it is not
    /// exactly what the agent answered.
    fn mark_commentary(&mut self, id: &str) {
        self.remove(id);
        if self.commentary.len() < 1024 && id.len() <= 1024 {
            self.commentary.insert(id.to_owned());
        } else if !self.commentary.contains(id) {
            self.truncated = true;
        }
    }

    fn remove(&mut self, id: &str) {
        if let Some(text) = self.text.remove(id) {
            self.bytes -= text.len();
            self.order.retain(|known| known != id);
        }
    }
}

fn bounded(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// How much of the end of what a provider printed as errors is kept.
pub(super) const STDERR_KEPT: usize = 16_384;

/// The last line of `printed`, the end of what a provider printed as errors,
/// that says something, without the credentials it names. Of a line whose
/// start is gone nothing is said: the start can be what marks a credential.
pub(super) fn last_error_line(printed: &[u8]) -> Option<String> {
    let whole = if printed.len() < STDERR_KEPT {
        printed
    } else {
        let cut = printed.iter().position(|&byte| byte == b'\n')?;
        &printed[cut + 1..]
    };
    let line = crate::process::last_readable_line(whole)?;
    Some(crate::chat::redact_credentials(&line).unwrap_or(line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    /// How `run` ends, of a turn that took nothing in.
    fn finish(tracker: &mut Tracker, run: RunId, outcome: Kind) -> Update {
        let mut updates = tracker.finish(run, outcome).unwrap();
        assert_eq!(updates.len(), 1);
        updates.remove(0).1
    }

    fn text(id: &str, delta: &str) -> Event {
        Event::TextDelta {
            id: id.into(),
            role: Role::Assistant,
            thinking: false,
            delta: delta.into(),
        }
    }

    fn item(id: &str, body: &str, thinking: bool, phase: Phase) -> Event {
        Event::Item(crate::chat::Item {
            id: id.into(),
            role: Role::Assistant,
            content: ItemContent::Text {
                text: body.into(),
                thinking,
                phase,
            },
            started_at: None,
            at: None,
        })
    }

    #[test]
    fn progress_notes_and_thinking_are_left_out_of_the_reply() {
        let mut tracker = Tracker::default();
        let run = RunId::new();
        tracker.start(run, "provider-request".into()).unwrap();
        for event in [
            item("thought", "Weighing it.", true, Phase::Final),
            // Claude's narration arrives whole, after streaming as thinking.
            item(
                "narration",
                "Checking the log next.",
                false,
                Phase::Commentary,
            ),
            // Codex streams a note's text before saying it is one.
            text("note", "Looking at the "),
            text("note", "settings next."),
            item(
                "note",
                "Looking at the settings next.",
                false,
                Phase::Commentary,
            ),
            // An ACP agent's narration opens as a note, then streams on.
            item("summary", "Discovered the build.", false, Phase::Commentary),
            text("summary", " Need to verify it next."),
            text("answer", "The warning is harmless."),
            item("answer", "The warning is harmless.", false, Phase::Final),
        ] {
            tracker.observe(run, &event);
        }
        let updates = tracker.ended(
            false,
            Some(ExitStatus::from_raw(0)),
            None,
            Usage::default(),
            None,
        );
        let [(_, Update::Finished { result, .. })] = updates.as_slice() else {
            panic!("expected one finished run")
        };
        assert_eq!(result.text, "The warning is harmless.");
    }

    #[test]
    fn a_run_taken_into_a_turn_ends_with_it_and_without_its_answer() {
        let (into, first, second, late) = (RunId::new(), RunId::new(), RunId::new(), RunId::new());
        let mut tracker = Tracker::default();
        tracker.start(into, "provider-request".into()).unwrap();
        let provider_key = taken_into_key(into);
        let taken = |run| {
            let provider_key = provider_key.clone();
            (run, Update::Started { provider_key })
        };
        let ended = |run, state| {
            let result = ResultSummary::default();
            (run, Update::Finished { state, result })
        };
        assert_eq!(
            tracker.take_into(&[first, second], into),
            [taken(first), taken(second)]
        );
        tracker.observe(into, &text("answer", "Both, then."));
        tracker.settle(into, Usage::default()).unwrap();
        let updates = tracker.finish(into, Kind::Succeeded).unwrap();
        let [(run, Update::Finished { state, result }), rest @ ..] = updates.as_slice() else {
            panic!("expected the turn's own run first")
        };
        assert_eq!((*run, *state), (into, State::Succeeded));
        assert_eq!(result.text, "Both, then.");
        assert_eq!(
            rest,
            [
                ended(first, State::Succeeded),
                ended(second, State::Succeeded)
            ]
        );
        // The provider says so only after the turn ended.
        assert!(tracker.knows(into));
        assert_eq!(
            tracker.take_into(&[late], into),
            [taken(late), ended(late, State::Succeeded)]
        );
        // A provider lost during a turn ends what it took in as well.
        let next = RunId::new();
        tracker.start(next, "next-provider-request".into()).unwrap();
        tracker.take_into(&[first], next);
        let updates = tracker.ended(false, None, None, Usage::default(), None);
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[1], ended(first, State::Interrupted));
        assert!(!tracker.knows(into));
    }

    #[test]
    fn a_provider_exit_with_a_failure_status_fails_its_unsettled_run() {
        let mut tracker = Tracker::default();
        let run = RunId::new();
        tracker.start(run, "provider-request".into()).unwrap();
        tracker.observe(run, &text("message", "Partial answer"));

        let updates = tracker.ended(
            false,
            Some(ExitStatus::from_raw(3 << 8)),
            Some("out of memory"),
            Usage::default(),
            None,
        );
        let [(finished_run, Update::Finished { state, result })] = updates.as_slice() else {
            panic!("expected one finished run")
        };
        assert_eq!(*finished_run, run);
        assert_eq!(*state, State::Failed);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some(
                "The provider exited with status 3 before reporting this prompt's final result. Its last error output: out of memory"
            )
        );
        assert_eq!(result.text, "Partial answer");
    }

    #[test]
    fn provider_exit_discards_a_provisional_reply_even_after_settlement() {
        for settled in [false, true] {
            let mut tracker = Tracker::default();
            let run = RunId::new();
            tracker.start(run, "provider-request".into()).unwrap();
            tracker.set_provisional(run, true).unwrap();
            tracker.observe(run, &text("message", "Unconfirmed reply"));
            let usage = Usage {
                output_tokens: 12,
                ..Usage::default()
            };
            if settled {
                tracker.settle(run, usage.clone()).unwrap();
            }
            let updates = tracker.ended(false, None, None, usage, None);
            let [(_, Update::Finished { state, result })] = updates.as_slice() else {
                panic!("expected an interrupted run, got {updates:?}");
            };
            assert_eq!(*state, State::Interrupted);
            assert!(result.text.is_empty());
            assert_eq!(result.usage, Usage::default());
            assert!(
                result
                    .diagnostic
                    .as_deref()
                    .unwrap()
                    .contains("provider exited")
            );
        }
    }

    #[test]
    fn an_unknown_or_clean_provider_exit_leaves_its_run_interrupted() {
        for exit in [None, Some(ExitStatus::from_raw(0))] {
            let mut tracker = Tracker::default();
            let run = RunId::new();
            tracker.start(run, "provider-request".into()).unwrap();

            let updates = tracker.ended(false, exit, Some("a warning"), Usage::default(), None);
            let [(finished_run, Update::Finished { state, result })] = updates.as_slice() else {
                panic!("expected one finished run")
            };
            assert_eq!(*finished_run, run);
            assert_eq!(*state, State::Interrupted);
            assert_eq!(
                result.diagnostic.as_deref(),
                Some("The provider exited before reporting this prompt's final result")
            );
        }
    }

    #[test]
    fn a_stopped_agent_is_cancelled_whatever_its_exit_status() {
        let mut tracker = Tracker::default();
        let run = RunId::new();
        tracker.start(run, "provider-request".into()).unwrap();

        let updates = tracker.ended(
            true,
            Some(ExitStatus::from_raw(libc::SIGTERM)),
            Some("terminated"),
            Usage::default(),
            None,
        );
        let [(finished_run, Update::Finished { state, result })] = updates.as_slice() else {
            panic!("expected one finished run")
        };
        assert_eq!(*finished_run, run);
        assert_eq!(*state, State::Cancelled);
        assert_eq!(
            result.diagnostic.as_deref(),
            Some("The agent was closed before its provider reported a final result")
        );
    }

    #[test]
    fn deferred_outcome_retains_the_old_result_and_usage_after_a_new_prompt() {
        let mut tracker = Tracker::default();
        let first = RunId::new();
        tracker
            .start(first, "first-provider-request".into())
            .unwrap();
        tracker.observe(first, &text("message", "First answer"));
        tracker
            .settle(
                first,
                Usage {
                    output_tokens: 12,
                    ..Default::default()
                },
            )
            .unwrap();
        let next = RunId::new();
        tracker.start(next, "next-provider-request".into()).unwrap();
        tracker.observe(next, &text("message", "Next answer"));
        let Update::Finished { state, result } = finish(&mut tracker, first, Kind::Cancelled)
        else {
            panic!("expected result")
        };
        assert_eq!(state, State::Cancelled);
        assert_eq!(result.text, "First answer");
        assert_eq!(result.usage.output_tokens, 12);
        tracker
            .settle(
                next,
                Usage {
                    output_tokens: 7,
                    ..Default::default()
                },
            )
            .unwrap();
        let Update::Finished { result, .. } = finish(&mut tracker, next, Kind::Succeeded) else {
            panic!("expected result")
        };
        assert_eq!(result.text, "Next answer");
        assert_eq!(result.usage.output_tokens, 7);
    }

    #[test]
    fn premature_or_duplicate_outcomes_do_not_release_the_active_run() {
        let mut tracker = Tracker::default();
        let first = RunId::new();
        let next = RunId::new();
        tracker.start(first, "first".into()).unwrap();
        tracker.observe(first, &text("reply", "First answer"));

        assert!(tracker.finish(first, Kind::Succeeded).is_err());
        assert_eq!(tracker.active(), Some(first));
        assert!(tracker.start(next, "next".into()).is_err());

        tracker.settle(first, Usage::default()).unwrap();
        tracker.start(next, "next".into()).unwrap();
        let Update::Finished { state, result } = finish(&mut tracker, first, Kind::Failed) else {
            panic!("expected the first result")
        };
        assert_eq!(state, State::Failed);
        assert_eq!(result.text, "First answer");
        assert!(tracker.finish(first, Kind::Failed).is_err());
        assert_eq!(tracker.active(), Some(next));
    }

    #[test]
    fn a_frozen_result_keeps_its_first_nonblank_diagnostic() {
        let error = |message: &str| Event::Error {
            message: message.into(),
            fatal: false,
        };
        let first_reason = "The receipt's exact reason";
        for earlier_reason in [None, Some("The turn's existing reason")] {
            let mut tracker = Tracker::default();
            let run = RunId::new();
            tracker.start(run, "provider-request".into()).unwrap();
            if let Some(reason) = earlier_reason {
                tracker.observe(run, &error(reason));
            }
            tracker.settle(run, Usage::default()).unwrap();

            let blank_prefix = format!(
                "{}A reason beyond the diagnostic limit",
                " ".repeat(MAX_DIAGNOSTIC_BYTES)
            );
            tracker.observe(run, &error(&blank_prefix));
            tracker.observe(run, &error(first_reason));
            tracker.observe(run, &error("A later reason"));
            let Update::Finished { state, result } = finish(&mut tracker, run, Kind::Failed) else {
                panic!("expected result")
            };
            assert_eq!(state, State::Failed);
            assert_eq!(
                result.diagnostic.as_deref(),
                earlier_reason.or(Some(first_reason))
            );
        }
    }

    #[test]
    fn inbox_attention_cannot_consume_a_settled_provider_result() {
        let mut tracker = Tracker::default();
        let run = RunId::new();
        tracker.start(run, "provider-request".into()).unwrap();
        tracker.observe(run, &text("message", "Completed answer"));
        tracker.settle(run, Usage::default()).unwrap();

        for attention in [
            Kind::MessageReceived,
            Kind::AutomationPaused,
            Kind::AutomationBlocked,
            Kind::MergedWorktree,
        ] {
            assert!(tracker.finish(run, attention).is_err());
        }
        let Update::Finished { state, result } = finish(&mut tracker, run, Kind::Succeeded) else {
            panic!("expected result")
        };
        assert_eq!(state, State::Succeeded);
        assert_eq!(result.text, "Completed answer");
    }

    #[test]
    fn the_last_error_line_names_no_credential() {
        assert_eq!(
            last_error_line(b"starting\nrefused x-api-key: abc123\n").as_deref(),
            Some("refused x-api-key: [redacted]")
        );
        let mut cut = vec![b'a'; STDERR_KEPT];
        assert_eq!(last_error_line(&cut), None, "its start is gone");
        cut.splice(STDERR_KEPT - 10.., *b"\nit failed");
        assert_eq!(last_error_line(&cut).as_deref(), Some("it failed"));
    }
}
