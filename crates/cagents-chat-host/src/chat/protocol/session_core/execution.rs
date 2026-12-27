//! Shared correlated-run admission guard, active-run slot, and execution
//! lifecycle event helpers across provider protocol adapters (`claude`,
//! `codex`, `acp`, `omp`).

use crate::chat::{Command, Event, PromptMode, activity::RunActivity};
use crate::model::RunId;
use crate::notifications::Kind;

/// Enforces the shared admission invariants for a correlated agent run:
/// - the conversation is idle with no run already active (`!is_busy`),
/// - the command is a direct prompt (`Command::Prompt { mode: PromptMode::Send, .. }`),
/// - no reader-queued messages are waiting to run ahead of this prompt
///   (`!has_queued_reader_msgs`).
pub(crate) fn admit_run(
    provider_label: &str,
    command: &Command,
    is_busy: bool,
    has_queued_reader_msgs: bool,
) -> Result<(), String> {
    if is_busy
        || !matches!(
            command,
            Command::Prompt {
                mode: PromptMode::Send,
                ..
            }
        )
    {
        return Err(format!(
            "A correlated {provider_label} run requires one idle direct prompt"
        ));
    }
    if has_queued_reader_msgs {
        return Err(format!(
            "{provider_label} has the reader's queued messages to send first"
        ));
    }
    Ok(())
}

/// Inserts [`RunActivity::Started`] at the front of `events` so the runtime
/// establishes run ownership before any prompt or status events from the same
/// step.
pub(crate) fn publish_started(run: RunId, key: String, events: &mut Vec<Event>) {
    events.insert(0, RunActivity::Started { key }.event(run));
}

pub(crate) fn publish_scope(run: RunId, events: &mut Vec<Event>) {
    RunActivity::Scope.publish(run, events);
}

pub(crate) fn publish_settled(run: RunId, events: &mut Vec<Event>) {
    RunActivity::Settled.publish(run, events);
}

pub(crate) fn publish_finished(run: RunId, outcome: Kind, events: &mut Vec<Event>) {
    RunActivity::Finished { outcome }.publish(run, events);
}

pub(crate) fn publish_interrupted(run: RunId, events: &mut Vec<Event>) {
    RunActivity::Interrupted.publish(run, events);
}

/// Publishes the full terminal sequence (`Scope`, `Settled`, `Finished`) for a
/// correlated run settling in one frame.
pub(crate) fn publish_end(run: RunId, outcome: Kind, events: &mut Vec<Event>) {
    publish_scope(run, events);
    publish_settled(run, events);
    publish_finished(run, outcome, events);
}

/// An active correlated run together with provider-specific correlation
/// metadata.
#[derive(Debug)]
pub(crate) struct ActiveRun<Meta = ()> {
    pub(crate) run: RunId,
    pub(crate) meta: Meta,
}

/// Tracks the single active correlated run for a conversation, pairing its
/// [`RunId`] with provider-specific metadata and optional exit-without-usage
/// reporting.
#[derive(Debug)]
pub(crate) struct RunSlot<Meta = ()> {
    active: Option<ActiveRun<Meta>>,
}

impl<Meta> Default for RunSlot<Meta> {
    fn default() -> Self {
        Self { active: None }
    }
}

