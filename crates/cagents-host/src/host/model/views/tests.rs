use super::*;
use crate::model::{BrowserId, BrowserSession, CardId, CardKind};
use crate::workspace_model::views::Pane;

mod bindings;
mod compaction;
mod effects;
mod scope_retirements;
fn setup() -> (Registry, tempfile::TempDir, ChannelId, ChannelId) {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::at(&dir.path().join("model.sqlite3")).unwrap();
    registry
        .apply(&ModelEdit::OpenProject {
            repository: "/repo".into(),
            name: "repo".into(),
            kind: Default::default(),
        })
        .unwrap();
    let a = ChannelId::new();
    let b = ChannelId::new();
    for id in [a, b] {
        registry
            .apply(&ModelEdit::CreateChannel {
                id,
                repository: "/repo".into(),
                title: String::new(),
                title_source: Default::default(),
                checkout: None,
            })
            .unwrap();
    }
    (registry, dir, a, b)
}
fn pane() -> Pane {
    Pane {
        id: CardId::new(),
        title: "browser".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        scope: Some("/repo".into()),
        kind: CardKind::Browser(BrowserSession {
            id: BrowserId::new(),
            current_url: "https://example.com".parse().unwrap(),
            history: vec![],
            history_index: 0,
            scroll_x: 0.,
            scroll_y: 0.,
            fidelity: crate::model::BrowserRestoreFidelity::UrlOnly,
        }),
    }
}
fn seed(registry: &mut Registry, channel: ChannelId, panes: Vec<Pane>) {
    registry
        .apply(&ModelEdit::SeedView {
            scope: Scope::Channel(channel),
            panes,
            closed: vec![],
        })
        .unwrap();
}
fn edit(registry: &mut Registry, channel: ChannelId, change: Change) -> ModelEdit {
    ModelEdit::ChangeView {
        scope: Scope::Channel(channel),
        expected_revision: registry.view_revision(&Scope::Channel(channel)).unwrap(),
        operation: Uuid::new_v4(),
        change,
    }
}
#[test]
fn delayed_shared_close_preserves_replacement_and_operation_receipt() {
    let (mut registry, _, channel, _) = setup();
    let original = pane();
    seed(&mut registry, channel, vec![original.clone()]);
    let identity = registry.model().unwrap().identity;
    let mut removal = edit(
        &mut registry,
        channel,
        Change::RemoveSource {
            registry: identity,
            repository: "/repo".into(),
            before: original.clone(),
            terminal: None,
            capture: None,
        },
    );
    let mut replacement = original.clone();
    replacement.kind = pane().kind;
    let update = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original,
            pane: replacement.clone(),
        },
    );
    registry.apply(&update).unwrap();
    // The publisher retries a queued close against the latest revision.
    let operation = match &mut removal {
        ModelEdit::ChangeView {
            expected_revision,
            operation,
            ..
        } => {
            *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
            *operation
        }
        _ => unreachable!(),
    };
    let before = registry.model().unwrap();
    assert!(
        registry.apply(&removal).is_err(),
        "a delayed Close must refuse its replaced source"
    );
    assert_eq!(registry.model().unwrap(), before);
    assert!(!registry.view_operation_seen(operation).unwrap());
    assert_eq!(
        read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
        vec![replacement]
    );
}

#[test]
fn shared_close_context_scope_and_pending_start_are_atomic() {
    for mutation in 0..4 {
        let (mut registry, _, a, b) = setup();
        let original = pane();
        seed(&mut registry, a, vec![original.clone()]);
        let identity = registry.model().unwrap().identity;
        let mut change = Change::RemoveSource {
            registry: identity,
            repository: "/repo".into(),
            before: original.clone(),
            terminal: None,
            capture: None,
        };
        match mutation {
            0 => {
                if let Change::RemoveSource { registry, .. } = &mut change {
                    *registry = Uuid::new_v4();
                }
            }
            1 => {
                if let Change::RemoveSource { repository, .. } = &mut change {
                    *repository = "/other".into();
                }
            }
            2 => {
                let mut next = original.clone();
                next.pending_terminal_start = true;
                let update = edit(
                    &mut registry,
                    a,
                    Change::Update {
                        before: original.clone(),
                        pane: next,
                    },
                );
                registry.apply(&update).unwrap();
            }
            _ => {
                let transfer = edit(
                    &mut registry,
                    a,
                    Change::Transfer {
                        id: original.id,
                        destination: Scope::Channel(b),
                        before: None,
                    },
                );
                registry.apply(&transfer).unwrap();
            }
        }
        let removal = edit(&mut registry, a, change);
        let before = registry.model().unwrap();
        assert!(registry.apply(&removal).is_err(), "mutation {mutation}");
        assert_eq!(registry.model().unwrap(), before);
        let ModelEdit::ChangeView { operation, .. } = removal else {
            unreachable!()
        };
        assert!(!registry.view_operation_seen(operation).unwrap());
    }
}

#[test]
fn shared_close_rebases_presentation_and_replays_its_receipt() {
    let (mut registry, _, channel, _) = setup();
    let original = pane();
    seed(&mut registry, channel, vec![original.clone()]);
    let change = Change::RemoveSource {
        registry: registry.model().unwrap().identity,
        repository: "/repo".into(),
        before: original.clone(),
        terminal: None,
        capture: None,
    };
    let mut removal = edit(&mut registry, channel, change);
    let mut titled = original.clone();
    titled.title = "Peer's title".into();
    titled.width_fraction = 0.75;
    let update = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original,
            pane: titled,
        },
    );
    registry.apply(&update).unwrap();
    assert!(registry.apply(&removal).is_err());
    if let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut removal
    {
        *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
    }
    registry.apply(&removal).unwrap();
    let after = registry.model().unwrap();
    registry.apply(&removal).unwrap();
    assert_eq!(registry.model().unwrap(), after);
    assert!(
        after
            .views
            .iter()
            .find(|view| view.scope == Scope::Channel(channel))
            .unwrap()
            .panes
            .is_empty()
    );
}

#[test]
fn view_listings_read_each_view_whole_and_occupied_skips_emptied_views() {
    let (mut r, _, a, b) = setup();
    let kept = vec![pane(), live_source_pane(), live_chat_pane(None), pane()];
    let retired = [
        CardId::from_uuid(Uuid::from_u128(2)),
        CardId::from_uuid(Uuid::from_u128(1)),
    ];
    r.apply(&ModelEdit::SeedView {
        scope: Scope::Channel(a),
        panes: kept.clone(),
        closed: retired.to_vec(),
    })
    .unwrap();
    let emptied = pane();
    seed(&mut r, b, vec![emptied.clone()]);
    let remove = edit(&mut r, b, Change::Remove { id: emptied.id });
    r.apply(&remove).unwrap();
    let every = all(&r.db).unwrap();
    assert_eq!(every.len(), 2);
    for view in &every {
        assert_eq!(view, &read(&r.db, &view.scope).unwrap());
    }
    let active = read(&r.db, &Scope::Channel(a)).unwrap();
    assert_eq!(active.panes, kept);
    assert_eq!(active.retired, retired);
    assert_eq!(
        read(&r.db, &Scope::Channel(b)).unwrap().retired,
        [emptied.id]
    );
    assert_eq!(occupied(&r.db).unwrap(), vec![active.clone()]);
    // A listing's membership read agrees with the decoded panes.
    let session = |pane: &Pane| match &pane.kind {
        CardKind::Terminal(terminal) => Some(terminal.id),
        CardKind::Chat(chat) => Some(chat.id),
        _ => None,
    };
    assert_eq!(
        store::occupied_members(&r.db).unwrap(),
        vec![crate::host::model::ViewMembers {
            scope: active.scope.clone(),
            panes: active
                .panes
                .iter()
                .map(|pane| crate::host::model::PaneMember {
                    id: pane.id,
                    session: session(pane),
                    chat: matches!(pane.kind, CardKind::Chat(_)),
                })
                .collect(),
        }]
    );
    assert_eq!(occupied_for_start(&r.db).unwrap(), vec![active]);
}
#[test]
fn hosted_resource_ownership_reads_only_occupied_views() {
    let (mut r, _, a, b) = setup();
    let emptied = EmptiedView::plant(&mut r);
    let p = pane();
    let mut alias = p.clone();
    alias.id = CardId::new();
    let mut renamed = p.clone();
    renamed.title = "renamed".into();
    // Seeding, inserting and updating each look for the resource's pane,
    // applied here without the whole model an applied edit returns.
    let owner = emptied.unreadable_during(&mut r, |r| {
        let tx = r.db.transaction().unwrap();
        let change = |tx: &rusqlite::Transaction<'_>, channel, change| {
            let scope = Scope::Channel(channel);
            let edit = ModelEdit::ChangeView {
                expected_revision: read(tx, &scope).unwrap().revision,
                scope,
                operation: Uuid::new_v4(),
                change,
            };
            apply(tx, &edit).unwrap();
        };
        apply(
            &tx,
            &ModelEdit::SeedView {
                scope: Scope::Channel(a),
                panes: vec![p.clone()],
                closed: vec![],
            },
        )
        .unwrap();
        change(
            &tx,
            b,
            Change::Insert {
                pane: alias,
                before: None,
            },
        );
        change(
            &tx,
            a,
            Change::Update {
                before: p.clone(),
                pane: renamed.clone(),
            },
        );
        let owner = resource_owner(&tx, &pane_with_kind(&p)).unwrap();
        tx.commit().unwrap();
        owner
    });
    assert_eq!(owner, Some(p.id), "the resource's pane was found");
    assert!(
        read(&r.db, &Scope::Channel(b)).unwrap().panes.is_empty(),
        "the resource already has its pane in another view"
    );
    assert_eq!(
        read(&r.db, &Scope::Channel(a)).unwrap().panes,
        vec![renamed]
    );
}
fn pane_with_kind(of: &Pane) -> Pane {
    Pane {
        id: CardId::new(),
        ..of.clone()
    }
}
#[test]
fn migration_and_updates_keep_one_pane_per_hosted_resource() {
    let (mut r, _, a, b) = setup();
    let p = pane();
    let mut alias = p.clone();
    alias.id = CardId::new();
    seed(&mut r, a, vec![p.clone(), alias.clone()]);
    assert_eq!(
        read(&r.db, &Scope::Channel(a)).unwrap().panes,
        vec![p.clone()]
    );
    seed(&mut r, b, vec![alias]);
    assert!(read(&r.db, &Scope::Channel(b)).unwrap().panes.is_empty());
    let other = pane();
    seed(&mut r, b, vec![other.clone()]);
    let mut conflicting = other.clone();
    conflicting.kind = p.kind;
    let update = edit(
        &mut r,
        b,
        Change::Update {
            before: other.clone(),
            pane: conflicting,
        },
    );
    r.apply(&update).unwrap();
    assert_eq!(read(&r.db, &Scope::Channel(b)).unwrap().panes, vec![other]);
}
#[test]
fn worktrees_share_ownership_and_do_not_reopen_closed_projects() {
    let (mut r, _, a, _) = setup();
    let scope = Scope::Worktree {
        repository: "/repo".into(),
        path: "/repo/tree".into(),
    };
    // A worktree's legacy strip hands its pane to a channel, the one way
    // a pane crosses between them now.
    let p = pane();
    r.apply(&ModelEdit::SeedView {
        scope: scope.clone(),
        panes: vec![p.clone()],
        closed: vec![],
    })
    .unwrap();
    seed(&mut r, a, vec![]);
    let transfer = ModelEdit::ChangeView {
        expected_revision: r.view_revision(&scope).unwrap(),
        scope: scope.clone(),
        operation: uuid::Uuid::new_v4(),
        change: Change::Transfer {
            id: p.id,
            destination: Scope::Channel(a),
            before: None,
        },
    };
    r.apply(&transfer).unwrap();
    assert!(read(&r.db, &scope).unwrap().panes.is_empty());
    assert_eq!(read(&r.db, &Scope::Channel(a)).unwrap().panes, vec![p]);
    r.apply(&ModelEdit::CloseProject {
        repository: "/repo".into(),
    })
    .unwrap();
    assert!(r.model().unwrap().views.is_empty());
    r.apply(&ModelEdit::SeedView {
        scope,
        panes: vec![pane()],
        closed: vec![],
    })
    .unwrap();
    assert!(r.model().unwrap().projects.is_empty());
    assert!(r.model().unwrap().views.is_empty());
}
#[test]
fn concurrent_default_creation_accepts_only_one_pane() {
    let (mut r, _, a, _) = setup();
    seed(&mut r, a, vec![]);
    let first = pane();
    let second = pane();
    let winner = edit(
        &mut r,
        a,
        Change::InsertIfEmpty {
            pane: first.clone(),
        },
    );
    let mut loser = edit(&mut r, a, Change::InsertIfEmpty { pane: second });
    r.apply(&winner).unwrap();
    assert!(r.apply(&loser).is_err());
    if let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut loser
    {
        *expected_revision = r.view_revision(&Scope::Channel(a)).unwrap();
    }
    r.apply(&loser).unwrap();
    assert_eq!(read(&r.db, &Scope::Channel(a)).unwrap().panes, vec![first]);
}
#[test]
fn conflicts_and_durable_replay_do_not_overwrite_concurrent_fields() {
    let (mut r, dir, a, _) = setup();
    let p = pane();
    seed(&mut r, a, vec![p.clone()]);
    let mut width = p.clone();
    width.width_fraction = 0.7;
    let stale = edit(
        &mut r,
        a,
        Change::Update {
            before: p.clone(),
            pane: width,
        },
    );
    let mut title = p.clone();
    title.title = "renamed".into();
    let first = edit(
        &mut r,
        a,
        Change::Update {
            before: p.clone(),
            pane: title,
        },
    );
    r.apply(&first).unwrap();
    assert!(r.apply(&stale).is_err());
    let mut rebased = stale;
    if let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut rebased
    {
        *expected_revision = r.view_revision(&Scope::Channel(a)).unwrap();
    }
    r.apply(&rebased).unwrap();
    let before = r.model().unwrap();
    let v = &before.views[0];
    assert_eq!(v.panes[0].title, "renamed");
    assert_eq!(v.panes[0].width_fraction, 0.7);
    drop(r);
    let mut r = Registry::at(&dir.path().join("model.sqlite3")).unwrap();
    assert!(!r.apply(&rebased).unwrap().changed);
    assert_eq!(r.model().unwrap(), before);
}
fn live_source_pane() -> Pane {
    let terminal = crate::model::TerminalSession {
        id: crate::model::TerminalId::new(),
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
        launch: crate::model::LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec![],
            working_directory: "/repo".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        transcript_path: None,
        resume_hint: None,
        continuity: crate::model::TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("live"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("host"),
        },
    };
    Pane {
        kind: CardKind::Terminal(terminal),
        ..pane()
    }
}

