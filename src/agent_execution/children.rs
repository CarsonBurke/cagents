//! The agents a conversation started through cagents, as its activity lists
//! them: what each was asked to do, where its pane is and how its latest run
//! stands. A conversation's relaunches share its [`super::Lineage`], so a
//! read keyed by any of its sessions finds every agent the chain started.

use serde::{Deserialize, Serialize};

use crate::{
    agent::Provider,
    model::{AgentId, RunId, TerminalId},
};

use super::{Agent, Placement, ResultSummary, Run, State, Surface, truncate};

/// The most agents one read returns, newest first.
pub const MAX_LISTED: u16 = 128;
/// The bytes of a run's final report a row carries for its hover. The whole
/// report stays readable through `cagents agent status`.
pub const REPORT_PREVIEW_BYTES: usize = 4 * 1024;

/// The agents one read returns, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Children {
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub children: Vec<Child>,
    /// The conversation started more agents than the read's limit; the
    /// oldest are left out.
    pub truncated: bool,
}

/// One agent a conversation started.
///
/// Its reply is positional postcard: a variant added to [`Provider`],
/// [`Surface`], [`Placement`] or [`State`] reaches an older reader as an
/// undecodable reply, so it needs an `agent.chat_children.v2` capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Child {
    /// Its pane in [`Child::placement`] is `CardId::from_uuid(agent)`.
    pub agent: AgentId,
    /// The handle it was spawned with, if any.
    pub name: Option<String>,
    /// The line of its first task that names it; see
    /// [`request_title`](crate::workspace_model::request_title).
    /// [`super::agent_label_parts`] composes it with the name.
    pub task: Option<String>,
    pub provider: Provider,
    /// The model it was started on; `None` is the provider's default.
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub surface: Surface,
    pub placement: Placement,
    /// The session its conversation runs in now; `None` before it starts.
    pub session: Option<TerminalId>,
    pub created_ms: u64,
    /// Closed agents never run again; they are listed as finished work.
    pub closed: bool,
    pub run: ChildRun,
}

/// The run an agent's row reports: its unacknowledged interruption while one
/// blocks it, otherwise its latest run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildRun {
    pub id: RunId,
    /// The live turn's state while the agent works or waits, as
    /// `cagents agent list` reports it; otherwise the run's own.
    pub state: State,
    pub accepted_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    /// The start of its final report, at most [`REPORT_PREVIEW_BYTES`].
    pub report: String,
    /// More of the report than [`ChildRun::report`] holds exists.
    pub report_truncated: bool,
    pub diagnostic: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl Child {
    /// The row for `agent`, whose first prompt was `task` and whose standing
    /// run is `run`, with `state` the live state the daemon projects for it.
    pub fn new(agent: Agent, task: Option<&str>, run: Run, state: State) -> Self {
        let ResultSummary {
            mut text,
            truncated,
            usage,
            mut diagnostic,
            last_bytes: _,
        } = run.result;
        let report_truncated = truncate(&mut text, REPORT_PREVIEW_BYTES) || truncated;
        if let Some(diagnostic) = &mut diagnostic {
            truncate(diagnostic, REPORT_PREVIEW_BYTES);
        }
        Self {
            agent: agent.id,
            name: agent.name,
            task: task.and_then(crate::workspace_model::request_title),
            provider: agent.spec.provider,
            model: agent.spec.model,
            reasoning_effort: agent.spec.reasoning_effort,
            surface: agent.spec.surface,
            placement: agent.placement,
            session: agent.session.as_ref().map(super::HostedSession::id),
            created_ms: agent.created_ms,
            closed: agent.closed,
            run: ChildRun {
                id: run.id,
                state,
                accepted_ms: run.accepted_ms,
                started_ms: run.started_ms,
                finished_ms: run.finished_ms,
                report: text,
                report_truncated,
                diagnostic,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChannelId;

    #[test]
    fn a_row_bounds_the_report_and_keeps_what_opens_the_pane() {
        let channel = ChannelId::new();
        let mut agent = Agent::fixture_placed_in(channel);
        agent.name = Some("reviewer".into());
        agent.spec.model = Some("haiku".into());
        let run = Run {
            id: RunId::new(),
            agent: agent.id,
            state: State::Succeeded,
            revision: 3,
            accepted_ms: 10,
            started_ms: Some(11),
            finished_ms: Some(12),
            provider_key: None,
            result: ResultSummary {
                text: "é".repeat(REPORT_PREVIEW_BYTES),
                truncated: false,
                last_bytes: None,
                usage: crate::chat::Usage {
                    input_tokens: 7,
                    output_tokens: 9,
                    ..Default::default()
                },
                diagnostic: None,
            },
        };
        let child = Child::new(
            agent.clone(),
            Some("# Task\n\nReview the race fix.\nThen test it"),
            run,
            State::Succeeded,
        );
        assert_eq!(child.agent, agent.id);
        assert_eq!(child.task.as_deref(), Some("Review the race fix"));
        assert_eq!(child.model.as_deref(), Some("haiku"));
        assert_eq!(child.placement, Placement::Channel(channel));
        assert!(child.run.report_truncated);
        assert!(child.run.report.len() <= REPORT_PREVIEW_BYTES);
        assert!(child.run.report.ends_with('é'));
        assert_eq!((child.run.input_tokens, child.run.output_tokens), (7, 9));
        let bytes = postcard::to_stdvec(&child).unwrap();
        assert_eq!(postcard::from_bytes::<Child>(&bytes).unwrap(), child);
    }
}
