//! Captures membership under leaf-locked presentation state and reads mutable
//! worker metadata after releasing it, without serializing on
//! `HostMutex<HostState>`.

use super::SharedHost;
use crate::host::{
    chat::Availability,
    model::{Registry, chat_names::SavedNames},
    sandbox_approvals::SandboxApprovals,
};
use crate::{
    agent::{ActivityState, Provider, background::Background},
    agent_execution::directory::Surface,
    chat::runtime::Handle,
    model::TerminalId,
    terminal::TerminalHandle,
};
use std::collections::HashSet;
use std::path::PathBuf;

/// A hosted session as observed by the directory and mailbox.
pub(in crate::host) struct Live {
    pub(in crate::host) id: TerminalId,
    pub(in crate::host) surface: Surface,
    pub(in crate::host) provider: Option<Provider>,
    /// What its conversation is called, by its provider or its first request.
    pub(in crate::host) title: Option<String>,
    /// What an agent's terminal title calls it, for one neither its provider
    /// nor its channel names.
    pub(in crate::host) terminal_title: Option<String>,
    pub(in crate::host) state: ActivityState,
    /// What goes on for an agent that does nothing itself.
    pub(in crate::host) background: Option<Background>,
    /// When pending mail needs another attention check if its terminal
    /// has not reported another step or an idle transition.
    pub(in crate::host) hook_work_expires_at: Option<u64>,
    pub(in crate::host) directory: PathBuf,
    /// A chat whose provider exited; only channel listings include one.
    pub(in crate::host) exited: bool,
    pub(in crate::host) failure: Option<String>,
    /// Last observed terminal output time in Unix milliseconds, for terminals
    /// running an agent. Chats read their activity timestamps from `chat`.
    pub(in crate::host::agent_execution) active_at: Option<u64>,
    /// A chat's runtime, for what a listing reads after releasing the host.
    pub(in crate::host) chat: Option<crate::chat::runtime::Handle>,
}

impl Live {
    /// The one name this session has everywhere it is listed or spoken of,
    /// given the names saved around it. A chat nothing has named yet, and an
    /// agent's terminal nothing but its own title names, have none.
    pub(in crate::host) fn name(&self, saved: &SavedNames) -> Option<String> {
        saved.name(self.title.as_deref())
    }

    /// [`Self::name`], else what its terminal calls it.
    pub(in crate::host) fn shown_name(&self, registry: &Registry) -> Option<String> {
        let saved = registry.saved_names(self.id).unwrap_or_else(|error| {
            tracing::warn!(session = %self.id, %error, "cannot read a session's saved names");
            SavedNames::default()
        });
        self.name(&saved).or_else(|| self.terminal_title.clone())
    }

    /// Whether closing the session now would end or abandon something it was
    /// asked for: a turn, a question to the user, or a subagent's work.
    pub(in crate::host) fn holds_work(&self) -> bool {
        self.state.is_unfinished()
    }
}

/// Membership and the exact worker attached when it was captured. A paired
/// terminal is suppressed even if the chat has completed by projection time.
struct Hosted {
    id: TerminalId,
    directory: PathBuf,
    worker: Worker,
}

enum Worker {
    Chat {
        provider: Provider,
        handle: Handle,
        retiring: bool,
    },
    Terminal {
        /// The conversation's name, which the provider reports.
        title: Option<String>,
        /// The terminal's own title, which names an agent the provider has
        /// not named, as its pane does.
        display_title: Option<String>,
        handle: TerminalHandle,
        hook: Option<super::super::mailbox::TerminalHookProof>,
    },
}

/// Which terminals to capture beside the chats.
#[derive(Clone, Copy)]
enum Terminals {
    /// Those that are sessions of their own.
    Listed,
    /// Also one that shows a chat captured too, or is an agent's console.
    Every,
}