fn live_chat_pane(thread: Option<&str>) -> Pane {
    let mut pane = live_source_pane();
    let CardKind::Terminal(terminal) = pane.kind else {
        unreachable!()
    };
    pane.kind = CardKind::Chat(crate::chat::Session {
        id: terminal.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: terminal.launch.clone(),
            session_id: thread.map(str::to_owned),
            draft_model: None,
        },
        proof: terminal.continuity.live_proof(),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    });
    pane
}

fn assert_canonical_channel_title(
    registry: &Registry,
    channel: ChannelId,
    title: &str,
    source: crate::model::ChannelTitleSource,
) {
    let model = registry.model().unwrap();
    let canonical = model.channel(channel).unwrap();
    assert_eq!(
        (canonical.title.as_str(), canonical.title_source),
        (title, source)
    );
}

#[test]
fn first_primary_adoption_and_thread_metadata_keep_the_accepted_channel_title() {
    use crate::model::ChannelTitleSource::{Manual, Prompt, Provider};
    for source in [Prompt, Provider, Manual] {
        let (mut registry, _directory, _, _) = setup();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: "/repo".into(),
                title: "Review the accepted task".into(),
                title_source: source,
                checkout: None,
            })
            .unwrap();
        let original = live_chat_pane(None);
        seed(&mut registry, channel, vec![original.clone()]);
        // A provider name with no previous primary is still discarded as
        // before; only the accepted prompt fallback is newly retained.
        assert_canonical_channel_title(
            &registry,
            channel,
            if source == Provider {
                ""
            } else {
                "Review the accepted task"
            },
            if source == Provider { Prompt } else { source },
        );
        if source == Provider {
            registry
                .apply(&ModelEdit::SuggestChannelTitle {
                    id: channel,
                    title: "Provider named task".into(),
                    source: Provider,
                })
                .unwrap();
        }
        let mut initialized = original.clone();
        let CardKind::Chat(chat) = &mut initialized.kind else {
            unreachable!()
        };
        chat.launch.session_id = Some("first-thread".into());
        let change = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: initialized,
            },
        );
        registry.apply(&change).unwrap();
        assert_canonical_channel_title(
            &registry,
            channel,
            if source == Provider {
                "Provider named task"
            } else {
                "Review the accepted task"
            },
            source,
        );
    }
}

#[test]
fn primary_replacements_and_removal_still_reset_only_inferred_channel_titles() {
    use crate::model::ChannelTitleSource::{Manual, Prompt, Provider};
    for source in [Prompt, Provider, Manual] {
        for transition in [
            "pane",
            "pane-same-thread",
            "runtime",
            "provider",
            "thread",
            "thread-lost",
            "removed",
        ] {
            let (mut registry, _directory, _, _) = setup();
            let channel = ChannelId::new();
            registry
                .apply(&ModelEdit::CreateChannel {
                    id: channel,
                    repository: "/repo".into(),
                    title: "Accepted task".into(),
                    title_source: Prompt,
                    checkout: None,
                })
                .unwrap();
            let original = live_chat_pane(Some("first-thread"));
            seed(&mut registry, channel, vec![original.clone()]);
            if source == Manual {
                registry
                    .apply(&ModelEdit::RetitleChannel {
                        id: channel,
                        title: "Chosen task".into(),
                    })
                    .unwrap();
            } else if source == Provider {
                registry
                    .apply(&ModelEdit::SuggestChannelTitle {
                        id: channel,
                        title: "Chosen task".into(),
                        source,
                    })
                    .unwrap();
            }
            let mut replacement = original.clone();
            let CardKind::Chat(chat) = &mut replacement.kind else {
                unreachable!()
            };
            let change = match transition {
                "pane" => Change::Insert {
                    pane: live_chat_pane(Some("other-thread")),
                    before: Some(original.id),
                },
                "pane-same-thread" => Change::Insert {
                    pane: live_chat_pane(Some("first-thread")),
                    before: Some(original.id),
                },
                // A new chat that has not reported a conversation yet.
                "runtime" => {
                    chat.id = crate::model::TerminalId::new();
                    chat.launch.session_id = None;
                    Change::Update {
                        before: original,
                        pane: replacement,
                    }
                }
                "provider" => {
                    chat.launch.provider = crate::agent::Provider::Claude;
                    Change::Update {
                        before: original,
                        pane: replacement,
                    }
                }
                "thread" => {
                    chat.launch.session_id = Some("other-thread".into());
                    Change::Update {
                        before: original,
                        pane: replacement,
                    }
                }
                "thread-lost" => {
                    chat.launch.session_id = None;
                    Change::Update {
                        before: original,
                        pane: replacement,
                    }
                }
                "removed" => Change::Remove { id: original.id },
                _ => unreachable!(),
            };
            let update = edit(&mut registry, channel, change);
            registry.apply(&update).unwrap();
            assert_canonical_channel_title(
                &registry,
                channel,
                if source == Manual { "Chosen task" } else { "" },
                if source == Manual { Manual } else { Prompt },
            );
        }
    }
}

#[test]
fn a_resumed_primary_conversation_keeps_its_automatic_channel_title() {
    use crate::model::ChannelTitleSource::{Prompt, Provider};
    for provider in [
        crate::agent::Provider::Claude,
        crate::agent::Provider::Codex,
    ] {
        for source in [Prompt, Provider] {
            for successor in ["resumed", "account", "reconnected"] {
                let (mut registry, _directory, _, _) = setup();
                let channel = ChannelId::new();
                registry
                    .apply(&ModelEdit::CreateChannel {
                        id: channel,
                        repository: "/repo".into(),
                        title: "Accepted task".into(),
                        title_source: Prompt,
                        checkout: None,
                    })
                    .unwrap();
                let mut original = live_chat_pane(Some("first-thread"));
                let CardKind::Chat(chat) = &mut original.kind else {
                    unreachable!()
                };
                chat.launch.provider = provider;
                seed(&mut registry, channel, vec![original.clone()]);
                if source == Provider {
                    registry
                        .apply(&ModelEdit::SuggestChannelTitle {
                            id: channel,
                            title: "Chosen task".into(),
                            source,
                        })
                        .unwrap();
                }
                let title = if source == Provider {
                    "Chosen task"
                } else {
                    "Accepted task"
                };
                let mut next = original.clone();
                let CardKind::Chat(chat) = &mut next.kind else {
                    unreachable!()
                };
                let started = crate::model::HostSessionProof {
                    host_session_id: "next-host".into(),
                    boot_id: "next-boot".into(),
                    host_incarnation: "next-owner".into(),
                };
                match successor {
                    // After a restart the same provider conversation
                    // resumes as a new chat, started by the new host.
                    "resumed" => {
                        chat.id = crate::model::TerminalId::new();
                        chat.proof = Some(started);
                    }
                    // The same conversation continued on another account.
                    "account" => {
                        chat.id = crate::model::TerminalId::new();
                        chat.proof = Some(started);
                        chat.launch.recipe.environment.insert(
                            crate::account::home_variable(provider).unwrap().into(),
                            "/other-account".into(),
                        );
                        let CardKind::Chat(source) = &original.kind else {
                            unreachable!()
                        };
                        assert!(crate::chat::is_account_recovery(source, chat));
                    }
                    // The same chat proved by a new host session.
                    "reconnected" => chat.proof = Some(started),
                    _ => unreachable!(),
                }
                let update = edit(
                    &mut registry,
                    channel,
                    Change::Update {
                        before: original,
                        pane: next,
                    },
                );
                registry.apply(&update).unwrap();
                assert_canonical_channel_title(&registry, channel, title, source);
            }
        }
    }
}

