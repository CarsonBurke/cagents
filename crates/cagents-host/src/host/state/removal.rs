//! Source-checked shared removal; resident serialization spans the SQL commit.
use super::super::{model::EditError, taking_up::ask_again};
use super::*;

use crate::{
    daemon::holder_registry::Kind,
    workspace_model::views::{Change, TerminalRemovalBasis},
};

const CAPACITY: usize = 8192;

/// Whether `before` names the chat `record` holds: as it was started, or
/// with the conversation its provider has named since. A new conversation
/// learns its provider's ID only after it starts; the window records that ID
/// on its pane, and a Close sent from that pane names it.
fn removes_resident_chat(
    before: &crate::workspace_model::views::Pane,
    record: &super::super::chat::Record,
) -> bool {
    let holds = |session: crate::chat::Session| {
        crate::workspace_model::views::same_removal_source(
            before,
            &crate::workspace_model::views::Pane {
                kind: crate::model::CardKind::Chat(session),
                ..before.clone()
            },
        )
    };
    holds(record.session()) || holds(record.current_session())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{BootId, CardId, CardKind, HostIncarnation, HostSessionId, LaunchRecipe},
        workspace_model::views::{Pane, Scope},
    };

    /// A new conversation learns its provider's ID after it starts, and the
    /// window's Close names it; that is still the chat the daemon holds.
    #[test]
    fn a_chat_closes_after_its_provider_names_its_conversation() {
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("removal-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        let started = crate::chat::Session {
            id: TerminalId::new(),
            owned_codex_listener: None,
            native_continuity: Default::default(),
            proof: None,
            terminal: None,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Muse,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "/usr/bin/true".into(),
                    arguments: vec![],
                    working_directory: "/fixture".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
        };
        let (handle, _) = crate::chat::runtime::Handle::fixture_remote_attachment_pair();
        state.chats.insert(started.id, {
            let __exec_instance = uuid::Uuid::nil();
            let __session = started.clone();
            let __handle = handle.clone();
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
        let close = |session: &crate::chat::Session| ModelEdit::ChangeView {
            scope: Scope::Worktree {
                repository: "/fixture".into(),
                path: "/fixture".into(),
            },
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: uuid::Uuid::new_v4(),
                repository: "/fixture".into(),
                before: Pane {
                    id: CardId::new(),
                    title: "quiet-heron".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    scope: None,
                    kind: CardKind::Chat(session.clone()),
                },
                terminal: None,
                capture: None,
            },
        };
        let mut named = started.clone();
        named.launch.session_id = Some("conversation".into());
        // Before the provider names it, only the chat as started is held.
        assert!(state.validate_view_removal(&close(&started)).is_ok());
        assert!(state.validate_view_removal(&close(&named)).is_err());

        handle.fixture_publish_session("conversation".into());
        assert!(state.validate_view_removal(&close(&named)).is_ok());
        // Its native cleanup records the name too, so that a pending
        // cleanup does not refuse this Close. A source an upgrade left
        // under the same ID names an older identity and keeps its own.
        let record = &state.chats[&started.id];
        assert_eq!(
            record.names(&started).launch.session_id.as_deref(),
            Some("conversation")
        );
        let mut alias = started.clone();
        alias.launch.recipe.program = "/bin/false".into();
        assert_eq!(record.names(&alias), alias);
        // A Close the window sent before it learned the name still holds.
        assert!(state.validate_view_removal(&close(&started)).is_ok());
        // Another conversation is not this chat.
        let mut other = started.clone();
        other.launch.session_id = Some("another".into());
        assert!(state.validate_view_removal(&close(&other)).is_err());
    }

    fn absence_fixture() -> (HostState, TerminalSession, ModelEdit) {
        let state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("removal-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        let launch = LaunchRecipe {
            program: "/usr/bin/true".into(),
            arguments: vec![],
            working_directory: "/fixture".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        let basis = state.terminal_removal_basis(&source).unwrap();
        let removal = ModelEdit::ChangeView {
            scope: Scope::Worktree {
                repository: "/fixture".into(),
                path: "/fixture".into(),
            },
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: uuid::Uuid::new_v4(),
                repository: "/fixture".into(),
                before: Pane {
                    id: CardId::new(),
                    title: "Fixture".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    scope: None,
                    kind: CardKind::Terminal(source.clone()),
                },
                terminal: Some(basis),
                capture: None,
            },
        };
        assert!(state.validate_view_removal(&removal).is_ok());
        (state, source, removal)
    }

    #[test]
    fn retry_reservation_for_a_different_id_invalidates_an_outstanding_close() {
        for predecessor_only in [true, false] {
            let (mut state, source, removal) = absence_fixture();
            let replacement = TerminalSession {
                id: TerminalId::new(),
                predecessor: predecessor_only.then_some(source.id),
                recovery_origin: (!predecessor_only).then_some(source.id),
                ..source.clone()
            };
            state
                .reserve_spawn_for_view_reserved(
                    replacement.id,
                    None,
                    None,
                    None,
                    Some(&replacement),
                    false,
                )
                .unwrap();
            assert!(state.terminal_removal_basis(&source).is_err());
            assert!(state.validate_view_removal(&removal).is_err());
            state.cancel_spawn(replacement.id);
            assert!(state.terminal_removal_basis(&source).is_ok());
            assert!(state.validate_view_removal(&removal).is_err());
        }
    }

    #[test]
    fn retained_close_fences_concurrent_terminal_starts_until_it_settles() {
        let (state, mut source, _) = absence_fixture();
        let root = TerminalId::new();
        source.recovery_origin = Some(root);
        let host = Arc::new(HostLock::new(state));
        let fence = {
            let mut state = host.lock().unwrap();
            let basis = state.terminal_removal_basis(&source).unwrap();
            state
                .reserve_retained_terminal_close(&host, &source, &basis, || {
                    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, "fixture", true)
                })
                .unwrap()
        };
        let same_lineage = TerminalSession {
            id: TerminalId::new(),
            ..source.clone()
        };
        let successor = TerminalSession {
            id: TerminalId::new(),
            predecessor: Some(source.id),
            recovery_origin: None,
            ..source.clone()
        };
        let unrelated = TerminalSession {
            id: TerminalId::new(),
            recovery_origin: None,
            ..source.clone()
        };

        {
            let mut state = host.lock().unwrap();
            for starting in [&source, &same_lineage, &successor] {
                let refused = state.reserve_spawn_of(starting).unwrap_err();
                assert_eq!(refused.code, ProtocolErrorCode::TerminalUnavailable);
                assert!(refused.message.contains("is closing"), "{refused:?}");
            }
            state.reserve_spawn_of(&unrelated).unwrap();
            state.cancel_spawn(unrelated.id);
        }

        drop(fence);
        let mut state = host.lock().unwrap();
        state.reserve_spawn_of(&same_lineage).unwrap();
        state.cancel_spawn(same_lineage.id);
    }

    #[test]
    fn a_completed_retry_keeps_its_pane_while_the_window_can_claim_its_output() {
        let (mut state, source, _) = absence_fixture();
        let worker = crate::terminal::RenderStreamFixture::new(|_| {});
        let successor = TerminalSession {
            id: TerminalId::new(),
            predecessor: Some(source.id),
            recovery_origin: Some(source.id),
            ..source.clone()
        };
        state.register_client(1);
        state
            .finish_spawn(1, successor.clone(), worker.handle.clone(), false)
            .unwrap();
        worker.complete();
        state.terminals.get_mut(&successor.id).unwrap().running = false;
        assert!(!state.is_live(&successor.id));

        // A new Close can arrive after the successor exited and before the
        // Retry window has published the new pane identity.
        assert!(state.terminal_removal_basis(&source).is_err());
        drop(state.unregister_client(1));
        assert!(state.terminals.contains_key(&successor.id));
        assert!(state.terminal_removal_basis(&source).is_ok());
    }

    #[test]
    fn evicted_publication_cannot_restore_an_old_absence_stamp() {
        let (mut state, source, removal) = absence_fixture();
        state
            .published_terminal_workers
            .observe(source.id, uuid::Uuid::new_v4());
        for _ in 0..CAPACITY {
            state
                .published_terminal_workers
                .observe(TerminalId::new(), uuid::Uuid::new_v4());
        }
        assert!(
            !state
                .published_terminal_workers
                .latest
                .contains_key(&source.id)
        );
        assert!(state.published_terminal_workers.latest.len() <= CAPACITY);
        assert!(
            state.validate_view_removal(&removal).is_err(),
            "eviction loses authority, even when both latest-worker reads are None"
        );
    }

    #[test]
    fn held_original_blocks_pane_removal_absence_and_metadata_until_closed() {
        let (mut state, source, absent_removal) = absence_fixture();
        let scope = Scope::Worktree {
            repository: "/fixture".into(),
            path: "/fixture".into(),
        };

        // 1. An absent held original cannot mint an Absent basis or be deleted.
        state.hold_original(source.id, "restore failed".into());
        assert!(!state.startup_custody.contains(&source.id));
        assert!(!state.removal_in_transition(source.id));
        assert_eq!(state.startup_state(), StartupState::Ready);
        assert!(state.terminal_removal_basis(&source).is_err());
        assert!(state.validate_view_removal(&absent_removal).is_err());
        assert!(state.startup_custody.remove(&source.id));

        // 2. A resident held original blocks metadata publication and direct
        // pane removal, while still allowing CloseTerminalSource to read its
        // exact Worker basis and close/retire it.
        let worker = crate::terminal::RenderStreamFixture::new(|_| {});
        state.register_client(1);
        let live_source = state
            .finish_spawn(1, source, worker.handle.clone(), false)
            .unwrap()
            .session;
        let live_id = live_source.id;
        assert!(state.terminal_metadata_target(live_id).is_some());

        state.hold_original(live_id, "restore failed".into());
        assert!(!state.removal_in_transition(live_id));
        assert!(state.terminal_metadata_target(live_id).is_none());

        let worker_basis = state.terminal_removal_basis(&live_source).unwrap();
        assert_eq!(
            worker_basis,
            TerminalRemovalBasis::Worker {
                owner: state.proof().clone(),
                instance: worker.handle.execution_instance(),
            }
        );

        let live_pane = Pane {
            id: CardId::new(),
            title: "Held original".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Terminal(live_source.clone()),
        };
        let worker_removal = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: uuid::Uuid::new_v4(),
                repository: "/fixture".into(),
                before: live_pane.clone(),
                terminal: Some(worker_basis.clone()),
                capture: None,
            },
        };
        state
            .terminals
            .get_mut(&live_id)
            .unwrap()
            .set_resume_hint(Some("stale-overwrite"));
        let mut updated_source = live_source;
        updated_source.resume_hint = Some("stale-overwrite".into());
        let metadata_update = ModelEdit::ChangeView {
            scope,
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::UpdateTerminalSource {
                before: live_pane.clone(),
                pane: Pane {
                    kind: CardKind::Terminal(updated_source),
                    ..live_pane
                },
                worker: worker_basis,
            },
        };
        assert!(matches!(
            state.validate_view_removal(&worker_removal),
            Err(EditError::RemovalConflict)
        ));
        assert!(matches!(
            state.validate_view_removal(&metadata_update),
            Err(EditError::RemovalConflict)
        ));

        // Closing the held original retires its hold and unblocks pane removal.
        worker.complete();
        state.retire_terminal(live_id).unwrap();
        assert!(!state.startup_custody.holds_original(&live_id));
        assert!(state.validate_view_removal(&worker_removal).is_ok());
        assert!(state.validate_view_removal(&metadata_update).is_ok());
    }

    #[test]
    fn held_agent_blocks_pane_removal_and_metadata_while_preserving_retained_close_flow() {
        let (mut state, source, absent_removal) = absence_fixture();
        let scope = Scope::Worktree {
            repository: "/fixture".into(),
            path: "/fixture".into(),
        };
        let make_held_agent = |sources| HeldAgent {
            agent: None,
            title: None,
            reason: "console reconnect failed".into(),
            helper: crate::daemon::holder_registry::Process {
                pid: i32::MAX - 1,
                start: 1,
            },
            sources,
            runs: None,
        };
        let make_chat = |chat_id, paired: Option<TerminalSession>| crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                session_id: Some("held-agent-conversation".into()),
                recipe: source.launch.clone(),
                draft_model: None,
            },
            proof: None,
            terminal: paired.map(Box::new),
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let remove_pane =
            |kind: CardKind, terminal: Option<TerminalRemovalBasis>| ModelEdit::ChangeView {
                scope: scope.clone(),
                expected_revision: 1,
                operation: uuid::Uuid::new_v4(),
                change: Change::RemoveSource {
                    registry: uuid::Uuid::new_v4(),
                    repository: "/fixture".into(),
                    before: Pane {
                        id: CardId::new(),
                        title: "Held agent".into(),
                        user_title: None,
                        agent_title: None,
                        pending_terminal_start: false,
                        width_fraction: 0.5,
                        scope: None,
                        kind,
                    },
                    terminal,
                    capture: None,
                },
            };

        // 1. A held agent whose leftover console is still in `terminals` blocks
        // metadata publication, UpdateTerminalSource, and direct pane deletion.
        let console = TerminalSession {
            id: TerminalId::new(),
            ..source.clone()
        };
        let worker = crate::terminal::RenderStreamFixture::new(|_| {});
        state.register_client(1);
        let live_console = state
            .finish_spawn(1, console, worker.handle.clone(), false)
            .unwrap()
            .session;
        let console_id = live_console.id;
        assert!(state.terminal_metadata_target(console_id).is_some());
        let console_basis = state.terminal_removal_basis(&live_console).unwrap();
        let console_pane = Pane {
            id: CardId::new(),
            title: "Held console".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Terminal(live_console.clone()),
        };
        let console_removal = remove_pane(
            CardKind::Terminal(live_console.clone()),
            Some(console_basis.clone()),
        );
        state
            .terminals
            .get_mut(&console_id)
            .unwrap()
            .set_resume_hint(Some("stale-overwrite"));
        let mut updated_console = live_console;
        updated_console.resume_hint = Some("stale-overwrite".into());
        let console_update = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::UpdateTerminalSource {
                before: console_pane.clone(),
                pane: Pane {
                    kind: CardKind::Terminal(updated_console),
                    ..console_pane
                },
                worker: console_basis,
            },
        };
        assert!(state.validate_view_removal(&console_update).is_ok());
        state.hold_agent(console_id, make_held_agent(Vec::new()));
        assert!(!state.removal_in_transition(console_id));
        assert!(state.terminal_metadata_target(console_id).is_none());
        assert!(matches!(
            state.validate_view_removal(&console_removal),
            Err(EditError::RemovalConflict)
        ));
        assert!(matches!(
            state.validate_view_removal(&console_update),
            Err(EditError::RemovalConflict)
        ));
        state.settle_native_adoption(console_id);
        assert!(state.terminal_metadata_target(console_id).is_some());
        assert!(state.validate_view_removal(&console_update).is_ok());
        worker.complete();
        state.retire_terminal(console_id).unwrap();

        // 2. A held agent referencing a cross-ID paired terminal blocks removal
        // of both the paired terminal pane and the chat pane until settled.
        let paired_source = TerminalSession {
            id: TerminalId::new(),
            ..source.clone()
        };
        let paired_basis = state.terminal_removal_basis(&paired_source).unwrap();
        let paired_removal = remove_pane(
            CardKind::Terminal(paired_source.clone()),
            Some(paired_basis),
        );
        let cross_chat_id = TerminalId::new();
        assert_ne!(cross_chat_id, paired_source.id);
        let cross_chat = make_chat(cross_chat_id, Some(paired_source));
        let cross_chat_removal = remove_pane(CardKind::Chat(cross_chat.clone()), None);
        state.hold_agent(cross_chat_id, make_held_agent(vec![cross_chat]));
        assert!(state.validate_view_removal(&paired_removal).is_err());
        assert!(state.validate_view_removal(&cross_chat_removal).is_err());
        state.settle_native_adoption(cross_chat_id);
        assert!(state.validate_view_removal(&paired_removal).is_ok());
        assert!(state.validate_view_removal(&cross_chat_removal).is_ok());

        // 3. A held agent whose console is absent blocks direct pane deletion
        // while keeping `terminal_removal_basis` (Absent) and
        // `reserve_retained_terminal_close` working for `end_held_agent`.
        let chat_session = make_chat(source.id, None);
        let chat_removal = remove_pane(CardKind::Chat(chat_session.clone()), None);
        state.hold_agent(source.id, make_held_agent(vec![chat_session]));
        assert_eq!(state.startup_state(), StartupState::Ready);
        assert!(!state.removal_in_transition(source.id));
        assert!(state.validate_view_removal(&absent_removal).is_err());
        assert!(state.validate_view_removal(&chat_removal).is_err());

        let host = Arc::new(HostLock::new(state));
        let fence = {
            let mut state = host.lock().unwrap();
            let basis = state.terminal_removal_basis(&source).unwrap();
            assert!(matches!(basis, TerminalRemovalBasis::Absent { .. }));
            state
                .reserve_retained_terminal_close(&host, &source, &basis, || {
                    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, "fixture", true)
                })
                .unwrap()
        };
        host.lock().unwrap().settle_native_adoption(source.id);
        drop(fence);
        let state = host.lock().unwrap();
        assert!(state.validate_view_removal(&absent_removal).is_ok());
        assert!(state.validate_view_removal(&chat_removal).is_ok());
    }

    #[test]
    fn handoff_terminal_blocks_removal_basis_metadata_and_view_changes() {
        let (mut state, source, absent_removal) = absence_fixture();
        let chat_id = TerminalId::new();
        assert_ne!(chat_id, source.id);

        // 1. Before `spawn_handoff_terminal` installs the replacement, its ID
        // in `handoff_terminals` blocks absence bases and pane removal.
        state.handoff_terminals.insert(source.id, chat_id);
        assert!(state.removal_in_transition(source.id));
        assert!(state.terminal_removal_basis(&source).is_err());
        assert!(state.validate_view_removal(&absent_removal).is_err());
        state.handoff_terminals.remove(&source.id);
        assert!(!state.removal_in_transition(source.id));
        assert!(state.terminal_removal_basis(&source).is_ok());
        assert!(state.validate_view_removal(&absent_removal).is_ok());

        // 2. Once resident in `terminals`, `handoff_terminals` still blocks
        // basis reads, metadata publication, and view removal/updates.
        let worker = crate::terminal::RenderStreamFixture::new(|_| {});
        state.register_client(1);
        let live = state
            .finish_spawn(1, source, worker.handle.clone(), false)
            .unwrap()
            .session;
        let live_id = live.id;
        let basis = state.terminal_removal_basis(&live).unwrap();
        assert!(state.terminal_metadata_target(live_id).is_some());

        let scope = Scope::Worktree {
            repository: "/fixture".into(),
            path: "/fixture".into(),
        };
        let pane = Pane {
            id: CardId::new(),
            title: "Handoff target".into(),
            user_title: None,
            agent_title: None,
            pending_terminal_start: false,
            width_fraction: 0.5,
            scope: None,
            kind: CardKind::Terminal(live.clone()),
        };
        let worker_removal = ModelEdit::ChangeView {
            scope: scope.clone(),
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: uuid::Uuid::new_v4(),
                repository: "/fixture".into(),
                before: pane.clone(),
                terminal: Some(basis.clone()),
                capture: None,
            },
        };
        state
            .terminals
            .get_mut(&live_id)
            .unwrap()
            .set_resume_hint(Some("handoff-overwrite"));
        let mut updated = live.clone();
        updated.resume_hint = Some("handoff-overwrite".into());
        let update = ModelEdit::ChangeView {
            scope,
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::UpdateTerminalSource {
                before: pane.clone(),
                pane: Pane {
                    kind: CardKind::Terminal(updated),
                    ..pane
                },
                worker: basis,
            },
        };
        assert!(state.validate_view_removal(&worker_removal).is_ok());
        assert!(state.validate_view_removal(&update).is_ok());

        state.handoff_terminals.insert(live_id, chat_id);
        assert!(state.removal_in_transition(live_id));
        assert!(state.terminal_removal_basis(&live).is_err());
        assert!(state.terminal_metadata_target(live_id).is_none());
        assert!(matches!(
            state.validate_view_removal(&worker_removal),
            Err(EditError::RemovalConflict)
        ));
        assert!(matches!(
            state.validate_view_removal(&update),
            Err(EditError::RemovalConflict)
        ));

        state.handoff_terminals.remove(&live_id);
        assert!(!state.removal_in_transition(live_id));
        assert!(state.terminal_removal_basis(&live).is_ok());
        assert!(state.terminal_metadata_target(live_id).is_some());
        assert!(state.validate_view_removal(&worker_removal).is_ok());
        assert!(state.validate_view_removal(&update).is_ok());
        worker.complete();
    }

    #[test]
    fn cross_id_paired_terminal_worker_blocks_its_own_and_predecessor_removal() {
        let (mut state, source, absent_removal) = absence_fixture();
        let worker = crate::terminal::RenderStreamFixture::new(|_| {});
        let successor = TerminalSession {
            id: TerminalId::new(),
            predecessor: Some(source.id),
            recovery_origin: Some(source.id),
            ..source.clone()
        };
        state.register_client(1);
        let live_successor = state
            .finish_spawn(1, successor, worker.handle.clone(), false)
            .unwrap()
            .session;
        let successor_id = live_successor.id;
        worker.complete();
        state.terminals.get_mut(&successor_id).unwrap().running = false;
        drop(state.unregister_client(1));
        assert!(!state.is_live(&successor_id));
        assert!(!state.removal_in_transition(successor_id));

        let successor_basis = state.terminal_removal_basis(&live_successor).unwrap();
        let successor_removal = ModelEdit::ChangeView {
            scope: Scope::Worktree {
                repository: "/fixture".into(),
                path: "/fixture".into(),
            },
            expected_revision: 1,
            operation: uuid::Uuid::new_v4(),
            change: Change::RemoveSource {
                registry: uuid::Uuid::new_v4(),
                repository: "/fixture".into(),
                before: Pane {
                    id: CardId::new(),
                    title: "Paired successor".into(),
                    user_title: None,
                    agent_title: None,
                    pending_terminal_start: false,
                    width_fraction: 0.5,
                    scope: None,
                    kind: CardKind::Terminal(live_successor),
                },
                terminal: Some(successor_basis),
                capture: None,
            },
        };
        assert!(state.validate_view_removal(&successor_removal).is_ok());
        assert!(state.terminal_removal_basis(&source).is_ok());
        assert!(state.validate_view_removal(&absent_removal).is_ok());

        // A cross-ID chat owning this worker via `paired_terminal` (even with
        // `session.terminal == None`) blocks removing both it and its predecessor.
        let chat_id = TerminalId::new();
        assert_ne!(chat_id, successor_id);
        assert_ne!(chat_id, source.id);
        let chat = crate::chat::Session {
            id: chat_id,
            launch: crate::chat::Launch {
                provider: crate::agent::Provider::Claude,
                session_id: Some("cross-id-paired-worker".into()),
                recipe: source.launch.clone(),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let (chat_handle, _) = crate::chat::runtime::Handle::fixture_remote_attachment_pair();
        let stream = crate::host::chat::presentation::ChatStream::shared(
            chat_handle,
            uuid::Uuid::nil(),
            &chat,
            Default::default(),
            Default::default(),
        );
        state.chats.insert(
            chat_id,
            crate::host::chat::Record {
                console_recipe: None,
                paired_terminal: Some(worker.handle.clone()),
                source_process: None,
                completion_observed: false,
                stream,
            },
        );
        assert!(state.validate_view_removal(&successor_removal).is_err());
        assert!(state.terminal_removal_basis(&source).is_err());
        assert!(state.validate_view_removal(&absent_removal).is_err());

        state.chats.remove(&chat_id);
        assert!(state.validate_view_removal(&successor_removal).is_ok());
        assert!(state.terminal_removal_basis(&source).is_ok());
        assert!(state.validate_view_removal(&absent_removal).is_ok());
        let retained = &state.terminals[&successor_id].handle;
        assert!(retained.same_worker(&worker.handle));
    }
}

#[derive(Default)]
pub(super) struct PublishedWorkers {
    latest: BTreeMap<TerminalId, uuid::Uuid>,
    order: VecDeque<(TerminalId, uuid::Uuid)>,
    epoch: u64,
}

impl PublishedWorkers {
    pub(super) fn observe(&mut self, id: TerminalId, worker: uuid::Uuid) {
        if self.latest.get(&id) == Some(&worker) {
            return;
        }
        self.latest.insert(id, worker);
        self.order.push_back((id, worker));
        while self.order.len() > CAPACITY {
            let (id, worker) = self.order.pop_front().unwrap();
            if self.latest.get(&id) == Some(&worker) {
                self.latest.remove(&id);
            }
            self.epoch = self
                .epoch
                .checked_add(1)
                .expect("worker history epoch exhausted");
        }
    }

    /// A replacement only publishes under its own ID. Invalidate older
    /// absence bases even if its reservation or worker has since disappeared.
    pub(super) fn invalidate_absence(&mut self) {
        self.epoch = self
            .epoch
            .checked_add(1)
            .expect("worker history epoch exhausted");
    }
}

/// Whether a close's `before` source still names `current`. Self-reported
/// metadata a window can miss, such as the conversation the terminal would
/// resume or its transcript, never makes it another terminal (#7756).
fn same_source(before: &TerminalSession, current: &TerminalSession) -> bool {
    current.same_terminal(before)
        && current
            .continuity
            .live_proof()
            .is_none_or(|proof| before.continuity.live_proof() == Some(proof))
}

fn conflict() -> String {
    super::super::model::Registry::VIEW_REMOVAL_CONFLICT.into()
}

/// Protects the proven terminal lineage until the exact retained chat Close
/// settles. The chat close takes its own independent native ownership fence.
pub(in crate::host) struct RetainedTerminalClose<'a> {
    host: &'a SharedHost,
    source: TerminalId,
}

