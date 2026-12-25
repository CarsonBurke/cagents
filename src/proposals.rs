//! Shared proposal state and unified pending-proposal wrapper for agent
//! requests that need user approval (automations and saved commands).
//!
//! Wire formats for automations and commands stay backward-compatible through
//! the serde adapters in `crate::automations` and `crate::commands`.

use std::path::Path;

use uuid::Uuid;

use crate::agent_execution::{Lineage, Origin};

/// Lifecycle state of an agent proposal awaiting or having received a user
/// decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalState {
    Pending,
    Approved { target: Uuid, revision: u64 },
    Declined,
}

impl ProposalState {
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::Pending)
    }

    pub const fn is_declined(self) -> bool {
        matches!(self, Self::Declined)
    }

    pub const fn approved(self) -> Option<(Uuid, u64)> {
        match self {
            Self::Approved { target, revision } => Some((target, revision)),
            Self::Pending | Self::Declined => None,
        }
    }
}

/// One hosted proposal for either an automation or a saved command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposal {
    Automation(Box<crate::automations::Proposal>),
    Command(Box<crate::commands::Proposal>),
}

impl Proposal {
    pub fn id(&self) -> Uuid {
        match self {
            Self::Automation(proposal) => proposal.id,
            Self::Command(proposal) => proposal.id,
        }
    }

    pub fn revision(&self) -> u64 {
        match self {
            Self::Automation(proposal) => proposal.revision,
            Self::Command(proposal) => proposal.revision,
        }
    }

    pub fn created_ms(&self) -> u64 {
        match self {
            Self::Automation(proposal) => proposal.created_ms,
            Self::Command(proposal) => proposal.created_ms,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Automation(proposal) => &proposal.definition.name,
            Self::Command(proposal) => &proposal.definition.name,
        }
    }

    pub fn state(&self) -> ProposalState {
        match self {
            Self::Automation(proposal) => proposal.state,
            Self::Command(proposal) => proposal.state,
        }
    }