#[test]
fn resuming_an_unnamed_retained_claude_chat_keeps_its_channel_title() {
    let conversation = uuid::Uuid::new_v4().to_string();
    for (successor, started) in [
        ("confirmed", false),
        ("confirmed", true),
        ("unconfirmed", false),
        ("unconfirmed", true),
        ("different-launch", false),
        ("different-launch", true),
    ] {
        let (mut registry, _directory, _, _) = setup();
        let channel = ChannelId::new();
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: "/repo".into(),
                title: "Accepted task".into(),
                title_source: crate::model::ChannelTitleSource::Prompt,
                checkout: None,
            })
            .unwrap();
        let mut original = live_chat_pane(None);
        let CardKind::Chat(chat) = &mut original.kind else {
            unreachable!()
        };
        chat.launch.provider = crate::agent::Provider::Claude;
        chat.launch.recipe.program = "/usr/bin/claude".into();
        chat.native_continuity = crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        assert!(chat.has_unnamed_retained_actor());
        let original_chat = chat.clone();
        seed(&mut registry, channel, vec![original.clone()]);
        let mut next = original.clone();
        let CardKind::Chat(chat) = &mut next.kind else {
            unreachable!()
        };
        chat.id = crate::model::TerminalId::new();
        chat.proof = None;
        chat.native_continuity = crate::chat::NativeContinuity::ReconnectOnly;
        match successor {
            // The conversation the ended actor confirmed resumes.
            "confirmed" => chat.launch.session_id = Some(conversation.clone()),
            // An actor that confirmed none never had a prompt accepted,
            // so the pane starts its first conversation in place.
            "unconfirmed" => {}
            "different-launch" => chat.launch.recipe.arguments.push("--other".into()),
            _ => unreachable!(),
        }
        // The UI publishes the pane once the new host has started it:
        // under its complete proof, as a retained actor again.
        if started {
            chat.proof = Some(crate::model::HostSessionProof {
                host_session_id: "next-host".into(),
                boot_id: "next-boot".into(),
                host_incarnation: "next-owner".into(),
            });
            chat.native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            assert_eq!(
                crate::chat::is_retained_resume_commit(&original_chat, chat),
                successor != "different-launch"
            );
        }
        let update = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: next,
            },
        );
        registry.apply(&update).unwrap();
        assert_canonical_channel_title(
            &registry,
            channel,
            if successor == "different-launch" {
                ""
            } else {
                "Accepted task"
            },
            crate::model::ChannelTitleSource::Prompt,
        );
    }
}

#[test]
fn primary_chat_change_clears_only_an_inferred_channel_title() {
    for manual in [false, true] {
        let (mut registry, _directory, _, _) = setup();
        let channel = ChannelId::new();
        // Default titles are manual/legacy names. This case must own a
        // genuinely inferred channel before testing automatic clearing.
        registry
            .apply(&ModelEdit::CreateChannel {
                id: channel,
                repository: "/repo".into(),
                title: "Initial inferred title".into(),
                title_source: crate::model::ChannelTitleSource::Prompt,
                checkout: None,
            })
            .unwrap();
        let original = live_chat_pane(Some("first-thread"));
        seed(&mut registry, channel, vec![original.clone()]);
        registry
            .apply(&if manual {
                ModelEdit::RetitleChannel {
                    id: channel,
                    title: "User chosen".into(),
                }
            } else {
                ModelEdit::SuggestChannelTitle {
                    id: channel,
                    title: "Provider chosen".into(),
                    source: crate::model::ChannelTitleSource::Provider,
                }
            })
            .unwrap();
        assert_eq!(
            registry.model().unwrap().channel(channel).unwrap().title,
            if manual {
                "User chosen"
            } else {
                "Provider chosen"
            },
            "establish the naming source before replacing the primary thread"
        );
        let mut successor = original.clone();
        let CardKind::Chat(chat) = &mut successor.kind else {
            unreachable!()
        };
        chat.launch.session_id = Some("replacement-thread".into());
        let update = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: successor,
            },
        );
        registry.apply(&update).unwrap();
        let model = registry.model().unwrap();
        let canonical = model.channel(channel).unwrap();
        assert_eq!(canonical.title, if manual { "User chosen" } else { "" });
    }
}

#[test]
fn source_update_retries_refuse_concurrent_sources_without_acknowledging_partial_intent() {
    for advance in 0..4 {
        let (mut registry, directory, channel, _) = setup();
        let original = live_source_pane();
        seed(&mut registry, channel, vec![original.clone()]);
        let mut requested = original.clone();
        if let CardKind::Terminal(terminal) = &mut requested.kind {
            terminal.resume_hint = Some("old source update".into());
        }
        requested.title = "independent title".into();
        requested.width_fraction = 0.7;
        let mut delayed = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original.clone(),
                pane: requested,
            },
        );
        let operation = match &delayed {
            ModelEdit::ChangeView { operation, .. } => *operation,
            _ => unreachable!(),
        };
        // Simulate a writer committing after the client read/preflight.
        let mut writer = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        let mut current = original.clone();
        match advance {
            0 => {
                if let CardKind::Terminal(terminal) = &mut current.kind {
                    terminal.id = crate::model::TerminalId::new();
                }
            }
            1 => {
                if let CardKind::Terminal(terminal) = &mut current.kind {
                    terminal.transcript_path = Some("/repo/new-transcript".into());
                }
            }
            2 => current.pending_terminal_start = true,
            3 => current.scope = Some("/repo/new-location".into()),
            _ => unreachable!(),
        }
        let advance = edit(
            &mut writer,
            channel,
            Change::Update {
                before: original.clone(),
                pane: current.clone(),
            },
        );
        writer.apply(&advance).unwrap();
        // An otherwise valid revision refresh cannot authorize stale source intent.
        if let ModelEdit::ChangeView {
            expected_revision, ..
        } = &mut delayed
        {
            *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
        }
        let before = registry.model().unwrap();
        assert_eq!(
            registry.apply(&delayed).unwrap_err(),
            Registry::VIEW_SOURCE_CONFLICT
        );
        assert_eq!(registry.model().unwrap(), before);
        assert!(!registry.view_operation_seen(operation).unwrap());
        drop(registry);
        let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
        assert!(!registry.view_operation_seen(operation).unwrap());
        // Presentation is a distinct operation; refusal did not silently commit it.
        let mut presentation = original.clone();
        presentation.title = "independent title".into();
        presentation.width_fraction = 0.7;
        let presentation = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: presentation,
            },
        );
        registry.apply(&presentation).unwrap();
        current.title = "independent title".into();
        current.width_fraction = 0.7;
        assert_eq!(
            read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
            vec![current]
        );
    }
}

#[test]
fn source_update_fence_preserves_new_confirmed_chat_thread() {
    let (mut registry, _, channel, _) = setup();
    let mut original = live_source_pane();
    let CardKind::Terminal(terminal) = original.kind else {
        unreachable!()
    };
    original.kind = CardKind::Chat(crate::chat::Session {
        id: terminal.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: terminal.launch.clone(),
            session_id: Some("thread-one".into()),
            draft_model: None,
        },
        proof: terminal.continuity.live_proof(),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    });
    seed(&mut registry, channel, vec![original.clone()]);
    let mut delayed = original.clone();
    if let CardKind::Chat(chat) = &mut delayed.kind {
        chat.terminal = Some(Box::new(terminal));
    }
    let mut current = original.clone();
    if let CardKind::Chat(chat) = &mut current.kind {
        chat.launch.session_id = Some("thread-two".into());
    }
    let confirmed = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original.clone(),
            pane: current.clone(),
        },
    );
    registry.apply(&confirmed).unwrap();
    let delayed = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original,
            pane: delayed,
        },
    );
    let before = registry.model().unwrap();
    assert_eq!(
        registry.apply(&delayed).unwrap_err(),
        Registry::VIEW_SOURCE_CONFLICT
    );
    assert_eq!(registry.model().unwrap(), before);
    assert_eq!(
        read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
        vec![current]
    );
}

#[test]
fn stale_pending_or_location_only_intent_cannot_modify_a_successor() {
    for pending in [true, false] {
        let (mut registry, _, channel, _) = setup();
        let original = live_source_pane();
        seed(&mut registry, channel, vec![original.clone()]);
        let mut successor = original.clone();
        if let CardKind::Terminal(terminal) = &mut successor.kind {
            terminal.id = crate::model::TerminalId::new();
        }
        let replace = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original.clone(),
                pane: successor,
            },
        );
        registry.apply(&replace).unwrap();
        let mut stale = original.clone();
        if pending {
            stale.pending_terminal_start = true;
        } else {
            stale.scope = Some("/repo/old-location".into());
        }
        let stale = edit(
            &mut registry,
            channel,
            Change::Update {
                before: original,
                pane: stale,
            },
        );
        let before = registry.model().unwrap();
        assert_eq!(
            registry.apply(&stale).unwrap_err(),
            Registry::VIEW_SOURCE_CONFLICT
        );
        assert_eq!(registry.model().unwrap(), before);
    }
}

#[test]
fn a_source_update_whose_result_already_holds_applies_its_presentation() {
    let (mut registry, directory, channel, _) = setup();
    let original = live_source_pane();
    seed(&mut registry, channel, vec![original.clone()]);
    let mut attached = original.clone();
    if let CardKind::Terminal(terminal) = &mut attached.kind {
        terminal.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("replacement"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("replacement"),
        };
    }
    // Each window read the old record, and each reports the same attachment.
    let mut peer = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original.clone(),
            pane: attached.clone(),
        },
    );
    let mut writer = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    let first = edit(
        &mut writer,
        channel,
        Change::Update {
            before: original.clone(),
            pane: attached.clone(),
        },
    );
    writer.apply(&first).unwrap();
    let mut titled = attached.clone();
    titled.title = "independent title".into();
    if let ModelEdit::ChangeView {
        expected_revision,
        change,
        ..
    } = &mut peer
    {
        *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
        *change = Change::Update {
            before: original,
            pane: titled.clone(),
        };
    }
    registry.apply(&peer).unwrap();
    assert_eq!(
        read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
        vec![titled]
    );
}

/// A pane under `live_source_pane`'s terminal, attached under another proof.
fn attached_under(original: &Pane, host: &str) -> Pane {
    let mut attached = original.clone();
    if let CardKind::Terminal(terminal) = &mut attached.kind {
        terminal.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new(host),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new(host),
        };
    }
    attached
}

/// Commits `advance` through another writer, then applies a stale client's
/// update from `original` to `requested`, read before that commit.
fn stale_update_after(
    original: Pane,
    requested: Pane,
    advance: impl FnOnce(&mut Registry, ChannelId, &Pane),
) -> (Result<(), String>, Vec<Pane>, Vec<crate::model::CardId>) {
    let (mut registry, directory, channel, _) = setup();
    seed(&mut registry, channel, vec![original.clone()]);
    let mut stale = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original.clone(),
            pane: requested,
        },
    );
    let mut writer = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    advance(&mut writer, channel, &original);
    if let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut stale
    {
        *expected_revision = registry.view_revision(&Scope::Channel(channel)).unwrap();
    }
    let result = registry.apply(&stale).map(|_| ());
    let view = read(&registry.db, &Scope::Channel(channel)).unwrap();
    (result, view.panes, view.retired)
}