impl Drop for RetainedTerminalClose<'_> {
    fn drop(&mut self) {
        self.host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retained_terminal_closes
            .remove(&self.source);
    }
}

impl HostState {
    pub(in crate::host) fn worker_marker(
        &self,
        id: TerminalId,
    ) -> Result<ServerMessage, ProtocolError> {
        let record = self.terminals.get(&id).ok_or_else(|| not_found(id))?;
        Ok(ServerMessage::TerminalWorker {
            terminal_id: id,
            instance: record.handle.execution_instance(),
        })
    }

    pub(super) fn publish_worker(&self, client: ClientId, id: TerminalId) {
        if let Some(delivery) = self.clients.get(&client)
            && let Ok(marker) = self.worker_marker(id)
        {
            let _ = delivery.push(Outbound::broadcast(&self.proof, marker));
        }
    }

    pub(in crate::host) fn removal_in_transition(&self, id: TerminalId) -> bool {
        self.spawning.contains(&id)
            || self.retained_terminal_closes.contains_key(&id)
            || self.startup_custody.contains(&id)
            || self.publication_pending.contains_key(&id)
            || super::super::chat::terminal_claim_pending(self, id)
            || self.handoff_terminals.contains_key(&id)
            || self.chat_handoffs.contains_key(&id)
            || self.chat_bindings.contains_key(&id)
    }