    pub fn set_state(&mut self, state: ProposalState) {
        match self {
            Self::Automation(proposal) => proposal.state = state,
            Self::Command(proposal) => proposal.state = state,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.state().is_pending()
    }

    pub fn asker_lineage(&self) -> Option<Lineage> {
        match self {
            Self::Automation(proposal) => match &proposal.owner {
                Origin::Child { parent } => Some(*parent),
                _ => None,
            },
            Self::Command(proposal) => Some(proposal.owner),
        }
    }

    pub fn repository(&self) -> Option<&Path> {
        match self {
            Self::Automation(proposal) => {
                Some(proposal.definition.agent.target.repository.as_path())
            }
            Self::Command(_) => None,
        }
    }

    pub fn is_automation(&self) -> bool {
        matches!(self, Self::Automation(_))
    }

    pub fn is_command(&self) -> bool {
        matches!(self, Self::Command(_))
    }

    pub fn command_summary(&self) -> Option<crate::commands::ProposalSummary> {
        match self {
            Self::Automation(_) => None,
            Self::Command(proposal) => Some(crate::commands::ProposalSummary {
                id: proposal.id,
                revision: proposal.revision,
                owner: proposal.owner,
                change: proposal.change,
                name: proposal.definition.name.clone(),
                state: proposal.state,
            }),
        }
    }
}

impl From<crate::automations::Proposal> for Proposal {
    fn from(proposal: crate::automations::Proposal) -> Self {
        Self::Automation(Box::new(proposal))
    }
}

impl From<crate::commands::Proposal> for Proposal {
    fn from(proposal: crate::commands::Proposal) -> Self {
        Self::Command(Box::new(proposal))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::Lineage;
    use crate::model::TerminalId;

    #[test]
    fn automation_proposal_state_preserves_legacy_json_and_postcard_wire_format() {
        let definition = crate::automations::Definition {
            name: "Recap".into(),
            prompt: "Summarize".into(),
            agent: crate::agent_execution::Spec {
                provider: crate::agent::Provider::Codex,
                account: None,
                target: crate::agent_execution::Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: None,
                },
                surface: crate::agent_execution::Surface::Chat,
                model: None,
                reasoning_effort: None,
                permission_mode: None,
            },
            when: crate::automations::When::Schedule(crate::automations::Schedule {
                timezone: "UTC".into(),
                pattern: crate::automations::SchedulePattern::Daily { hour: 9, minute: 0 },
            }),
            visibility: Some(crate::automations::Visibility::Headfull),
            session_mode: crate::automations::SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            precheck: None,
            builtin: None,
        };
        let target = Uuid::nil();
        let approved = crate::automations::Proposal {
            id: Uuid::new_v4(),
            revision: 1,
            owner: Origin::User,
            requested: definition.clone(),
            definition,
            target_identity: crate::automations::DirectoryIdentity {
                device: 1,
                inode: 2,
            },
            channel_title: None,
            created_ms: 1,
            state: ProposalState::Approved {
                target,
                revision: 7,
            },
            decided_by: None,
        };
        let json = serde_json::to_string(&approved).unwrap();
        assert!(
            json.contains("\"automation\"") && json.contains("\"execution_revision\":7"),
            "unexpected automation JSON: {json}"
        );
        assert_eq!(
            serde_json::from_str::<crate::automations::Proposal>(&json)
                .unwrap()
                .state,
            approved.state
        );

        let declined = crate::automations::Proposal {
            state: ProposalState::Declined,
            ..approved.clone()
        };
        let declined_json = serde_json::to_string(&declined).unwrap();
        assert!(
            declined_json.contains("\"state\":\"Declined\""),
            "unexpected automation declined JSON: {declined_json}"
        );
        assert_eq!(
            serde_json::from_str::<crate::automations::Proposal>(&declined_json)
                .unwrap()
                .state,
            ProposalState::Declined
        );

        let bytes = postcard::to_stdvec(&approved).unwrap();
        assert_eq!(
            postcard::from_bytes::<crate::automations::Proposal>(&bytes)
                .unwrap()
                .state,
            approved.state
        );

        let by_agent = crate::automations::Proposal {
            decided_by: Some(Lineage(TerminalId::new())),
            ..approved.clone()
        };
        assert!(!json.contains("decided_by"), "unexpected field: {json}");
        assert_eq!(
            serde_json::from_value::<crate::automations::Proposal>(
                serde_json::to_value(&by_agent).unwrap()
            )
            .unwrap(),
            by_agent
        );
        assert_eq!(postcard::to_stdvec(&by_agent).unwrap(), bytes);
    }

    #[test]
    fn command_proposal_state_preserves_legacy_json_and_postcard_wire_format() {
        let target = Uuid::nil();
        let owner = Lineage(TerminalId::new());
        let summary = crate::commands::ProposalSummary {
            id: Uuid::new_v4(),
            revision: 3,
            owner,
            change: crate::commands::Change::Create,
            name: "Ship".into(),
            state: ProposalState::Approved {
                target,
                revision: 9,
            },
        };
        let json = serde_json::to_string(&summary).unwrap();
        assert!(
            json.contains("\"command\"") && json.contains("\"revision\":9"),
            "unexpected command JSON: {json}"
        );
        assert_eq!(
            serde_json::from_str::<crate::commands::ProposalSummary>(&json).unwrap(),
            summary
        );

        let rejected = crate::commands::ProposalSummary {
            state: ProposalState::Declined,
            ..summary.clone()
        };
        let rejected_json = serde_json::to_string(&rejected).unwrap();
        assert!(
            rejected_json.contains("\"Rejected\""),
            "command decline must stay wire-compatible with Rejected: {rejected_json}"
        );
        assert_eq!(
            serde_json::from_str::<crate::commands::ProposalSummary>(&rejected_json).unwrap(),
            rejected
        );

        let bytes = postcard::to_stdvec(&summary).unwrap();
        assert_eq!(
            postcard::from_bytes::<crate::commands::ProposalSummary>(&bytes).unwrap(),
            summary
        );
    }
}