#[test]
fn a_source_update_conflicts_unless_all_of_its_source_or_result_holds() {
    let before = live_source_pane();
    let result = attached_under(&before, "result");
    let view = |current: Pane| crate::workspace_model::views::View {
        panes: vec![current],
        ..crate::workspace_model::views::View::empty(Scope::Channel(ChannelId::new()))
    };
    let conflicts = |current: Pane| view(current).source_update_conflicts(&before, &result);
    assert!(!conflicts(before.clone()));
    assert!(!conflicts(result.clone()));
    assert!(conflicts(attached_under(&before, "another")));
    for held in [&before, &result] {
        let mut started = held.clone();
        started.pending_terminal_start = !started.pending_terminal_start;
        assert!(conflicts(started));
        let mut moved = held.clone();
        moved.scope = Some("/elsewhere".into());
        assert!(conflicts(moved));
    }
    // Presentation alone never conflicts, whatever the record says now.
    let mut titled = before.clone();
    titled.title = "independent title".into();
    assert!(!view(attached_under(&before, "another")).source_update_conflicts(&before, &titled));
}

#[test]
fn a_stale_client_cannot_overwrite_a_newer_attachment() {
    let original = live_source_pane();
    let requested = attached_under(&original, "older");
    let newer = attached_under(&original, "newer");
    let committed = newer.clone();
    let (result, panes, _) = stale_update_after(original, requested, |writer, channel, base| {
        let change = edit(
            writer,
            channel,
            Change::Update {
                before: base.clone(),
                pane: committed,
            },
        );
        writer.apply(&change).unwrap();
    });
    assert_eq!(result.unwrap_err(), Registry::VIEW_SOURCE_CONFLICT);
    assert_eq!(panes, vec![newer]);
}

#[test]
fn a_stale_client_cannot_revive_an_ended_terminal() {
    let original = live_source_pane();
    let requested = attached_under(&original, "attached");
    // The terminal reached this proof and then ended, so the requested
    // record is one the registry has already moved past.
    let attached = requested.clone();
    let mut ended = requested.clone();
    if let CardKind::Terminal(terminal) = &mut ended.kind {
        terminal.continuity = crate::model::TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
    }
    let committed = ended.clone();
    let (result, panes, _) = stale_update_after(original, requested, |writer, channel, base| {
        for (before, pane) in [(base.clone(), attached.clone()), (attached, committed)] {
            let change = edit(writer, channel, Change::Update { before, pane });
            writer.apply(&change).unwrap();
        }
    });
    assert_eq!(result.unwrap_err(), Registry::VIEW_SOURCE_CONFLICT);
    assert_eq!(panes, vec![ended]);
}

#[test]
fn a_stale_client_cannot_bring_back_a_retired_terminal() {
    let original = live_source_pane();
    let id = original.id;
    let requested = attached_under(&original, "attached");
    let (result, panes, retired) = stale_update_after(original, requested, |writer, channel, _| {
        let change = edit(writer, channel, Change::Remove { id });
        writer.apply(&change).unwrap();
    });
    assert!(result.is_err(), "a retired pane accepted an update");
    assert!(panes.is_empty(), "the retired pane came back: {panes:?}");
    assert!(retired.contains(&id));
}

#[test]
fn exact_source_basis_allows_lifecycle_updates_and_durable_replay() {
    let (mut registry, directory, channel, _) = setup();
    let original = live_source_pane();
    seed(&mut registry, channel, vec![original.clone()]);
    let mut ended = original.clone();
    if let CardKind::Terminal(terminal) = &mut ended.kind {
        terminal.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
            recipe: terminal.launch.clone(),
            last_exit: None,
        };
    }
    let change = edit(
        &mut registry,
        channel,
        Change::Update {
            before: original,
            pane: ended.clone(),
        },
    );
    registry.apply(&change).unwrap();
    assert_eq!(
        read(&registry.db, &Scope::Channel(channel)).unwrap().panes,
        vec![ended]
    );
    let committed = registry.model().unwrap();
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert!(!registry.apply(&change).unwrap().changed);
    assert_eq!(registry.model().unwrap(), committed);
}

#[test]
fn stale_seed_cannot_resurrect_a_removed_pane() {
    let (mut r, _, a, _) = setup();
    let p = pane();
    seed(&mut r, a, vec![p.clone()]);
    let removal = edit(&mut r, a, Change::Remove { id: p.id });
    r.apply(&removal).unwrap();
    seed(&mut r, a, vec![p]);
    assert!(read(&r.db, &Scope::Channel(a)).unwrap().panes.is_empty());
}
#[test]
fn retirement_fences_seeds_and_inserts_in_another_scope_after_restart() {
    let (mut registry, directory, source, destination) = setup();
    let closed = pane();
    seed(&mut registry, source, vec![closed.clone()]);
    let remove = edit(&mut registry, source, Change::Remove { id: closed.id });
    registry.apply(&remove).unwrap();
    drop(registry);

    // The predecessor schema already holds the tombstone. Upgrading
    // indexes it without changing its scope or losing the retirement.
    let path = directory.path().join("model.sqlite3");
    assert_eq!(schema::downgrade(&path, 35).unwrap(), Some(SCHEMA_VERSION));
    let mut registry = Registry::at(&path).unwrap();
    assert_eq!(registry.subscriber_snapshot().unwrap().1, vec![closed.id]);
    seed(&mut registry, destination, vec![closed.clone()]);
    let scope = Scope::Channel(destination);
    let baseline = read(&registry.db, &scope).unwrap();
    assert!(baseline.panes.is_empty());
    for change in [
        Change::Insert {
            pane: closed.clone(),
            before: None,
        },
        Change::InsertIfEmpty {
            pane: closed.clone(),
        },
    ] {
        let insert = edit(&mut registry, destination, change);
        let applied = registry.apply(&insert).unwrap();
        assert!(!applied.changed);
        assert!(applied.effects.is_empty());
        assert_eq!(read(&registry.db, &scope).unwrap(), baseline);
    }
    // Opening the same resource in a newly allocated pane is allowed.
    let reopened = pane_with_kind(&closed);
    let insert = edit(
        &mut registry,
        destination,
        Change::InsertIfEmpty {
            pane: reopened.clone(),
        },
    );
    assert!(registry.apply(&insert).unwrap().changed);
    assert_eq!(read(&registry.db, &scope).unwrap().panes, vec![reopened]);
}
#[test]
fn transfer_is_atomic_unique_and_reversible() {
    let (mut r, _, a, b) = setup();
    let p = pane();
    seed(&mut r, a, vec![p.clone()]);
    seed(&mut r, b, vec![p.clone()]);
    assert!(read(&r.db, &Scope::Channel(b)).unwrap().panes.is_empty());
    let duplicate = edit(
        &mut r,
        b,
        Change::Insert {
            pane: p.clone(),
            before: None,
        },
    );
    assert!(r.apply(&duplicate).is_err());
    for (source, destination) in [(a, b), (b, a)] {
        let transfer = edit(
            &mut r,
            source,
            Change::Transfer {
                id: p.id,
                destination: Scope::Channel(destination),
                before: None,
            },
        );
        r.apply(&transfer).unwrap();
        assert!(
            read(&r.db, &Scope::Channel(source))
                .unwrap()
                .panes
                .is_empty()
        );
        assert_eq!(
            read(&r.db, &Scope::Channel(destination)).unwrap().panes,
            vec![p.clone()]
        );
        assert_eq!(
            owner(&r.db, p.id).unwrap(),
            Some(Scope::Channel(destination))
        );
    }
}

#[test]
fn transfer_rejects_missing_targets_and_foreign_file_views_without_any_mutation() {
    let (mut r, _, a, b) = setup();
    let p = pane();
    let mut files = pane();
    files.kind = CardKind::Repository(crate::model::RepositoryView {
        project: crate::model::ProjectId::new(),
        repository: "/repo".into(),
        worktree: "/repo".into(),
        selected_file: None,
        reveal: None,
    });
    seed(&mut r, a, vec![p.clone(), files.clone()]);
    let foreign = ChannelId::new();
    r.apply(&ModelEdit::OpenProject {
        repository: "/other".into(),
        name: "other".into(),
        kind: Default::default(),
    })
    .unwrap();
    r.apply(&ModelEdit::CreateChannel {
        id: foreign,
        repository: "/other".into(),
        title: "foreign".into(),
        title_source: Default::default(),
        checkout: None,
    })
    .unwrap();
    for (source, id, destination) in [
        (a, p.id, Scope::Channel(ChannelId::new())),
        (a, files.id, Scope::Channel(foreign)),
        (a, CardId::new(), Scope::Channel(b)),
        (a, CardId::new(), Scope::Channel(a)),
        (ChannelId::new(), p.id, Scope::Channel(b)),
        (
            a,
            p.id,
            Scope::Worktree {
                repository: "/other".into(),
                path: "/other/tree".into(),
            },
        ),
    ] {
        let before = r.model().unwrap();
        let transfer = edit(
            &mut r,
            source,
            Change::Transfer {
                id,
                destination,
                before: None,
            },
        );
        assert!(
            r.apply(&transfer).is_err(),
            "invalid transfer must report failure"
        );
        assert_eq!(
            r.model().unwrap(),
            before,
            "failed transfer must roll back all views and metadata"
        );
    }
    let same = edit(
        &mut r,
        a,
        Change::Transfer {
            id: p.id,
            destination: Scope::Channel(a),
            before: None,
        },
    );
    let before = r.model().unwrap();
    assert!(!r.apply(&same).unwrap().changed);
    assert_eq!(r.model().unwrap(), before);
    // A page belongs to no project, so another project's channel takes
    // it (#6630), and it can come back.
    for (from, to) in [(a, foreign), (foreign, a)] {
        let transfer = edit(
            &mut r,
            from,
            Change::Transfer {
                id: p.id,
                destination: Scope::Channel(to),
                before: None,
            },
        );
        assert!(r.apply(&transfer).unwrap().changed);
        assert!(
            read(&r.db, &Scope::Channel(to))
                .unwrap()
                .panes
                .iter()
                .any(|held| held.id == p.id)
        );
    }
}

#[test]
fn transfer_fences_stale_edits_and_replays_without_moving_a_pane_twice() {
    let (mut r, _, a, b) = setup();
    let p = pane();
    seed(&mut r, a, vec![p.clone()]);
    let mut transfer = edit(
        &mut r,
        a,
        Change::Transfer {
            id: p.id,
            destination: Scope::Channel(b),
            before: None,
        },
    );
    let update = edit(
        &mut r,
        a,
        Change::Insert {
            pane: pane(),
            before: None,
        },
    );
    r.apply(&update).unwrap();
    let before = r.model().unwrap();
    assert!(
        r.apply(&transfer)
            .unwrap_err()
            .contains("revision conflict")
    );
    assert_eq!(r.model().unwrap(), before);
    if let ModelEdit::ChangeView {
        expected_revision, ..
    } = &mut transfer
    {
        *expected_revision = r.view_revision(&Scope::Channel(a)).unwrap();
    }
    r.apply(&transfer).unwrap();
    let moved = r.model().unwrap();
    assert!(!r.apply(&transfer).unwrap().changed);
    assert_eq!(r.model().unwrap(), moved);
}