impl Hosted {
    fn capture(host: &SharedHost, terminals: Terminals) -> Vec<Self> {
        let chats = host.chat_presentation().hosted_entries();
        let terminals = match terminals {
            Terminals::Listed => {
                let chat_ids: HashSet<TerminalId> = chats.iter().map(|(id, ..)| *id).collect();
                host.presentation().hosted_terminals(&chat_ids)
            }
            Terminals::Every => host.presentation().every_terminal(),
        };
        let hooks = host.terminal_hooks();
        let mut sessions = Vec::with_capacity(chats.len() + terminals.len());
        for (id, provider, directory, handle, retiring) in chats {
            sessions.push(Self {
                id,
                directory,
                worker: Worker::Chat {
                    provider,
                    handle,
                    retiring,
                },
            });
        }
        for (id, directory, title, display_title, handle) in terminals {
            sessions.push(Self {
                id,
                directory,
                worker: Worker::Terminal {
                    title,
                    display_title,
                    handle,
                    hook: hooks.get(id),
                },
            });
        }
        sessions
    }

    fn project(
        self,
        approvals: &SandboxApprovals,
        include_stopped: bool,
        now: u64,
    ) -> Option<Live> {
        match self.worker {
            Worker::Chat {
                provider,
                handle,
                retiring,
            } => {
                let availability = Availability::of(&handle, retiring);
                let exited = availability == Availability::Exited;
                if exited && !include_stopped {
                    return None;
                }
                let (state, background) = match availability {
                    // What a sandboxed command asks of the user is asked
                    // outside its provider, which reports the turn at work.
                    Availability::Running if approvals.has_pending(self.id) => {
                        (ActivityState::Approval, None)
                    }
                    Availability::Running => handle.status(),
                    _ => (ActivityState::Idle, None),
                };
                Some(Live {
                    id: self.id,
                    surface: Surface::Chat,
                    provider: Some(provider),
                    title: handle.title(),
                    terminal_title: None,
                    state,
                    background,
                    hook_work_expires_at: None,
                    directory: self.directory,
                    exited,
                    failure: handle.failure(),
                    active_at: None,
                    chat: Some(handle),
                })
            }
            Worker::Terminal {
                title,
                display_title,
                handle,
                hook,
            } => {
                if handle.is_completed() {
                    return None;
                }
                let activity = handle.agent_activity();
                let hook = hook.filter(|proof| proof.current(&handle));
                let state = hook.and_then(|proof| proof.working(now)).map_or_else(
                    || activity.map_or(ActivityState::Unknown, |activity| activity.state),
                    |working| {
                        if working {
                            ActivityState::Working
                        } else {
                            ActivityState::Idle
                        }
                    },
                );
                // A plain shell's title is a command or a location, never a
                // name, so only an agent's stands in for one.
                let terminal_title = activity.zip(display_title).and_then(|(activity, title)| {
                    activity
                        .provider
                        .terminal_title(&title, &self.directory)
                        .map(str::to_owned)
                });
                let active_at = activity.and_then(|_| {
                    handle
                        .activity()
                        .and_then(|output| u64::try_from(output.last_output_at_unix_ms).ok())
                });
                Some(Live {
                    id: self.id,
                    surface: Surface::Terminal,
                    provider: activity.map(|activity| activity.provider),
                    title,
                    terminal_title,
                    state,
                    background: None,
                    hook_work_expires_at: hook
                        .and_then(super::super::mailbox::TerminalHookProof::work_expires_at)
                        .filter(|&deadline| deadline > now),
                    directory: self.directory,
                    exited: false,
                    failure: None,
                    active_at,
                    chat: None,
                })
            }
        }
    }
}

/// Live provider conversations and terminals. The caller decides which plain
/// shells matter.
pub(in crate::host) fn live_sessions(host: &SharedHost) -> Vec<Live> {
    hosted_sessions(host, false)
}

/// Everything that runs here and ends with the service: [`live_sessions`] and
/// the terminals they leave out. One that shows a chat has the chat's ID, and
/// comes after it.
pub(in crate::host) fn everything_live(host: &SharedHost) -> Vec<Live> {
    projected(host, Hosted::capture(host, Terminals::Every), false)
}

