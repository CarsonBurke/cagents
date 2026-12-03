//! Captures membership under the host lock and reads mutable worker metadata
//! after releasing it.

use super::SharedHost;
use crate::{
    agent::{ActivityState, Provider},
    agent_execution::directory::Surface,
    chat::runtime::Handle,
    model::TerminalId,
    terminal::TerminalHandle,
};
use std::path::PathBuf;

/// A hosted session as observed by the directory and mailbox.
pub(in crate::host) struct Live {
    pub(in crate::host) id: TerminalId,
    pub(in crate::host::agent_execution) surface: Surface,
    pub(in crate::host) provider: Option<Provider>,
    pub(in crate::host) title: Option<String>,
    pub(in crate::host) state: ActivityState,
    pub(in crate::host) directory: PathBuf,
    /// A chat whose provider exited; only channel listings include one.
    pub(in crate::host) exited: bool,
    pub(in crate::host) failure: Option<String>,
    /// A chat's runtime, for what a listing reads after releasing the host.
    pub(in crate::host) chat: Option<crate::chat::runtime::Handle>,
}

/// Membership and the exact worker attached when it was captured. Completion
/// is sampled with membership, so a paired terminal and its chat cannot both
/// appear or take each other's place during a read.
struct Hosted {
    id: TerminalId,
    directory: PathBuf,
    worker: Worker,
}

enum Worker {
    Chat {
        provider: Provider,
        exited: bool,
        handle: Handle,
    },
    Terminal {
        title: Option<String>,
        handle: TerminalHandle,
    },
}

impl Hosted {
    fn capture(host: &SharedHost, include_stopped: bool) -> Vec<Self> {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let mut sessions = Vec::with_capacity(state.chats.len() + state.terminals.len());
        for (id, record) in &state.chats {
            let exited = !record.provider_running();
            if exited && !include_stopped {
                continue;
            }
            sessions.push(Self {
                id: *id,
                directory: record.session.launch.recipe.working_directory.clone(),
                worker: Worker::Chat {
                    provider: record.session.launch.provider,
                    exited,
                    handle: record.handle.clone(),
                },
            });
        }
        for (id, record) in &state.terminals {
            // The chat's own terminal or a managed agent's console would
            // present the same conversation a second time.
            if record.handle.is_completed()
                || state.chats.contains_key(id)
                || crate::agent_execution::console_agent(&record.session.launch).is_some()
            {
                continue;
            }
            sessions.push(Self {
                id: *id,
                directory: record.current_directory().to_path_buf(),
                worker: Worker::Terminal {
                    title: record.conversation_title().map(str::to_owned),
                    handle: record.handle.clone(),
                },
            });
        }
        sessions
    }

    fn project(self) -> Live {
        match self.worker {
            Worker::Chat {
                provider,
                exited,
                handle,
            } => Live {
                id: self.id,
                surface: Surface::Chat,
                provider: Some(provider),
                title: handle.title(),
                state: if exited {
                    ActivityState::Idle
                } else {
                    handle.activity()
                },
                directory: self.directory,
                exited,
                failure: handle.failure(),
                chat: Some(handle),
            },
            Worker::Terminal { title, handle } => {
                let activity = handle.agent_activity();
                Live {
                    id: self.id,
                    surface: Surface::Terminal,
                    provider: activity.map(|activity| activity.provider),
                    title,
                    state: activity.map_or(ActivityState::Unknown, |activity| activity.state),
                    directory: self.directory,
                    exited: false,
                    failure: None,
                    chat: None,
                }
            }
        }
    }
}

/// Live provider conversations and terminals. The caller decides which plain
/// shells matter.
pub(in crate::host) fn live_sessions(host: &SharedHost) -> Vec<Live> {
    hosted_sessions(host, false)
}

pub(super) fn hosted_sessions(host: &SharedHost, include_stopped: bool) -> Vec<Live> {
    Hosted::capture(host, include_stopped)
        .into_iter()
        .map(Hosted::project)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_chat(host: &SharedHost, handle: Handle) -> TerminalId {
        let id = TerminalId::new();
        host.lock().unwrap().chats.insert(
            id,
            crate::host::chat::Record {
                execution_instance: uuid::Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session: crate::chat::Session {
                    id,
                    proof: None,
                    terminal: None,
                    native_continuity: Default::default(),
                    owned_codex_listener: None,
                    launch: crate::chat::Launch {
                        provider: Provider::Claude,
                        recipe: crate::model::LaunchRecipe {
                            program: "claude".into(),
                            arguments: Vec::new(),
                            working_directory: "/fixture".into(),
                            environment: Default::default(),
                            unset_environment: Default::default(),
                        },
                        session_id: None,
                        draft_model: None,
                    },
                },
                handle,
                source_process: None,
                subscribers: Default::default(),
                observations: Default::default(),
                completion_observed: false,
                returning_terminal: false,
            },
        );
        id
    }

    #[test]
    fn directory_projects_the_captured_actor_after_membership_changes() {
        let host = crate::host::service::test_host();
        let active = add_chat(&host, Handle::fixture_waiting_remote());
        let stopped = add_chat(&host, Handle::fixture_failed_remote());

        assert_eq!(
            live_sessions(&host)
                .into_iter()
                .map(|session| session.id)
                .collect::<Vec<_>>(),
            vec![active]
        );
        let captured = Hosted::capture(&host, true);
        // The worker can be removed while another client projects its
        // snapshot. A membership change must not strip the old actor's
        // failure or cause a second inventory lookup.
        let mut state = host.lock().unwrap();
        state.chats.remove(&stopped).unwrap();
        let stopped = captured
            .into_iter()
            .find(|session| session.id == stopped)
            .unwrap()
            .project();
        assert!(stopped.exited);
        assert_eq!(stopped.state, ActivityState::Idle);
        assert!(stopped.failure.is_some());
    }
}