#[test]
fn transfer_rejects_equal_unproved_managed_sessions_without_mutation() {
    use crate::{
        agent::Provider,
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        model::{BootId, HostIncarnation, HostSessionId, TerminalContinuity, TerminalSession},
    };
    // Persisted legacy/malformed records can compare equal without carrying
    // complete proof. Both preflight and the transaction must refuse them.
    for (native_chat, proof_present) in [(true, false), (true, true), (false, true)] {
        let (mut r, _directory, a, b) = setup();
        let accepted = r
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: "/repo".into(),
                            directory: "/repo".into(),
                            placement: Some(Scope::Channel(a)),
                        },
                        surface: if native_chat {
                            Surface::Chat
                        } else {
                            Surface::Terminal
                        },
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Work".into(),
                    idempotency_key: "unproved-transfer".into(),
                },
                1,
            )
            .unwrap();
        let terminal = TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::Live {
                host_session_id: HostSessionId::new(""),
                boot_id: BootId::new(""),
                host_incarnation: HostIncarnation::new(""),
            },
        };
        let source = if !native_chat {
            HostedSession::Terminal(terminal)
        } else {
            HostedSession::Chat(crate::chat::Session {
                id: terminal.id,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    recipe: terminal.launch.clone(),
                    session_id: None,
                    draft_model: None,
                },
                proof: if proof_present {
                    terminal.continuity.live_proof()
                } else {
                    None
                },
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            })
        };
        r.bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        let p = Pane {
            kind: match source {
                HostedSession::Chat(session) => CardKind::Chat(session),
                HostedSession::Terminal(session) => CardKind::Terminal(session),
            },
            ..pane()
        };
        seed(&mut r, a, vec![p.clone()]);
        let change = Change::Transfer {
            id: p.id,
            destination: Scope::Channel(b),
            before: None,
        };
        let transfer = edit(&mut r, a, change.clone());
        let before = r.model().unwrap();
        assert!(
            r.view_change_refusal(&Scope::Channel(a), &change)
                .unwrap()
                .is_some()
        );
        assert!(r.apply(&transfer).unwrap_err().contains("changed process"));
        assert_eq!(
            r.model().unwrap(),
            before,
            "equal unproved descriptors preserve both views, Agent and model sequence"
        );
    }
}

#[test]
fn authenticated_adoption_refreshes_canonical_panes_and_stale_transfer_still_refuses() {
    use crate::{
        agent::Provider,
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
    };
    for (native_chat, console, changed_launch, evidence) in [
        (false, false, false, "exact"),
        (false, false, true, "exact"),
        (true, false, false, "exact"),
        (true, false, true, "exact"),
        (true, true, false, "exact"),
        (true, false, false, "thread"),
        (true, false, false, "recipe"),
        (true, false, false, "proof"),
        (true, false, false, "unproved"),
        (true, false, false, "alias"),
        (true, false, false, "absent"),
        (true, false, false, "retired"),
        (true, false, false, "changed-thread"),
        (true, false, false, "learn-thread"),
    ] {
        let (mut r, _directory, a, b) = setup();
        let accepted = r
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::New(Spec {
                        provider: Provider::Claude,
                        account: None,
                        target: Target {
                            repository: "/repo".into(),
                            directory: "/repo".into(),
                            placement: Some(Scope::Channel(a)),
                        },
                        surface: if native_chat {
                            Surface::Chat
                        } else {
                            Surface::Terminal
                        },
                        model: None,
                        permission_mode: None,
                        reasoning_effort: None,
                    }),
                    prompt: "Work".into(),
                    idempotency_key: "successor-transfer".into(),
                },
                1,
            )
            .unwrap();
        let terminal = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: crate::model::HostSessionId::new("live"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("host"),
            },
        };
        let mut source = if native_chat {
            HostedSession::Chat(crate::chat::Session {
                id: terminal.id,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    recipe: terminal.launch.clone(),
                    session_id: Some(uuid::Uuid::new_v4().to_string()),
                    draft_model: None,
                },
                proof: terminal.continuity.live_proof(),
                terminal: Some(Box::new(terminal.clone())),
                owned_codex_listener: None,
                native_continuity: Default::default(),
            })
        } else {
            HostedSession::Terminal(terminal.clone())
        };
        if evidence == "learn-thread"
            && let HostedSession::Chat(session) = &mut source
        {
            session.launch.session_id = None;
        }
        let original = r
            .bind_agent(accepted.agent.id, None, source.clone())
            .unwrap();
        if console {
            r.bind_agent_console(original.id, &source, terminal.clone())
                .unwrap();
        }
        let presentation = |session: &HostedSession| match session {
            HostedSession::Chat(session) if !console => CardKind::Chat(session.clone()),
            HostedSession::Chat(session) => {
                CardKind::Terminal(session.terminal.as_deref().cloned().unwrap())
            }
            HostedSession::Terminal(session) => CardKind::Terminal(session.clone()),
        };
        let mut p = Pane {
            id: CardId::from_uuid(original.id.as_uuid()),
            kind: presentation(&source),
            user_title: Some("My retained actor".into()),
            agent_title: None,
            width_fraction: 0.75,
            ..pane()
        };
        if let CardKind::Chat(session) = &mut p.kind {
            match evidence {
                "thread" => session.launch.session_id = Some(uuid::Uuid::new_v4().to_string()),
                "recipe" => session.launch.recipe.arguments.push("unrelated".into()),
                "proof" => {
                    session.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("unrelated")
                }
                "unproved" => session.proof = None,
                _ => {}
            }
        }
        if evidence == "alias" {
            p.id = CardId::new();
        }
        seed(
            &mut r,
            a,
            if evidence == "absent" {
                vec![]
            } else {
                vec![p.clone()]
            },
        );
        if evidence == "retired" {
            let removal = edit(&mut r, a, Change::Remove { id: p.id });
            r.apply(&removal).unwrap();
        }
        r.apply(&ModelEdit::SuggestChannelTitle {
            id: a,
            title: "Retained conversation".into(),
            source: crate::model::ChannelTitleSource::Provider,
        })
        .unwrap();
        let before_adoption = r.model().unwrap();
        let before_view = read(&r.db, &Scope::Channel(a)).unwrap();
        let mut successor = source.clone();
        match &mut successor {
            HostedSession::Chat(session) => {
                if matches!(evidence, "changed-thread" | "learn-thread") {
                    session.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
                }
                if changed_launch {
                    session.launch.recipe.arguments.push("successor".into());
                } else {
                    session.proof.as_mut().unwrap().host_incarnation =
                        crate::model::HostIncarnation::new("successor");
                    session.terminal.as_mut().unwrap().continuity =
                        crate::model::TerminalContinuity::Live {
                            host_session_id: crate::model::HostSessionId::new("live"),
                            boot_id: crate::model::BootId::new("boot"),
                            host_incarnation: crate::model::HostIncarnation::new("successor"),
                        };
                }
            }
            HostedSession::Terminal(session) => {
                if changed_launch {
                    session.launch.arguments.push("successor".into());
                } else {
                    session.continuity = crate::model::TerminalContinuity::Live {
                        host_session_id: crate::model::HostSessionId::new("live"),
                        boot_id: crate::model::BootId::new("boot"),
                        host_incarnation: crate::model::HostIncarnation::new("successor"),
                    };
                }
            }
        }
        if !changed_launch && matches!(evidence, "exact" | "learn-thread") {
            // A failed pane write must roll back Agent ownership as well.
            r.db.execute_batch("CREATE TRIGGER reject_pane_adoption BEFORE UPDATE ON view_scopes BEGIN SELECT RAISE(ABORT, 'fixture failed pane commit'); END;").unwrap();
            assert!(
                r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                    .is_err()
            );
            assert_eq!(r.model().unwrap(), before_adoption);
            r.db.execute_batch("DROP TRIGGER reject_pane_adoption;")
                .unwrap();
            // Here the pane write succeeds first; a later ownership write
            // must roll it back together with the model revision/sequence.
            r.db.execute_batch("CREATE TRIGGER reject_agent_adoption BEFORE UPDATE ON agents BEGIN SELECT RAISE(ABORT, 'fixture failed agent commit'); END;").unwrap();
            assert!(
                r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                    .is_err()
            );
            assert_eq!(r.model().unwrap(), before_adoption);
            r.db.execute_batch("DROP TRIGGER reject_agent_adoption;")
                .unwrap();
        }
        assert!(
            r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                .unwrap()
        );
        let refreshed = Pane {
            kind: presentation(&successor),
            ..p.clone()
        };
        let current = r.model().unwrap();
        let current_agent = r.agent(original.id).unwrap();
        let current_view = read(&r.db, &Scope::Channel(a)).unwrap();
        assert_eq!(current.sequence, before_adoption.sequence + 1);
        if !matches!(evidence, "exact" | "learn-thread") {
            assert_eq!(
                current_view, before_view,
                "{evidence} must not authorize canonical pane recovery"
            );
            continue;
        }
        if !changed_launch || !native_chat {
            assert_eq!(current_view.panes, vec![refreshed.clone()]);
            assert_eq!(current_view.revision, before_view.revision + 1);
            let display = crate::workspace_model::views::ManagedDisplayIndex::new(&current);
            assert!(display.permits_projection(&current_agent, &refreshed));
            assert!(display.resolve(&current_agent).is_some());
            let mut ambiguous = current.clone();
            ambiguous.views.push(current_view.clone());
            assert!(
                crate::workspace_model::views::ManagedDisplayIndex::new(&ambiguous)
                    .resolve(&current_agent)
                    .is_none()
            );
            assert_eq!(current.channels, before_adoption.channels);
            // Recreate a genuinely stale source after the atomic adoption.
            // This simulates replacement/corrupt old evidence, rather than
            // requiring normal holder recovery to publish an inert pane.
            store::overwrite_panes(&r.db, &Scope::Channel(a), std::slice::from_ref(&p));
            let stale_sequence = r.model().unwrap().sequence;
            assert!(
                r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                    .unwrap()
            );
            assert_eq!(
                read(&r.db, &Scope::Channel(a)).unwrap().panes,
                vec![refreshed.clone()]
            );
            assert_eq!(r.model().unwrap().sequence, stale_sequence + 1);
            assert!(
                !r.adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
                    .unwrap()
            );
            store::overwrite_panes(&r.db, &Scope::Channel(a), std::slice::from_ref(&p));
        } else {
            assert_eq!(
                current_view, before_view,
                "changed launch is not pane continuity"
            );
        }
        let change = Change::Transfer {
            id: p.id,
            destination: Scope::Channel(b),
            before: None,
        };
        let transfer = edit(&mut r, a, change.clone());
        let before = r.model().unwrap();
        assert!(
            r.view_change_refusal(&Scope::Channel(a), &change)
                .unwrap()
                .unwrap()
                .contains("changed process")
        );
        assert!(r.apply(&transfer).unwrap_err().contains("changed process"));
        assert_eq!(
            r.model().unwrap(),
            before,
            "stale proof/launch must preserve both views, agent and sequence"
        );
        let refresh = edit(
            &mut r,
            a,
            Change::Update {
                before: p,
                pane: refreshed.clone(),
            },
        );
        assert!(r.apply(&refresh).unwrap().changed);
        let transfer = edit(&mut r, a, change);
        assert!(r.apply(&transfer).unwrap().changed);
        let moved = r.agent(original.id).unwrap();
        assert_eq!(moved.placement, Scope::Channel(b));
        assert_eq!(moved.session, Some(successor));
        assert_eq!(moved.spec, original.spec);
        assert_eq!(
            read(&r.db, &Scope::Channel(b)).unwrap().panes,
            vec![refreshed]
        );
    }
}

