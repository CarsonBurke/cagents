//! What ended in a chat's own background, for a provider that does not wake
//! its agent then.
//!
//! The chat's helper decides which ends its agent has not heard of, and one
//! from before it reported them reports none. The helper forgets them when it
//! ends, as when the daemon retires an idle provider, so [`super::super::store`]
//! keeps each end from when it comes until a turn has read it.

use super::Outcome;
use crate::{
    agent::background::End,
    agent_execution::Lineage,
    chat::runtime::{Handle as Chat, ProviderState},
    host::state::SharedHost,
    model::TerminalId,
};
use std::collections::HashMap;

/// What one process of a conversation reports of its own background.
#[derive(Debug, Clone)]
pub(in crate::host::work) struct Report {
    pub(in crate::host::work) session: TerminalId,
    /// The process, which no other shares.
    pub(in crate::host::work) execution: uuid::Uuid,
    /// The ends its agent has not heard of.
    pub(in crate::host::work) unheard: Vec<End>,
    /// Whether an end it no longer reports was read. One that is ending
    /// leaves out what it lost, too.
    pub(in crate::host::work) current: bool,
}

/// An end that no turn is known to have read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::host::work) struct Kept {
    pub(in crate::host::work) lineage: Lineage,
    /// The process that reported it last.
    pub(in crate::host::work) execution: uuid::Uuid,
    pub(in crate::host::work) end: End,
}

/// An end as news.
#[derive(Debug, Clone)]
pub(super) struct Ended {
    pub(super) end: End,
    /// The process it ended in goes on, so its output or report can be read.
    pub(super) readable: bool,
}

impl Ended {
    pub(super) fn outcome(&self) -> Outcome {
        if self.end.failed {
            Outcome::Failed
        } else {
            Outcome::Finished
        }
    }
}

/// Reports that wait to be written down, the newest of each process.
#[derive(Debug, Default)]
pub(super) struct Reports(HashMap<uuid::Uuid, Report>);

impl Reports {
    pub(super) fn add(&mut self, report: Report) {
        let Some(earlier) = self.0.get_mut(&report.execution) else {
            self.0.insert(report.execution, report);
            return;
        };
        if report.current {
            *earlier = report;
            return;
        }
        for end in report.unheard {
            if !earlier.unheard.iter().any(|known| known.id == end.id) {
                earlier.unheard.push(end);
            }
        }
    }

    /// Puts back `earlier` ones, which could not be written down.
    pub(super) fn put_back(&mut self, earlier: Self) {
        let newer = std::mem::replace(self, earlier);
        for report in newer.0.into_values() {
            self.add(report);
        }
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &Report> {
        self.0.values()
    }
}

/// What `chat` reports, read from what is already held.
pub(super) fn report(session: TerminalId, execution: uuid::Uuid, chat: &Chat) -> Report {
    // Asked first: a chat that begins to end after this still lists them all.
    let unheard = chat.background_ends();
    Report {
        session,
        execution,
        unheard,
        current: !chat.is_ending() && chat.provider_state() == ProviderState::Running,
    }
}

/// What every chat here reports, for what came before this daemon did.
pub(super) fn reports(host: &SharedHost) -> Vec<Report> {
    let presentation = host.chat_presentation();
    presentation
        .live_availabilities()
        .into_iter()
        .filter_map(|(session, ..)| {
            let stream = presentation.stream(session)?;
            let (chat, execution) = {
                let stream = stream.lock();
                (stream.handle.clone(), stream.execution_instance)
            };
            Some(report(session, execution, &chat))
        })
        .collect()
}

/// The commands and subagents of `chat` still at work. Codex does not tell a
/// server that stays up from a build, so this counts both.
pub(super) fn running(chat: &Chat) -> usize {
    chat.background_commands().len() + chat.background_subagents().len()
}