    pub(super) fn retained_terminal_close_conflicts(
        &self,
        id: TerminalId,
        session: Option<&TerminalSession>,
    ) -> bool {
        let root = session
            .and_then(|source| source.recovery_origin)
            .unwrap_or(id);
        let predecessor = session.and_then(|source| source.predecessor);
        self.retained_terminal_closes
            .iter()
            .any(|(&closing, &closing_root)| {
                closing == id
                    || closing_root == root
                    || predecessor == Some(closing)
                    || predecessor == Some(closing_root)
            })
    }

    pub(in crate::host) fn reserve_retained_terminal_close<'a>(
        &mut self,
        host: &'a SharedHost,
        source: &TerminalSession,
        expected: &TerminalRemovalBasis,
        refused: impl Fn() -> ProtocolError,
    ) -> Result<RetainedTerminalClose<'a>, ProtocolError> {
        if !matches!(expected, TerminalRemovalBasis::Absent { .. })
            || self.retained_terminal_close_conflicts(source.id, Some(source))
            || self.terminal_removal_basis_for(source, &refused)? != *expected
        {
            return Err(refused());
        }
        self.retained_terminal_closes
            .insert(source.id, source.recovery_origin.unwrap_or(source.id));
        Ok(RetainedTerminalClose {
            host,
            source: source.id,
        })
    }

    pub(in crate::host) fn terminal_removal_basis(
        &self,
        source: &TerminalSession,
    ) -> Result<TerminalRemovalBasis, ProtocolError> {
        self.terminal_removal_basis_for(source, || {
            ProtocolError::new(ProtocolErrorCode::InvalidRequest, conflict(), false)
        })
    }

    pub(in crate::host) fn terminal_removal_basis_for(
        &self,
        source: &TerminalSession,
        refused: impl Fn() -> ProtocolError,
    ) -> Result<TerminalRemovalBasis, ProtocolError> {
        if self.removal_in_transition(source.id) {
            return Err(refused());
        }
        if let Some(record) = self.terminals.get(&source.id) {
            let current = self.descriptor(0, source.id)?.session;
            let ended_source = matches!(
                source.continuity,
                TerminalContinuity::Exited { .. }
                    | TerminalContinuity::RelaunchAvailable {
                        last_exit: Some(_),
                        ..
                    }
            );
            if !(same_source(source, &current) || (ended_source && current.same_terminal(source))) {
                return Err(refused());
            }
            return Ok(TerminalRemovalBasis::Worker {
                owner: self.proof().clone(),
                instance: record.handle.execution_instance(),
            });
        }
        // It is still with its helper, and so not absent.
        let left = self.lifecycle.taking_up();
        if left.may_return(Kind::Terminal, source.id) {
            return Err(ask_again());
        }
        if self.terminal_retirements.contains_key(&source.id)
            || self.removal_chat_owner(source.id)
            || self.removal_has_terminal_successor(source)
            || self.startup_custody.holds_original(&source.id)
            || self.startup_state() != crate::terminal_ipc::StartupState::Ready
        {
            return Err(refused());
        }
        Ok(TerminalRemovalBasis::Absent {
            owner: self.proof().clone(),
            latest_worker: self
                .published_terminal_workers
                .latest
                .get(&source.id)
                .copied(),
            history_epoch: self.published_terminal_workers.epoch,
        })
    }

    pub(in crate::host) fn current_metadata_worker(
        &self,
        id: TerminalId,
        basis: &TerminalRemovalBasis,
    ) -> bool {
        matches!(basis, TerminalRemovalBasis::Worker { owner, instance }
            if owner == self.proof() && owner.is_complete() && !instance.is_nil()
                && self.terminals.get(&id).is_some_and(|record| record.handle.execution_instance() == *instance))
    }

    pub(in crate::host) fn terminal_metadata_target(
        &self,
        id: TerminalId,
    ) -> Option<(crate::model::TerminalSession, TerminalRemovalBasis)> {
        if self.shutting_down()
            || self.ordinary_exit_cleanup_pending()
            || self.removal_in_transition(id)
            || self.startup_custody.protects_terminal(&id)
            || self.terminal_retirements.contains_key(&id)
        {
            return None;
        }
        let record = self.terminals.get(&id)?;
        let owner = self.proof().clone();
        let instance = record.handle.execution_instance();
        if !owner.is_complete() || instance.is_nil() {
            return None;
        }
        Some((
            record.session.clone(),
            TerminalRemovalBasis::Worker { owner, instance },
        ))
    }

    pub(in crate::host) fn validate_view_removal(&self, edit: &ModelEdit) -> Result<(), EditError> {
        if let ModelEdit::ChangeView {
            change:
                Change::UpdateTerminalSource {
                    before,
                    pane,
                    worker,
                },
            ..
        } = edit
        {
            let (
                crate::model::CardKind::Terminal(source),
                crate::model::CardKind::Terminal(observed),
            ) = (&before.kind, &pane.kind)
            else {
                return Err(EditError::RemovalConflict);
            };
            if !source.same_terminal(observed)
                || self.removal_in_transition(source.id)
                || self.startup_custody.protects_terminal(&source.id)
            {
                return Err(EditError::RemovalConflict);
            }
            if let Some(record) = self.terminals.get(&source.id) {
                if !self.current_metadata_worker(source.id, worker) {
                    return Err(EditError::RemovalConflict);
                }
                // A stale window cannot regress self-reported metadata behind
                // the live worker's authoritative record. Report SourceConflict
                // (ViewConflict) so the window settles via its conflict/retry
                // path and preserves any co-bundled presentation edits.
                if (source.resume_hint != observed.resume_hint
                    && record.session.resume_hint != observed.resume_hint)
                    || (source.transcript_path != observed.transcript_path
                        && record.session.transcript_path != observed.transcript_path)
                {
                    return Err(EditError::SourceConflict);
                }
            }
            return Ok(());
        }
        let ModelEdit::ChangeView {
            change:
                Change::RemoveSource {
                    before,
                    terminal,
                    capture,
                    ..
                },
            ..
        } = edit
        else {
            return Ok(());
        };
        let crate::model::CardKind::Terminal(source) = &before.kind else {
            if let crate::model::CardKind::Chat(source) = &before.kind {
                if self.spawning.contains(&source.id)
                    || self.startup_custody.protects_terminal(&source.id)
                    || source
                        .terminal
                        .as_ref()
                        .is_some_and(|term| self.startup_custody.protects_terminal(&term.id))
                    || super::super::chat::shared_removal_in_transition(self, before)
                {
                    return Err(EditError::RemovalConflict);
                }
                if let Some(record) = self.chats.get(&source.id)
                    && !removes_resident_chat(before, record)
                {
                    return Err(EditError::RemovalConflict);
                }
            }
            return if terminal.is_none() {
                Ok(())
            } else {
                Err(EditError::RemovalConflict)
            };
        };
        if self.removal_in_transition(source.id)
            || self.startup_custody.protects_terminal(&source.id)
            || self.terminal_retirements.contains_key(&source.id)
            || self.removal_chat_owner(source.id)
            || self.removal_has_terminal_successor(source)
        {
            return Err(EditError::RemovalConflict);
        }
        // A failed initial start has no worker receipt. The write transaction
        // also checks that the captured reservation is still pending and unbound.
        if before.pending_terminal_start {
            return if terminal.is_none()
                && capture.is_some()
                && !self.terminals.contains_key(&source.id)
            {
                Ok(())
            } else {
                Err(EditError::RemovalConflict)
            };
        }
        let latest = self
            .published_terminal_workers
            .latest
            .get(&source.id)
            .copied();
        match terminal {
            Some(TerminalRemovalBasis::Worker { owner, instance })
                if owner == self.proof()
                    && !instance.is_nil()
                    && latest == Some(*instance)
                    && self.terminals.get(&source.id).is_none_or(|record| {
                        record.handle.execution_instance() == *instance
                            && self
                                .descriptor(0, source.id)
                                .is_ok_and(|current| same_source(source, &current.session))
                    }) =>
            {
                Ok(())
            }
            Some(TerminalRemovalBasis::Absent {
                owner,
                latest_worker,
                history_epoch,
            }) if owner == self.proof()
                && latest_worker == &latest
                && *history_epoch == self.published_terminal_workers.epoch
                && !self.terminals.contains_key(&source.id)
                && self.startup_state() == crate::terminal_ipc::StartupState::Ready =>
            {
                Ok(())
            }
            _ => Err(EditError::RemovalConflict),
        }
    }

    /// Hold the runtime's recovery lease through the SQL commit. Retry can
    /// already be proving a replacement before it reserves its worker. Never
    /// wait here: that Retry may need this same daemon's writer or HostState.
    pub(in crate::host) fn try_absent_removal_lease(
        &self,
        edit: &ModelEdit,
    ) -> Result<Option<crate::daemon::RecoveryLease>, EditError> {
        let Some(socket) = &self.recovery_socket else {
            return Ok(None);
        };
        if !matches!(
            edit,
            ModelEdit::ChangeView {
                change: Change::RemoveSource {
                    terminal: Some(TerminalRemovalBasis::Absent { .. }),
                    ..
                },
                ..
            }
        ) {
            return Ok(None);
        }
        crate::daemon::RecoveryLease::acquire(socket, std::time::Duration::ZERO)
            .map(Some)
            .map_err(|_| EditError::RemovalConflict)
    }

    /// Retry can continue this pane under a different allocation while the
    /// canonical view still names the old one. A finished direct replacement
    /// keeps that pane while a window is attached and can publish its result.
    /// Spawn reservation and both absence checks share HostState with commit.
    pub(super) fn removal_has_terminal_successor(&self, source: &TerminalSession) -> bool {
        let root = source.recovery_origin.unwrap_or(source.id);
        let continues = |candidate: &TerminalSession| {
            candidate.id != source.id
                && (candidate.predecessor == Some(source.id)
                    || candidate.recovery_origin == Some(root))
        };
        self.spawning_terminals.values().any(continues)
            || self.terminals.values().any(|record| {
                continues(&record.session)
                    && ((record.session.predecessor == Some(source.id)
                        && self.presentation.has_subscribers(record.session.id))
                        || self.is_live(&record.session.id)
                        || self.removal_in_transition(record.session.id)
                        || self.removal_chat_owner(record.session.id)
                        || self.startup_custody.protects_terminal(&record.session.id))
            })
    }

    /// Every terminal ID known to this daemon that shares `source`'s
    /// `recovery_origin` or lies on a forward `predecessor` chain from
    /// `source.id`, across resident terminals, in-flight spawns, pending
    /// publications, and held agents.
    pub(in crate::host) fn recovery_lineage_sibling_ids(
        &self,
        source: &TerminalSession,
    ) -> Vec<TerminalId> {
        let root = source.recovery_origin.unwrap_or(source.id);
        let mut sessions: Vec<(TerminalId, Option<TerminalId>, Option<TerminalId>)> = Vec::new();
        for record in self.terminals.values() {
            sessions.push((
                record.session.id,
                record.session.recovery_origin,
                record.session.predecessor,
            ));
        }
        for session in self.spawning_terminals.values() {
            sessions.push((session.id, session.recovery_origin, session.predecessor));
        }
        for pending in self.publication_pending.values() {
            sessions.push((
                pending.source.id,
                pending.source.recovery_origin,
                pending.source.predecessor,
            ));
        }
        for (held_id, held) in self.held_agents() {
            let mut recorded = false;
            for chat in &held.sources {
                if let Some(terminal) = chat.terminal.as_deref() {
                    let held_origin = terminal
                        .recovery_origin
                        .or_else(|| (terminal.id == root).then_some(root));
                    sessions.push((held_id, held_origin, terminal.predecessor));
                    if terminal.id != held_id {
                        sessions.push((
                            terminal.id,
                            terminal.recovery_origin,
                            terminal.predecessor,
                        ));
                    }
                    recorded = true;
                }
            }
            if !recorded && (held_id == source.id || held_id == root) {
                sessions.push((held_id, Some(root), None));
            }
        }

        // Walk forward `predecessor` edges from `source.id` with a visited set
        // so cycles terminate safely.
        let mut visited = std::collections::HashSet::from([source.id]);
        let mut queue = std::collections::VecDeque::from([source.id]);
        let mut result = Vec::new();
        let mut included = std::collections::HashSet::new();
        let mut push = |id: TerminalId| {
            if id != source.id && included.insert(id) {
                result.push(id);
            }
        };

        while let Some(parent) = queue.pop_front() {
            for &(id, origin, predecessor) in &sessions {
                if origin.is_none_or(|origin| origin == root)
                    && predecessor == Some(parent)
                    && visited.insert(id)
                {
                    push(id);
                    queue.push_back(id);
                }
            }
        }
        for &(id, origin, _) in &sessions {
            if origin == Some(root) || id == root {
                push(id);
            }
        }
        result
    }

    fn removal_chat_owner(&self, id: TerminalId) -> bool {
        let worker = self.terminals.get(&id).map(|record| &record.handle);
        self.chats.values().any(|record| {
            record.session().id == id
                || record
                    .session()
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| terminal.id == id)
                || worker.is_some_and(|handle| {
                    record
                        .paired_terminal
                        .as_ref()
                        .is_some_and(|paired| paired.same_worker(handle))
                })
        })
    }
}