#[test]
fn transfer_commits_agent_placement_with_pane_ownership_and_preserves_the_live_session() {
    use crate::{
        agent::Provider,
        agent_execution::{
            Destination, HostedSession, Origin, Spec, State, Submit, Surface, Target, Update,
        },
    };
    for native_chat in [false, true] {
        let (mut r, dir, a, b) = setup();
        let request = Submit {
            name: Some("worker".into()),
            destination: Destination::New(Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: "/repo".into(),
                    directory: "/repo".into(),
                    placement: Some(Scope::Channel(a)),
                },
                surface: if native_chat {
                    Surface::Chat
                } else {
                    Surface::Terminal
                },
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            }),
            prompt: "Keep working".into(),
            idempotency_key: "transfer-agent".into(),
        };
        let accepted = r.submit_agent(&Origin::User, &request, 1).unwrap();
        let terminal = crate::model::TerminalSession {
            id: crate::model::TerminalId::new(),
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            launch: crate::model::LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/repo".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            continuity: crate::model::TerminalContinuity::Live {
                host_session_id: crate::model::HostSessionId::new("live"),
                boot_id: crate::model::BootId::new("boot"),
                host_incarnation: crate::model::HostIncarnation::new("host"),
            },
        };
        let live = if native_chat {
            HostedSession::Chat(crate::chat::Session {
                id: terminal.id,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    recipe: terminal.launch.clone(),
                    session_id: Some(uuid::Uuid::new_v4().to_string()),
                    draft_model: None,
                },
                proof: terminal.continuity.live_proof(),
                terminal: Some(Box::new(terminal)),
                owned_codex_listener: None,
                native_continuity: Default::default(),
            })
        } else {
            HostedSession::Terminal(terminal)
        };
        let original = r.bind_agent(accepted.agent.id, None, live.clone()).unwrap();
        let console = if let HostedSession::Chat(session) = &live {
            let terminal = session.terminal.as_deref().cloned().unwrap();
            r.bind_agent_console(original.id, &live, terminal.clone())
                .unwrap();
            Some(Pane {
                kind: CardKind::Terminal(terminal),
                ..pane()
            })
        } else {
            None
        };
        let started = r
            .update_agent_run(
                accepted.run.id,
                accepted.run.revision,
                Update::Started {
                    provider_key: "initial-turn".into(),
                },
                2,
            )
            .unwrap();
        r.update_agent_run(
            started.id,
            started.revision,
            Update::Finished {
                state: State::Succeeded,
                result: Default::default(),
            },
            3,
        )
        .unwrap();
        let followup = r
            .submit_agent(
                &Origin::User,
                &Submit {
                    name: None,
                    destination: Destination::Existing(original.id),
                    prompt: "Continue working".into(),
                    idempotency_key: "followup".into(),
                },
                4,
            )
            .unwrap();
        let kind = match &live {
            HostedSession::Chat(session) => CardKind::Chat(session.clone()),
            HostedSession::Terminal(session) => CardKind::Terminal(session.clone()),
        };
        let p = Pane {
            id: CardId::from_uuid(original.id.as_uuid()),
            kind,
            ..pane()
        };
        let mut panes = vec![p.clone()];
        panes.extend(console.clone());
        seed(&mut r, a, panes);
        if let Some(console) = &console {
            let before = r.agent(original.id).unwrap();
            let transfer = edit(
                &mut r,
                a,
                Change::Transfer {
                    id: console.id,
                    destination: Scope::Channel(b),
                    before: None,
                },
            );
            assert!(r.apply(&transfer).unwrap().changed);
            assert_eq!(
                r.agent(original.id).unwrap(),
                before,
                "moving a separate proved console must preserve the canonical agent placement and execution"
            );
            assert_eq!(owner(&r.db, p.id).unwrap(), Some(Scope::Channel(a)));
            assert_eq!(owner(&r.db, console.id).unwrap(), Some(Scope::Channel(b)));
        }
        let transfer = edit(
            &mut r,
            a,
            Change::Transfer {
                id: p.id,
                destination: Scope::Channel(b),
                before: None,
            },
        );
        let before = r.model().unwrap();
        r.db.execute_batch("CREATE TEMP TRIGGER fail_agent_move BEFORE UPDATE OF record ON agents BEGIN SELECT RAISE(ABORT, 'fixture agent placement failure'); END;").unwrap();
        assert!(
            r.apply(&transfer)
                .unwrap_err()
                .contains("fixture agent placement failure")
        );
        assert_eq!(
            r.model().unwrap(),
            before,
            "agent failure must roll back target, source, operation and sequence"
        );
        r.db.execute_batch("DROP TRIGGER fail_agent_move;").unwrap();
        let moved = r.apply(&transfer).unwrap().effects.agents;
        assert_eq!(
            moved,
            vec![r.agent(original.id).unwrap()],
            "the edge carries the placement the transfer moved"
        );
        drop(r);
        let mut r = Registry::at(&dir.path().join("model.sqlite3")).unwrap();
        let model = r.model().unwrap();
        let agent = model
            .agents
            .iter()
            .find(|agent| agent.id == original.id)
            .unwrap();
        assert_eq!(agent.placement, Scope::Channel(b));
        assert_eq!(agent.session, Some(live));
        assert_eq!(
            agent.spec, original.spec,
            "move must not rewrite the accepted launch request"
        );
        assert_eq!(owner(&r.db, p.id).unwrap(), Some(Scope::Channel(b)));
        assert_eq!(
            read(&r.db, &Scope::Channel(b)).unwrap().panes,
            console
                .into_iter()
                .chain(std::iter::once(p.clone()))
                .collect::<Vec<_>>()
        );
        assert!(read(&r.db, &Scope::Channel(a)).unwrap().panes.is_empty());
        assert!(!r.apply(&transfer).unwrap().changed);
        r.validate_agent_dispatch(&followup).unwrap();
        assert!(r.claim_agent_dispatch(&followup, 5).unwrap());
        assert!(!r.claim_agent_dispatch(&followup, 6).unwrap());
        let back = edit(
            &mut r,
            b,
            Change::Transfer {
                id: p.id,
                destination: Scope::Channel(a),
                before: None,
            },
        );
        r.apply(&back).unwrap();
        r.validate_agent_dispatch(&followup).unwrap();
        let mut replaced = followup.clone();
        replaced.agent.session = None;
        assert!(
            r.validate_agent_dispatch(&replaced).is_err(),
            "only placement may differ from the accepted execution"
        );
        assert!(r.claim_agent_dispatch(&replaced, 7).is_err());
        let replay = r.submit_agent(&Origin::User, &request, 8).unwrap();
        assert!(!replay.created);
        assert_eq!(replay.run.id, accepted.run.id);
        assert_eq!(replay.agent.placement, Scope::Channel(a));
    }
}

#[test]
fn an_empty_channel_retires_only_as_the_incarnation_and_view_revision_seen() {
    use crate::workspace_model::ChannelIncarnation;
    let (mut registry, _directory, a, b) = setup();
    let model = registry.model().unwrap();
    let home = |channel| ChannelIncarnation {
        registry: model.identity,
        channel,
        creation_ordinal: model.channel(channel).unwrap().ordinal,
    };
    let retire = |home, expected_view_revision| ModelEdit::RetireEmptyChannel {
        home,
        expected_view_revision,
    };
    let refusal = |registry: &mut Registry, edit: &ModelEdit| registry.apply(edit).err();
    let elsewhere = ChannelIncarnation {
        registry: Uuid::new_v4(),
        ..home(a)
    };
    assert_eq!(
        refusal(&mut registry, &retire(elsewhere, 0)).as_deref(),
        Some("The channel belongs to another registry")
    );
    let reborn = ChannelIncarnation {
        creation_ordinal: home(a).creation_ordinal + 100,
        ..home(a)
    };
    assert_eq!(
        refusal(&mut registry, &retire(reborn, 0)).as_deref(),
        Some("The channel incarnation changed")
    );
    let missing = ChannelIncarnation {
        channel: ChannelId::new(),
        ..home(a)
    };
    assert_eq!(
        refusal(&mut registry, &retire(missing, 0)).as_deref(),
        Some("The channel no longer exists")
    );
    // A pane, or a publication since the window looked, keeps the channel.
    seed(&mut registry, b, vec![pane()]);
    let held = registry.view_revision(&Scope::Channel(b)).unwrap();
    assert!(!registry.apply(&retire(home(b), held)).unwrap().changed);
    let seen = registry.view_revision(&Scope::Channel(a)).unwrap();
    assert!(!registry.apply(&retire(home(a), seen + 1)).unwrap().changed);
    assert!(registry.model().unwrap().channel(a).is_some());
    // The empty view at the revision the window saw retires it alone.
    assert!(registry.apply(&retire(home(a), seen)).unwrap().changed);
    let after = registry.model().unwrap();
    assert!(after.channel(a).is_none());
    assert!(after.channel(b).is_some());
}