/// How many hosted agents are working, and how many are waiting on the
/// user, as every listing counts them.
pub(in crate::host) fn tally(host: &SharedHost) -> crate::tray::AgentTally {
    let mut tally = crate::tray::AgentTally::default();
    for live in live_sessions(host) {
        if live.state.waits_on_user() {
            tally.waiting += 1;
        } else if live.state == ActivityState::Working {
            tally.working += 1;
        }
    }
    tally
}

pub(in crate::host) fn live_session(host: &SharedHost, id: TerminalId) -> Option<Live> {
    let session = if let Some((provider, directory, handle, retiring)) =
        host.chat_presentation().hosted_entry(id)
    {
        Hosted {
            id,
            directory,
            worker: Worker::Chat {
                provider,
                handle,
                retiring,
            },
        }
    } else {
        let (directory, title, display_title, handle) = host.presentation().hosted_terminal(id)?;
        Hosted {
            id,
            directory,
            worker: Worker::Terminal {
                title,
                display_title,
                handle,
                hook: host.terminal_hooks().get(id),
            },
        }
    };
    session.project(
        &host.services().sandbox_approvals(),
        false,
        super::super::now(),
    )
}

pub(super) fn hosted_sessions(host: &SharedHost, include_stopped: bool) -> Vec<Live> {
    projected(
        host,
        Hosted::capture(host, Terminals::Listed),
        include_stopped,
    )
}