impl<Meta> RunSlot<Meta> {
    #[cfg(test)]
    pub(crate) fn with_active(run: RunId, meta: Meta) -> Self {
        Self {
            active: Some(ActiveRun { run, meta }),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.active.is_none()
    }

    pub(crate) fn run_id(&self) -> Option<RunId> {
        self.active.as_ref().map(|active| active.run)
    }

    pub(crate) fn active(&self) -> Option<&ActiveRun<Meta>> {
        self.active.as_ref()
    }

    pub(crate) fn active_mut(&mut self) -> Option<&mut ActiveRun<Meta>> {
        self.active.as_mut()
    }

    pub(crate) fn meta(&self) -> Option<&Meta> {
        self.active.as_ref().map(|active| &active.meta)
    }

    pub(crate) fn meta_mut(&mut self) -> Option<&mut Meta> {
        self.active.as_mut().map(|active| &mut active.meta)
    }

    pub(crate) fn start(&mut self, run: RunId, meta: Meta) {
        self.active = Some(ActiveRun { run, meta });
    }

    pub(crate) fn take(&mut self) -> Option<ActiveRun<Meta>> {
        self.active.take()
    }

    pub(crate) fn take_if(
        &mut self,
        predicate: impl FnOnce(&ActiveRun<Meta>) -> bool,
    ) -> Option<ActiveRun<Meta>> {
        self.active.take_if(|active| predicate(active))
    }

    /// Returns the active [`RunId`] if the provider exited before confirming
    /// that this run owns the conversation's usage (as determined by
    /// `omit_usage`).
    pub(crate) fn without_usage_at_exit(
        &self,
        omit_usage: impl FnOnce(&Meta) -> bool,
    ) -> Option<RunId> {
        let active = self.active.as_ref()?;
        omit_usage(&active.meta).then_some(active.run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::ProviderEvent;

    fn prompt(mode: PromptMode) -> Command {
        Command::Prompt {
            text: "work".into(),
            attachments: Vec::new(),
            mode,
        }
    }

    #[test]
    fn admit_run_enforces_idle_direct_send_and_empty_reader_queue() {
        assert!(admit_run("Test", &prompt(PromptMode::Send), false, false).is_ok());

        // Non-Send prompt modes and non-prompt commands are rejected.
        for command in [
            prompt(PromptMode::Queue),
            prompt(PromptMode::Steer),
            Command::Compact,
            Command::Interrupt,
        ] {
            let err = admit_run("Test", &command, false, false).unwrap_err();
            assert!(err.contains("idle direct prompt"), "{err}");
        }

        // Busy conversation is rejected even for a direct Send prompt.
        let busy_err = admit_run("Test", &prompt(PromptMode::Send), true, false).unwrap_err();
        assert!(busy_err.contains("idle direct prompt"), "{busy_err}");

        // Queued reader messages block a correlated run with an explicit reason.
        let queued_err = admit_run("Test", &prompt(PromptMode::Send), false, true).unwrap_err();
        assert!(queued_err.contains("queued messages"), "{queued_err}");
    }

    #[test]
    fn run_slot_tracks_lifecycle_and_without_usage_at_exit() {
        struct Meta {
            capturing: bool,
            settled: bool,
        }

        let mut slot = RunSlot::<Meta>::default();
        assert!(slot.is_empty());
        assert!(!slot.is_active());
        assert_eq!(slot.run_id(), None);
        assert_eq!(slot.without_usage_at_exit(|_| true), None);

        let run = RunId::new();
        slot.start(
            run,
            Meta {
                capturing: false,
                settled: false,
            },
        );
        assert!(slot.is_active());
        assert_eq!(slot.run_id(), Some(run));
        assert_eq!(
            slot.without_usage_at_exit(|m| !m.capturing && !m.settled),
            Some(run)
        );

        slot.meta_mut().unwrap().capturing = true;
        assert_eq!(
            slot.without_usage_at_exit(|m| !m.capturing && !m.settled),
            None
        );

        assert!(slot.take_if(|a| a.meta.settled).is_none());
        assert!(slot.is_active());
        let taken = slot.take_if(|a| a.meta.capturing).unwrap();
        assert_eq!(taken.run, run);
        assert!(slot.is_empty());
    }

    #[test]
    fn lifecycle_publish_helpers_emit_canonical_events() {
        let run = RunId::new();
        let mut events = vec![Event::TurnStarted];
        publish_started(run, "test:1".into(), &mut events);
        assert!(matches!(
            &events[0],
            Event::Execution {
                run: actual,
                event: ProviderEvent::Started { key }
            } if *actual == run && key == "test:1"
        ));

        let mut end_events = Vec::new();
        publish_end(run, Kind::Succeeded, &mut end_events);
        let kinds: Vec<_> = end_events
            .into_iter()
            .map(|event| match event {
                Event::Execution { event, .. } => event,
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            [
                ProviderEvent::Scope,
                ProviderEvent::Settled,
                ProviderEvent::Finished {
                    outcome: Kind::Succeeded,
                },
            ]
        );
    }
}