#[test]
fn authenticated_direct_adoption_publishes_only_on_a_committed_process_handoff() {
    use crate::agent_execution::HostedSession;
    let (mut registry, _directory, a, _) = setup();
    let original = live_source_pane();
    seed(&mut registry, a, vec![original.clone()]);
    let CardKind::Terminal(current) = &original.kind else {
        panic!()
    };
    let source = HostedSession::Terminal(current.clone());
    let mut next = current.clone();
    next.continuity = crate::model::TerminalContinuity::Live {
        host_session_id: crate::model::HostSessionId::new("live"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("successor"),
    };
    let successor = HostedSession::Terminal(next.clone());
    let agent = crate::model::AgentId::from_uuid(original.id.as_uuid());
    let before = read(&registry.db, &Scope::Channel(a)).unwrap();
    registry.db.execute_batch("CREATE TRIGGER reject_fixture_view BEFORE UPDATE ON panes BEGIN SELECT RAISE(ABORT,'fixture publication failure'); END;").unwrap();
    {
        let tx = registry
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert!(
            adopt_authenticated_agent_pane(&tx, agent, std::slice::from_ref(&source), &successor)
                .is_err()
        );
        // Drop rolls back the rejected descriptor write.
    }
    assert_eq!(read(&registry.db, &Scope::Channel(a)).unwrap(), before);
    registry
        .db
        .execute_batch("DROP TRIGGER reject_fixture_view;")
        .unwrap();
    {
        let tx = registry
            .db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        assert!(
            adopt_authenticated_agent_pane(&tx, agent, std::slice::from_ref(&source), &successor)
                .unwrap()
        );
        tx.commit().unwrap();
    }
    let after = read(&registry.db, &Scope::Channel(a)).unwrap();
    assert!(after.revision > before.revision);
    assert_eq!(
        after.panes[0],
        Pane {
            kind: CardKind::Terminal(next),
            ..original
        }
    );
}

#[test]
fn channel_and_project_cascades_release_only_their_own_panes() {
    let (mut registry, _directory, a, b) = setup();
    let channel_actor = live_source_pane();
    let other_actor = live_source_pane();
    let worktree_actor = live_source_pane();
    seed(&mut registry, a, vec![channel_actor.clone()]);
    seed(&mut registry, b, vec![other_actor.clone()]);
    let worktree = Scope::Worktree {
        repository: "/repo".into(),
        path: "/repo/tree".into(),
    };
    registry
        .apply(&ModelEdit::SeedView {
            scope: worktree.clone(),
            panes: vec![worktree_actor.clone()],
            closed: vec![],
        })
        .unwrap();
    registry.apply(&ModelEdit::DeleteChannel { id: a }).unwrap();
    assert!(owner(&registry.db, channel_actor.id).unwrap().is_none());
    assert_eq!(
        owner(&registry.db, other_actor.id).unwrap(),
        Some(Scope::Channel(b))
    );
    assert_eq!(
        owner(&registry.db, worktree_actor.id).unwrap(),
        Some(worktree)
    );
    registry
        .apply(&ModelEdit::CloseProject {
            repository: "/repo".into(),
        })
        .unwrap();
    assert!(all(&registry.db).unwrap().is_empty());
    for id in [channel_actor.id, other_actor.id, worktree_actor.id] {
        assert!(owner(&registry.db, id).unwrap().is_none());
    }
}

#[test]
fn publication_failures_roll_back_transfer_agent_index_and_ledger() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    let (mut registry, _directory, a, b) = setup();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: Some("fixture-worker".into()),
                destination: Destination::New(Spec {
                    provider: crate::agent::Provider::Codex,
                    account: None,
                    target: Target {
                        repository: "/repo".into(),
                        directory: "/repo".into(),
                        placement: Some(Scope::Channel(a)),
                    },
                    surface: Surface::Terminal,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Fixture only; never dispatched".into(),
                idempotency_key: "placement-transfer-rollback".into(),
            },
            1,
        )
        .unwrap();
    let mut original = live_source_pane();
    original.id = CardId::from_uuid(accepted.agent.id.as_uuid());
    let CardKind::Terminal(session) = &original.kind else {
        panic!()
    };
    registry
        .bind_agent(
            accepted.agent.id,
            None,
            HostedSession::Terminal(session.clone()),
        )
        .unwrap();
    seed(&mut registry, a, vec![original.clone()]);
    seed(&mut registry, b, vec![]);
    let source = Scope::Channel(a);
    let target = Scope::Channel(b);
    let source_before = read(&registry.db, &source).unwrap();
    let target_before = read(&registry.db, &target).unwrap();
    let model_before = registry.model().unwrap();
    let agent_before = registry.agent(accepted.agent.id).unwrap();
    let transfer = edit(
        &mut registry,
        a,
        Change::Transfer {
            id: original.id,
            destination: target.clone(),
            before: None,
        },
    );
    let ModelEdit::ChangeView { operation, .. } = &transfer else {
        panic!()
    };
    assert!(!operation_seen(&registry.db, *operation).unwrap());
    // TEMP keeps the published main schema unchanged. Both failures occur
    // after agent/index/ledger work. The target's distinct error also proves
    // the real source view was empty before its prepared target was written.
    let source_id: i64 = registry
        .db
        .query_row(
            "SELECT id FROM view_scopes WHERE channel=?1",
            [a.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    let target_id: i64 = registry
        .db
        .query_row(
            "SELECT id FROM view_scopes WHERE channel=?1",
            [b.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    for fail_source in [true, false] {
        let (scope_id, expected, failure) = if fail_source {
            (
                source_id,
                "fixture source publication failure",
                "SELECT RAISE(ABORT,'fixture source publication failure');".to_owned(),
            )
        } else {
            (
                target_id,
                "fixture target publication failure",
                format!(
                    "SELECT CASE WHEN EXISTS(SELECT 1 FROM main.panes WHERE scope={source_id})
                     THEN RAISE(ABORT,'fixture target preceded source')
                     ELSE RAISE(ABORT,'fixture target publication failure') END;"
                ),
            )
        };
        registry
            .db
            .execute_batch(&format!(
            "CREATE TEMP TRIGGER reject_fixture_publication BEFORE UPDATE OF revision ON main.view_scopes
                 WHEN NEW.id={scope_id} BEGIN {failure} END;",
        ))
            .unwrap();
        assert!(registry.apply(&transfer).unwrap_err().contains(expected));
        assert_eq!(read(&registry.db, &source).unwrap(), source_before);
        assert_eq!(read(&registry.db, &target).unwrap(), target_before);
        assert_eq!(registry.model().unwrap(), model_before);
        assert_eq!(registry.agent(accepted.agent.id).unwrap(), agent_before);
        assert_eq!(
            owner(&registry.db, original.id).unwrap(),
            Some(source.clone())
        );
        assert!(!operation_seen(&registry.db, *operation).unwrap());
        registry
            .db
            .execute_batch("DROP TRIGGER temp.reject_fixture_publication;")
            .unwrap();
    }
    registry.apply(&transfer).unwrap();
    assert!(operation_seen(&registry.db, *operation).unwrap());
    assert!(read(&registry.db, &source).unwrap().panes.is_empty());
    assert_eq!(
        read(&registry.db, &target).unwrap().panes,
        [original.clone()]
    );
    assert_eq!(
        owner(&registry.db, original.id).unwrap(),
        Some(target.clone())
    );
    assert_eq!(registry.agent(accepted.agent.id).unwrap().placement, target);
    let back = edit(
        &mut registry,
        b,
        Change::Transfer {
            id: original.id,
            destination: source.clone(),
            before: None,
        },
    );
    registry.apply(&back).unwrap();
    assert_eq!(
        read(&registry.db, &source).unwrap().panes,
        [original.clone()]
    );
    assert_eq!(
        owner(&registry.db, original.id).unwrap(),
        Some(source.clone())
    );
    assert_eq!(registry.agent(accepted.agent.id).unwrap().placement, source);
}

#[test]
fn terminal_retention_projection_tracks_view_changes_and_rolls_back_with_them() {
    use std::collections::BTreeSet;
    let (mut registry, directory, a, b) = setup();
    let original = live_source_pane();
    let terminal_id = |pane: &Pane| {
        let CardKind::Terminal(session) = &pane.kind else {
            panic!("terminal")
        };
        session.id
    };
    let old = terminal_id(&original);
    seed(&mut registry, a, vec![original.clone()]);
    registry.pin_window_terminals(&[old]).unwrap();
    let generation = registry.retention_pin_generation(old).unwrap().unwrap();
    registry.forget_retention_pin(old, &generation).unwrap();
    assert_eq!(
        registry.pinned_terminals(&BTreeSet::from([old])).unwrap(),
        BTreeSet::from([old]),
        "forgetting local membership must not erase an independently saved shared pane"
    );
    let mut replacement = original.clone();
    if let CardKind::Terminal(session) = &mut replacement.kind {
        session.id = crate::model::TerminalId::new();
    }
    let new = terminal_id(&replacement);
    let candidates = BTreeSet::from([old, new]);
    let update = edit(
        &mut registry,
        a,
        Change::Update {
            before: original.clone(),
            pane: replacement.clone(),
        },
    );
    let before = registry.model().unwrap();
    registry.db.execute_batch("CREATE TEMP TRIGGER reject_retention BEFORE UPDATE ON shared_terminal_retention_pins BEGIN SELECT RAISE(ABORT, 'retention projection failure'); END;").unwrap();
    assert!(
        registry
            .apply(&update)
            .unwrap_err()
            .contains("retention projection failure")
    );
    assert_eq!(registry.model().unwrap(), before);
    assert_eq!(
        registry.pinned_terminals(&candidates).unwrap(),
        BTreeSet::from([old])
    );
    registry
        .db
        .execute_batch("DROP TRIGGER reject_retention;")
        .unwrap();
    assert!(registry.apply(&update).unwrap().changed);
    assert_eq!(
        registry.pinned_terminals(&candidates).unwrap(),
        BTreeSet::from([new])
    );
    let browser = Pane {
        kind: pane().kind,
        ..replacement.clone()
    };
    let change = edit(
        &mut registry,
        a,
        Change::Update {
            before: replacement.clone(),
            pane: browser.clone(),
        },
    );
    registry.apply(&change).unwrap();
    assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
    let change = edit(
        &mut registry,
        a,
        Change::Update {
            before: browser,
            pane: replacement.clone(),
        },
    );
    registry.apply(&change).unwrap();
    let CardKind::Terminal(terminal) = replacement.kind.clone() else {
        unreachable!()
    };
    let mut chat = replacement.clone();
    chat.kind = CardKind::Chat(crate::chat::Session {
        id: terminal.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: terminal.launch.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: terminal.continuity.live_proof(),
        terminal: Some(Box::new(terminal)),
        owned_codex_listener: None,
        native_continuity: Default::default(),
    });
    let change = edit(
        &mut registry,
        a,
        Change::Update {
            before: replacement,
            pane: chat.clone(),
        },
    );
    registry.apply(&change).unwrap();
    assert_eq!(
        registry.pinned_terminals(&candidates).unwrap(),
        BTreeSet::from([new])
    );
    let mut no_terminal = chat.clone();
    if let CardKind::Chat(session) = &mut no_terminal.kind {
        session.terminal = None;
    }
    let change = edit(
        &mut registry,
        a,
        Change::Update {
            before: chat.clone(),
            pane: no_terminal.clone(),
        },
    );
    registry.apply(&change).unwrap();
    assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
    let change = edit(
        &mut registry,
        a,
        Change::Update {
            before: no_terminal,
            pane: chat.clone(),
        },
    );
    registry.apply(&change).unwrap();
    let replacement = chat;
    let transfer = edit(
        &mut registry,
        a,
        Change::Transfer {
            id: replacement.id,
            destination: Scope::Channel(b),
            before: None,
        },
    );
    let before_transfer = registry.model().unwrap();
    registry.db.execute_batch("CREATE TEMP TRIGGER reject_retention_transfer BEFORE INSERT ON shared_terminal_retention_pins BEGIN SELECT RAISE(ABORT, 'retention transfer failure'); END;").unwrap();
    assert!(
        registry
            .apply(&transfer)
            .unwrap_err()
            .contains("retention transfer failure")
    );
    assert_eq!(
        registry.model().unwrap(),
        before_transfer,
        "source-first Transfer and its failed target pins must roll back together"
    );
    assert_eq!(
        registry.pinned_terminals(&candidates).unwrap(),
        BTreeSet::from([new])
    );
    registry
        .db
        .execute_batch("DROP TRIGGER reject_retention_transfer;")
        .unwrap();
    registry.apply(&transfer).unwrap();
    assert!(
        read(&registry.db, &Scope::Channel(a))
            .unwrap()
            .panes
            .is_empty()
    );
    assert_eq!(
        read(&registry.db, &Scope::Channel(b)).unwrap().panes,
        vec![replacement.clone()]
    );
    assert_eq!(
        registry.pinned_terminals(&candidates).unwrap(),
        BTreeSet::from([new])
    );
    drop(registry);
    let mut registry = Registry::at(&directory.path().join("model.sqlite3")).unwrap();
    assert_eq!(
        registry.pinned_terminals(&candidates).unwrap(),
        BTreeSet::from([new])
    );
    let removal = edit(&mut registry, b, Change::Remove { id: replacement.id });
    registry.apply(&removal).unwrap();
    assert!(registry.pinned_terminals(&candidates).unwrap().is_empty());
}

#[test]
fn authenticated_terminal_adoption_updates_retention_in_the_same_transaction() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };
    use std::collections::BTreeSet;
    let (mut registry, directory, a, _) = setup();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: crate::agent::Provider::Claude,
                    account: None,
                    target: Target {
                        repository: "/repo".into(),
                        directory: "/repo".into(),
                        placement: Some(Scope::Channel(a)),
                    },
                    surface: Surface::Terminal,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Work".into(),
                idempotency_key: "retention-index-adoption".into(),
            },
            1,
        )
        .unwrap();
    let mut pane = live_source_pane();
    pane.id = CardId::from_uuid(accepted.agent.id.as_uuid());
    let CardKind::Terminal(terminal) = &pane.kind else {
        panic!("terminal")
    };
    let id = terminal.id;
    let source = HostedSession::Terminal(terminal.clone());
    registry
        .bind_agent(accepted.agent.id, None, source.clone())
        .unwrap();
    seed(&mut registry, a, vec![pane]);
    let mut successor = source.clone();
    if let HostedSession::Terminal(terminal) = &mut successor {
        terminal.continuity = crate::model::TerminalContinuity::Live {
            host_session_id: crate::model::HostSessionId::new("live"),
            boot_id: crate::model::BootId::new("boot"),
            host_incarnation: crate::model::HostIncarnation::new("retention-successor"),
        };
    }
    let before = registry.model().unwrap();
    registry.db.execute_batch("CREATE TEMP TRIGGER reject_adoption_retention BEFORE INSERT ON shared_terminal_retention_pins BEGIN SELECT RAISE(ABORT, 'adoption retention failure'); END;").unwrap();
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
            .unwrap_err()
            .contains("adoption retention failure")
    );
    assert_eq!(
        registry.model().unwrap(),
        before,
        "Agent source, view, Work and sequence must all roll back"
    );
    assert_eq!(
        registry.pinned_terminals(&BTreeSet::from([id])).unwrap(),
        BTreeSet::from([id])
    );
    registry
        .db
        .execute_batch("DROP TRIGGER reject_adoption_retention;")
        .unwrap();
    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&source), &successor)
            .unwrap()
    );
    assert_eq!(
        registry.agent(accepted.agent.id).unwrap().session,
        Some(successor.clone())
    );
    assert!(
        matches!(&read(&registry.db, &Scope::Channel(a)).unwrap().panes[0].kind,
        CardKind::Terminal(terminal) if HostedSession::Terminal(terminal.clone()) == successor)
    );
    assert_eq!(
        registry.pinned_terminals(&BTreeSet::from([id])).unwrap(),
        BTreeSet::from([id])
    );
    drop(registry);
    assert_eq!(
        Registry::at(&directory.path().join("model.sqlite3"))
            .unwrap()
            .pinned_terminals(&BTreeSet::from([id]))
            .unwrap(),
        BTreeSet::from([id])
    );
}