fn projected(host: &SharedHost, sessions: Vec<Hosted>, include_stopped: bool) -> Vec<Live> {
    let now = super::super::now();
    let approvals = host.services().sandbox_approvals();
    sessions
        .into_iter()
        .filter_map(|session| session.project(&approvals, include_stopped, now))
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::host) fn add_chat(host: &SharedHost, id: TerminalId, handle: Handle) {
        host.lock().unwrap().chats.insert(id, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = crate::chat::Session {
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
            };
            let __handle = handle;
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                Default::default(),
                Default::default(),
            );
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });
    }

    #[test]
    fn directory_projects_the_captured_actor_after_membership_changes() {
        let host = crate::host::service::test_host();
        let active = TerminalId::new();
        let stopped = TerminalId::new();
        add_chat(&host, active, Handle::fixture_waiting_remote());
        add_chat(&host, stopped, Handle::fixture_failed_remote());

        assert_eq!(
            live_sessions(&host)
                .into_iter()
                .map(|session| session.id)
                .collect::<Vec<_>>(),
            vec![active]
        );
        let captured = Hosted::capture(&host, Terminals::Listed);
        // The worker can be removed while another client projects its
        // snapshot. A membership change must not strip the old actor's
        // failure or cause a second inventory lookup.
        host.lock().unwrap().chats.remove(&stopped).unwrap();
        let stopped = captured
            .into_iter()
            .find(|session| session.id == stopped)
            .unwrap()
            .project(&host.services().sandbox_approvals(), true, 0)
            .unwrap();
        assert!(stopped.exited);
        assert_eq!(stopped.state, ActivityState::Idle);
        assert!(stopped.failure.is_some());
    }

    #[test]
    fn a_terminal_agent_the_provider_has_not_named_takes_its_terminal_title() {
        let host = crate::host::service::test_host();
        let weak = std::sync::Arc::downgrade(&host);
        host.lock().unwrap().register_client(1);
        let terminal = |title: &str, agent: bool| {
            let id = TerminalId::new();
            let fixture = crate::terminal::RenderStreamFixture::new(|_| {});
            let recipe = crate::model::LaunchRecipe::shell("/repo/journal".into()).unwrap();
            {
                let mut state = host.lock().unwrap();
                state.reserve_spawn(id).unwrap();
                state
                    .finish_spawn(
                        1,
                        crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe, None)
                            .session,
                        fixture.handle.clone(),
                        false,
                    )
                    .unwrap();
            }
            fixture.set_agent_activity(agent.then_some(crate::agent::Activity::new(
                Provider::Claude,
                ActivityState::Waiting,
            )));
            crate::host::state::record_event(
                &weak,
                id,
                crate::terminal::TerminalEvent::TitleChanged(title.into()),
            );
            (id, fixture)
        };
        let title = |id| {
            live_sessions(&host)
                .into_iter()
                .find(|session| session.id == id)
                .map(|session| session.title.or(session.terminal_title))
                .unwrap()
        };

        let (unnamed, _unnamed) = terminal("✳ Offline-mode cleanup", true);
        assert_eq!(title(unnamed).as_deref(), Some("Offline-mode cleanup"));
        let (named, _named) = terminal("✳ Offline-mode cleanup", true);
        crate::host::state::record_event(
            &weak,
            named,
            crate::terminal::TerminalEvent::ConversationTitleChanged("Renew staging TLS".into()),
        );
        assert_eq!(title(named).as_deref(), Some("Renew staging TLS"));
        crate::host::state::record_event(
            &weak,
            named,
            crate::terminal::TerminalEvent::ConversationTitleChanged(String::new()),
        );
        assert_eq!(title(named).as_deref(), Some("Offline-mode cleanup"));
        let replay = host.lock().unwrap().replay_events(named, 0).unwrap();
        assert!(!replay.iter().any(|(_, event)| matches!(
            event,
            crate::terminal_ipc::WireTerminalEvent::ConversationTitleChanged { title }
                if !title.is_empty()
        )));
        let (placeholder, _placeholder) = terminal("✳ Claude Code", true);
        assert_eq!(title(placeholder), None);
        let (shell, _shell) = terminal("vim notes.md", false);
        assert_eq!(title(shell), None);
    }

    #[test]
    fn a_paired_terminal_stays_suppressed_when_its_captured_chat_is_stopped() {
        let host = crate::host::service::test_host();
        let id = TerminalId::new();
        let terminal = crate::terminal::RenderStreamFixture::new(|_| {});
        let recipe = crate::model::LaunchRecipe::shell("/".into()).unwrap();
        {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(id).unwrap();
            state
                .finish_spawn(
                    1,
                    crate::terminal_ipc::TerminalDescriptor::relaunchable(id, recipe, None).session,
                    terminal.handle.clone(),
                    false,
                )
                .unwrap();
        }
        add_chat(&host, id, Handle::fixture_ended_remote());

        assert!(live_sessions(&host).is_empty());
        // It still runs, and ends with the service.
        let running = everything_live(&host);
        assert!(matches!(
            running.as_slice(),
            [live] if live.id == id && live.surface == Surface::Terminal
        ));
        let captured = hosted_sessions(&host, true);
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].id, id);
        assert!(captured[0].exited);
        assert!(captured[0].chat.is_some());
    }

    #[test]
    fn hosted_directory_capture_and_lookup_do_not_block_on_host_mutex() {
        let host = crate::host::service::test_host();
        let chat_id = TerminalId::new();
        let terminal_id = TerminalId::new();
        add_chat(&host, chat_id, Handle::fixture_waiting_remote());
        let fixture = crate::terminal::RenderStreamFixture::new(|_| {});
        let recipe = crate::model::LaunchRecipe::shell("/repo/leaf".into()).unwrap();
        {
            let mut state = host.lock().unwrap();
            state.register_client(1);
            state.reserve_spawn(terminal_id).unwrap();
            state
                .finish_spawn(
                    1,
                    crate::terminal_ipc::TerminalDescriptor::relaunchable(
                        terminal_id,
                        recipe,
                        None,
                    )
                    .session,
                    fixture.handle.clone(),
                    false,
                )
                .unwrap();
        }

        let _host_guard = host.lock().unwrap();
        let sessions = live_sessions(&host);
        assert_eq!(sessions.len(), 2);
        assert!(live_session(&host, chat_id).is_some());
        assert_eq!(
            live_session(&host, terminal_id)
                .expect("terminal lookup succeeds while HostMutex is held")
                .directory,
            PathBuf::from("/repo/leaf")
        );
    }
}