#[test]
fn adopt_authenticated_terminal_pane_accepts_metadata_and_preserves_learned_observations() {
    use crate::agent_execution::{
        Destination, HostedSession, Origin, Spec, Submit, Surface, Target,
    };

    let (mut registry, _directory, a, _) = setup();
    let accepted = registry
        .submit_agent(
            &Origin::User,
            &Submit {
                name: None,
                destination: Destination::New(Spec {
                    provider: crate::agent::Provider::Claude,
                    account: None,
                    target: Target {
                        repository: "/repo".into(),
                        directory: "/repo".into(),
                        placement: Some(Scope::Channel(a)),
                    },
                    surface: Surface::Terminal,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                }),
                prompt: "Work".into(),
                idempotency_key: "terminal-pane-observations".into(),
            },
            1,
        )
        .unwrap();
    let mut pane = live_source_pane();
    pane.id = CardId::from_uuid(accepted.agent.id.as_uuid());
    let CardKind::Terminal(mut saved_terminal) = pane.kind.clone() else {
        panic!("terminal");
    };
    saved_terminal.launch.program = "/usr/local/bin/claude".into();
    saved_terminal.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("live"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("prev"),
    };
    saved_terminal.resume_hint = Some("claude --resume saved-thread".into());
    saved_terminal.transcript_path = Some("/tmp/saved-pane.log".into());
    pane.kind = CardKind::Terminal(saved_terminal.clone());

    let mut holder_source = saved_terminal.clone();
    holder_source.resume_hint = None;
    holder_source.transcript_path = None;
    let retained = HostedSession::Terminal(holder_source.clone());

    registry
        .bind_agent(
            accepted.agent.id,
            None,
            HostedSession::Terminal(holder_source.clone()),
        )
        .unwrap();
    seed(&mut registry, a, vec![pane]);

    let mut successor = holder_source;
    successor.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("live"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("next"),
    };
    successor.resume_hint =
        crate::model::agent_recovery::observed_hint_from_launch(&successor.launch);
    let successor_session = HostedSession::Terminal(successor.clone());

    assert!(
        registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&retained), &successor_session)
            .unwrap()
    );
    let updated = &read(&registry.db, &Scope::Channel(a)).unwrap().panes[0].kind;
    let CardKind::Terminal(updated) = updated else {
        panic!("expected terminal pane");
    };
    assert_eq!(updated.continuity, successor.continuity);
    assert_eq!(
        updated.resume_hint.as_deref(),
        Some("claude --resume saved-thread")
    );
    assert_eq!(
        updated.transcript_path.as_deref(),
        Some(std::path::Path::new("/tmp/saved-pane.log"))
    );
    // Repeated adoption with the same successor is a no-op.
    assert!(
        !registry
            .adopt_authenticated_agent_session(std::slice::from_ref(&retained), &successor_session)
            .unwrap()
    );

    // Replacing a closed console with a fresh process must NOT carry stale
    // resume_hint or transcript_path onto the replacement pane, even when the
    // launch recipe is unchanged.
    let mut replacement = successor.clone();
    replacement.continuity = crate::model::TerminalContinuity::DetachedSameBoot {
        host_session_id: crate::model::HostSessionId::new("live"),
        boot_id: crate::model::BootId::new("boot"),
        host_incarnation: crate::model::HostIncarnation::new("replaced-console"),
    };
    replacement.resume_hint = None;
    replacement.transcript_path = None;
    let replacement_session = HostedSession::Terminal(replacement.clone());
    assert!(
        adopt_authenticated_agent_pane_with_console(
            &registry.db,
            accepted.agent.id,
            std::slice::from_ref(&successor_session),
            &replacement_session,
            Some(&successor),
        )
        .unwrap()
    );
    let replaced = &read(&registry.db, &Scope::Channel(a)).unwrap().panes[0].kind;
    let CardKind::Terminal(replaced) = replaced else {
        panic!("expected terminal pane");
    };
    assert_eq!(replaced.continuity, replacement.continuity);
    assert_eq!(replaced.resume_hint, None);
    assert_eq!(replaced.transcript_path, None);
}

/// A pane switched between chat and terminal goes on with its conversation,
/// so the channel keeps the name that conversation gave it. A chat that
/// joins a plain shell, or stands left of a terminal's agent, names the
/// channel afresh; one right of that agent does not.
#[test]
fn a_pane_switched_between_chat_and_terminal_keeps_its_channels_name() {
    use crate::model::ChannelTitleSource::{Prompt, Provider};
    let (mut registry, _directory, _, _) = setup();
    let channel = ChannelId::new();
    registry
        .apply(&ModelEdit::CreateChannel {
            id: channel,
            repository: "/repo".into(),
            title: "Accepted task".into(),
            title_source: Prompt,
            checkout: None,
        })
        .unwrap();
    let chat = live_chat_pane(Some("first-thread"));
    let mut terminal = live_source_pane();
    terminal.id = chat.id;
    terminal.scope.clone_from(&chat.scope);
    let view = |revision: u64, panes: Vec<Pane>| View {
        revision,
        panes,
        ..View::empty(channel)
    };
    seed(&mut registry, channel, vec![chat.clone()]);
    registry
        .apply(&ModelEdit::SuggestChannelTitle {
            id: channel,
            title: "Fix the parser".into(),
            source: Provider,
        })
        .unwrap();
    let title = |registry: &Registry| {
        let model = registry.model().unwrap();
        model.channel(channel).unwrap().title.clone()
    };
    let mut switch = |from: Vec<Pane>, to: Vec<Pane>| {
        let transaction = registry.db.transaction().unwrap();
        transaction
            .execute(
                "UPDATE channels SET title = 'Fix the parser', title_source = ?2 WHERE id = ?1",
                rusqlite::params![channel.to_string(), Provider as i64],
            )
            .unwrap();
        write_from(
            &transaction,
            &view(1, from),
            &view(1, to),
            &mut Recorder::default(),
        )
        .unwrap();
        transaction.commit().unwrap();
        title(&registry)
    };
    assert_eq!(
        switch(vec![chat.clone()], vec![terminal.clone()]),
        "Fix the parser"
    );
    assert_eq!(
        switch(vec![terminal.clone()], vec![chat.clone()]),
        "Fix the parser"
    );
    assert_eq!(
        switch(vec![chat.clone()], vec![terminal.clone()]),
        "Fix the parser"
    );
    // Wherever the pane stands among the channel's terminals.
    let shell = live_source_pane();
    assert_eq!(
        switch(
            vec![shell.clone(), chat.clone()],
            vec![shell.clone(), terminal.clone()]
        ),
        "Fix the parser"
    );
    assert_eq!(
        switch(vec![shell.clone(), terminal.clone()], vec![shell, chat]),
        "Fix the parser"
    );
    let joining = live_chat_pane(Some("other-thread"));
    let mut agent = live_source_pane();
    let CardKind::Terminal(session) = &mut agent.kind else {
        unreachable!()
    };
    session.resume_hint = Some("{}".into());
    assert_eq!(
        switch(vec![agent.clone()], vec![agent.clone(), joining.clone()]),
        "Fix the parser"
    );
    assert_eq!(
        switch(vec![agent.clone()], vec![joining.clone(), agent]),
        ""
    );
    let mut console = live_source_pane();
    let CardKind::Terminal(session) = &mut console.kind else {
        unreachable!()
    };
    session.launch.program = "cagents".into();
    session.launch.arguments = vec![
        "agent".into(),
        "console".into(),
        crate::model::AgentId::new().to_string(),
    ];
    session.continuity = crate::model::TerminalContinuity::RelaunchAvailable {
        recipe: session.launch.clone(),
        last_exit: None,
    };
    assert_eq!(
        switch(
            vec![console.clone()],
            vec![console.clone(), joining.clone()]
        ),
        "Fix the parser"
    );
    assert_eq!(
        switch(vec![console.clone()], vec![joining.clone(), console]),
        ""
    );
    assert_eq!(switch(vec![terminal.clone()], vec![terminal, joining]), "");
}
