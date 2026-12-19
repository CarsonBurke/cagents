use super::*;
use crate::lsp::{LocationKind, LspRange, LspSeverity};

fn diagnostic(message: &str) -> LspDiagnostic {
    LspDiagnostic::new(
        LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 3)),
        LspSeverity::Error,
        message.into(),
        None,
        None,
    )
}

fn standing_diagnostics() -> AttachmentState {
    let mut state = AttachmentState::default();
    assert!(state.accept_diagnostics(vec![diagnostic("standing")], 4, Some(4)));
    state
}

#[tokio::test]
async fn a_reopened_buffer_accepts_only_the_current_documents_reply() {
    use crate::settings::{LanguageServerLanguage, LanguageServerSettings};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut manager = LspManager::new(vec![LanguageServerSettings {
        id: "fixture".into(),
        languages: vec![LanguageServerLanguage {
            language_id: "rust".into(),
            extensions: vec!["rs".into()],
        }],
        command: vec![root.join("absent-server").to_str().unwrap().into()],
        root_markers: Vec::new(),
        initialization_options: None,
    }]);
    let events = manager.events();
    let mut attachment = AttachmentState::default();
    let path = root.join("main.rs");
    let text = LspChangeText::from("fn main() {}\n");
    let open = |id| OpenDocument {
        id,
        path: &path,
        worktree: root,
        language: LspLanguage {
            server_id: "fixture".into(),
            language_id: "rust".into(),
        },
        version: 1,
        text: &text,
    };
    let old = LspDocumentId(17);
    let current = LspDocumentId(18);
    assert_eq!(
        attachment.open_document(&mut manager, open(old)),
        LspStatus::Starting
    );
    assert_eq!(manager.document_version(old), Some(1));
    let discovery = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(discovery, LspEvent::RootDiscovered { doc, .. } if doc == old));
    assert_eq!(attachment.close_document(&mut manager), Some(old));
    assert_eq!(manager.document_version(old), None);
    assert!(route_event(&mut manager, discovery).is_none());
    assert_eq!(
        attachment.open_document(&mut manager, open(current)),
        LspStatus::Starting
    );

    let at = LspPosition::new(0, 2);
    let request = LspRequestId(4);
    attachment.completion_requested(request, at);
    let reply = |doc| LspEvent::Completion {
        request,
        doc,
        items: Vec::new(),
    };
    assert!(
        attachment
            .apply_event(&manager, reply(old), || Some(at))
            .is_none()
    );
    assert_eq!(attachment.completion_request(), Some((request, at)));
    assert!(matches!(
        attachment.apply_event(&manager, reply(current), || Some(at)),
        Some(DocumentUpdate::Completions(items)) if items.is_empty()
    ));
    assert_eq!(attachment.close_document(&mut manager), Some(current));
}

/// The two versions are equal only when both are known. An application
/// that kept a count of its own would satisfy this predicate while the
/// manager had silently moved on - a restart, a crash-respawn, or a second
/// buffer opening the same file all bump the manager's version without any
/// edit having been made.
#[test]
fn diagnostics_are_current_only_when_both_versions_are_known_and_equal() {
    assert!(diagnostics_are_current(Some(4), Some(4)));
    assert!(!diagnostics_are_current(Some(4), Some(5)));
    assert!(!diagnostics_are_current(Some(5), Some(4)));
    // No document: nothing published for it can still describe it.
    assert!(!diagnostics_are_current(Some(4), None));
    // Nothing published: there is no list to jump into.
    assert!(!diagnostics_are_current(None, Some(4)));
    assert!(!diagnostics_are_current(None, None));
}

#[test]
fn stale_diagnostics_do_not_replace_the_standing_set() {
    let mut state = standing_diagnostics();
    for version in [Some(5), Some(3), None] {
        assert!(!state.accept_diagnostics(vec![diagnostic("late")], 4, version));
        assert_eq!(state.results.diagnostics[0].message, "standing");
        assert_eq!(state.diagnostics_version, Some(4));
    }
    assert!(state.diagnostics_are_current(Some(4)));
    assert!(!state.diagnostics_are_current(Some(5)));
    assert!(!state.diagnostics_are_current(None));
}

#[test]
fn exact_edits_shift_and_redate_current_diagnostics_and_retire_answers() {
    let mut state = standing_diagnostics();
    let at = LspPosition::new(0, 0);
    state.completion_requested(LspRequestId(1), at);
    state.hover_requested(LspRequestId(2), at);
    state.navigation_requested(LspRequestId(3));
    state.results.locations = Some((LocationKind::References, Vec::new()));
    let retired = state.document_changed(
        Some(4),
        Some(5),
        &[LspTextEdit {
            range: LspRange::new(at, at),
            new_text: "\n".into(),
        }],
    );
    assert_eq!(retired, Some(LspRequestId(1)));
    assert_eq!(
        state.results.diagnostics[0].range.start,
        LspPosition::new(2, 0)
    );
    assert_eq!(state.diagnostics_version, Some(5));
    assert!(state.completion_request.is_none());
    assert!(state.hover_request.is_none());
    assert!(state.navigation_request.is_none());
    assert!(state.results.locations.is_none());
}

#[test]
fn inexact_edits_and_stale_standing_coordinates_clear_diagnostics() {
    let at = LspPosition::new(0, 0);
    let exact = vec![LspTextEdit {
        range: LspRange::new(at, at),
        new_text: "\n".into(),
    }];
    for (previous, edits) in [(Some(4), vec![]), (Some(5), exact.clone()), (None, exact)] {
        let mut state = standing_diagnostics();
        state.document_changed(previous, Some(6), &edits);
        assert!(state.results.diagnostics.is_empty());
        assert_eq!(state.diagnostics_version, None);
    }
}

#[test]
fn changed_intent_retires_a_request_even_when_the_caret_returns() {
    let mut state = standing_diagnostics();
    let at = LspPosition::new(0, 0);
    state.completion_requested(LspRequestId(1), at);
    state.results.locations = Some((LocationKind::References, Vec::new()));
    assert_eq!(state.reconcile_completion_intent(0), None);
    assert_eq!(state.completion_request, Some((LspRequestId(1), at)));
    assert_eq!(state.reconcile_completion_intent(1), Some(LspRequestId(1)));
    assert_eq!(state.reconcile_completion_intent(2), None);
    assert!(!state.accept_completion(LspRequestId(1), Some(at)));
    assert!(state.results.locations.is_some());
    assert_eq!(state.results.diagnostics[0].message, "standing");
    assert_eq!(state.diagnostics_version, Some(4));
}

#[test]
fn completion_requires_the_pending_identity_and_caret() {
    let mut state = AttachmentState::default();
    let at = LspPosition::new(1, 2);
    let pending = (LspRequestId(7), at);
    state.completion_requested(pending.0, pending.1);
    assert!(!state.accept_completion(LspRequestId(6), Some(at)));
    assert!(!state.accept_completion(pending.0, Some(LspPosition::new(1, 3))));
    assert!(!state.accept_completion(pending.0, None));
    assert_eq!(state.completion_request, Some(pending));
    assert!(state.accept_completion(pending.0, Some(at)));
    assert!(state.completion_request.is_none());
    assert!(!state.accept_completion(pending.0, Some(at)));
}

#[test]
fn hover_and_navigation_require_their_own_response_identities() {
    let mut state = AttachmentState::default();
    let at = LspPosition::new(1, 2);
    state.hover_requested(LspRequestId(1), at);
    state.navigation_requested(LspRequestId(2));
    assert_eq!(state.hover_position(LspRequestId(2)), None);
    assert_eq!(state.hover_position(LspRequestId(1)), Some(at));
    assert_eq!(state.hover_request, Some((LspRequestId(1), at)));
    assert!(!state.accept_navigation(LspRequestId(1)));
    assert_eq!(state.navigation_request, Some(LspRequestId(2)));
    assert!(state.accept_navigation(LspRequestId(2)));
    assert!(!state.accept_navigation(LspRequestId(2)));
}

#[test]
fn runtime_hover_desync_and_completion_share_one_guarded_contract() {
    let card = CardId::new();
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "lib.rs", "fn main() {}\n");
    runtime.set_lsp_document(Some(LspDocumentId(1)));
    let caret = runtime.cursor_position().expect("open buffer caret");
    let other = LspPosition::new(0, 5);

    // Caret-triggered hover rejects a moved position and consumes the request.
    let mut state = standing_diagnostics();
    state.hover_requested(LspRequestId(10), other);
    assert!(!state.apply_hover_for_runtime(LspRequestId(10), Some("docs"), true, &mut runtime));
    assert!(state.hover_request.is_none());

    // Pointer-triggered hover accepts a non-caret position while editable.
    state.hover_requested(LspRequestId(11), other);
    assert!(state.apply_hover_for_runtime(LspRequestId(11), Some("docs"), false, &mut runtime));
    assert!(state.hover_request.is_none());

    // Caret-triggered hover accepts when caret matches.
    state.hover_requested(LspRequestId(12), caret);
    assert!(state.apply_hover_for_runtime(LspRequestId(12), Some("fn main"), true, &mut runtime));

    // Desync with `clear_diagnostics = false` drops answers/requests while keeping standing diagnostics.
    state.navigation_requested(LspRequestId(13));
    state.completion_requested(LspRequestId(14), caret);
    state.apply_desync_for_runtime(false, &mut runtime);
    assert_eq!(state.results.diagnostics.len(), 1);
    assert_eq!(state.diagnostics_version, Some(4));
    assert!(state.results.locations.is_none());
    assert!(state.results.completions.is_empty());
    assert!(state.navigation_request.is_none());
    assert!(state.completion_request.is_none());

    // Desync with `clear_diagnostics = true` clears diagnostics as well.
    state.apply_desync_for_runtime(true, &mut runtime);
    assert!(state.results.diagnostics.is_empty());
    assert_eq!(state.diagnostics_version, None);

    // Completion list publication + verifiable application.
    let item = LspCompletionItem {
        label: "println!".into(),
        kind: None,
        detail: None,
        documentation: None,
        sort_text: None,
        filter_text: None,
        preselect: false,
        deprecated: false,
        edit: crate::lsp::LspCompletionEdit {
            range: LspRange::new(caret, caret),
            replace_range: None,
            new_text: "println!()".into(),
            snippet: None,
        },
        additional_edits: Vec::new(),
    };
    state.apply_completions_for_runtime(card, vec![item], true, &mut runtime);
    assert_eq!(state.results.completions.len(), 1);
    let target = state.results.completions[0].clone();
    assert_eq!(
        state.apply_completion_for_runtime(card, 1, &target, true, &mut runtime),
        CompletionApplyOutcome::Missing
    );
    assert_eq!(
        state.apply_completion_for_runtime(card, 0, &target, true, &mut runtime),
        CompletionApplyOutcome::Applied
    );
    assert!(state.results.completions.is_empty());
}

#[test]
fn apply_runtime_event_unifies_progress_failures_locations_and_desync() {
    use crate::lsp::{LspError, LspProgress};
    use std::path::PathBuf;

    let card = CardId::new();
    let doc = LspDocumentId(7);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "lib.rs", "fn main() {}\n");
    runtime.set_lsp_document(Some(doc));
    let mut manager = LspManager::new(Default::default());
    let mut state = standing_diagnostics();
    state.document = Some(doc);
    let policy = RuntimeEventPolicy {
        inline_completion_popup: true,
        hover_requires_caret_match: false,
        clear_diagnostics_on_desync: false,
    };

    // Unmatched document is ignored cleanly.
    assert_eq!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::RequestFailed {
                doc: LspDocumentId(99),
                request: LspRequestId(1),
                error: LspError::NoServer,
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Ignored
    );

    // Cancelled requests are suppressed, while real failures surface.
    assert_eq!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::RequestFailed {
                doc,
                request: LspRequestId(2),
                error: LspError::Cancelled,
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Ignored
    );
    assert!(matches!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::RequestFailed {
                doc,
                request: LspRequestId(3),
                error: LspError::NoServer,
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::RequestFailed(LspError::NoServer)
    ));

    // Progress formats title + percentage and clears on done.
    let delivery = crate::lsp::LspDelivery::active_for_test();
    assert_eq!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::Progress {
                doc,
                progress: LspProgress {
                    token: "tok".into(),
                    title: Some("Indexing".into()),
                    message: None,
                    percentage: Some(42),
                    done: false,
                },
                delivery: delivery.clone(),
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Progress(Some("Indexing (42%)".into()))
    );
    assert_eq!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::Progress {
                doc,
                progress: LspProgress {
                    token: "tok".into(),
                    title: Some("Indexing".into()),
                    message: None,
                    percentage: Some(100),
                    done: true,
                },
                delivery,
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Progress(None)
    );

    // Definition locations trigger navigation only for the active request.
    let loc = LspLocation {
        target: crate::lsp::LspTarget::Workspace {
            path: PathBuf::from("/tmp/lib.rs"),
        },
        range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
        coordinates: crate::lsp::LspCoordinates::Utf16,
    };
    state.navigation_requested(LspRequestId(4));
    assert_eq!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::Locations {
                doc,
                request: LspRequestId(4),
                kind: LocationKind::Definition,
                items: vec![loc.clone()],
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Locations {
            kind: LocationKind::Definition,
            definition_jump: Some(vec![loc]),
        }
    );

    // Desync with `clear_diagnostics_on_desync = false` drops standing answers while keeping diagnostics.
    assert!(matches!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::DocumentDesynced {
                doc,
                version: 1,
                error: LspError::InconsistentEdits,
            },
            policy,
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Desynced(LspError::InconsistentEdits)
    ));
    assert_eq!(state.results.diagnostics.len(), 1);
    assert!(state.results.locations.is_none());

    // Desync with `clear_diagnostics_on_desync = true` clears standing diagnostics too.
    assert!(matches!(
        state.apply_runtime_event(
            card,
            &mut manager,
            LspEvent::DocumentDesynced {
                doc,
                version: 2,
                error: LspError::InconsistentEdits,
            },
            RuntimeEventPolicy {
                clear_diagnostics_on_desync: true,
                ..policy
            },
            Some(&mut runtime),
        ),
        RuntimeEventOutcome::Desynced(LspError::InconsistentEdits)
    ));
    assert!(state.results.diagnostics.is_empty());
}

#[tokio::test]
async fn runtime_document_lifecycle_and_scalar_position_share_one_contract() {
    use crate::settings::{LanguageServerLanguage, LanguageServerSettings};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lib.rs");
    let card = CardId::new();
    let doc = LspDocumentId(41);
    let (mut runtime, _) = RepositoryRuntime::open_fixture(card, "lib.rs", "fn main() {}\n");
    let mut manager = LspManager::new(vec![LanguageServerSettings {
        id: "fixture".into(),
        languages: vec![LanguageServerLanguage {
            language_id: "rust".into(),
            extensions: vec!["rs".into()],
        }],
        command: vec![dir.path().join("absent-server").to_str().unwrap().into()],
        root_markers: Vec::new(),
        initialization_options: None,
    }]);
    let mut state = AttachmentState::default();

    let text = LspChangeText::from("fn main() {}\n");
    let _ = state.open_runtime_document(
        &mut manager,
        OpenDocument {
            id: doc,
            path: &path,
            worktree: dir.path(),
            language: LspLanguage {
                server_id: "fixture".into(),
                language_id: "rust".into(),
            },
            version: 1,
            text: &text,
        },
        Some(&mut runtime),
    );
    assert_eq!(state.document, Some(doc));
    assert_eq!(runtime.lsp_document(), Some(doc));
    assert!(state.accept_diagnostics(vec![diagnostic("err")], 1, manager.document_version(doc)));
    assert!(state.diagnostics_are_current_in(&manager));

    // Closing retires the manager document, drops standing state, and detaches runtime.
    assert_eq!(
        state.close_runtime_document(&mut manager, Some(&mut runtime)),
        Some(doc)
    );
    assert_eq!(state.document, None);
    assert_eq!(runtime.lsp_document(), None);
    assert!(state.results.diagnostics.is_empty());
    assert!(!state.diagnostics_are_current_in(&manager));

    // UTF-16 -> scalar position conversion handles surrogate pairs and rejects out-of-range offsets.
    let emoji = LspChangeText::from("a😀b\r\nsecond");
    assert_eq!(
        scalar_position_in_text(&emoji, LspPosition::new(0, 3)),
        Ok(LspPosition::new(0, 2))
    );
    assert!(scalar_position_in_text(&emoji, LspPosition::new(0, 2)).is_err());
    assert!(scalar_position_in_text(&emoji, LspPosition::new(0, 10)).is_err());
    assert!(scalar_position_in_text(&emoji, LspPosition::new(9, 0)).is_err());
    assert_eq!(
        scalar_position_in_text(&emoji, LspPosition::new(1, 6)),
        Ok(LspPosition::new(1, 6))
    );
}

#[test]
fn find_key_action_routes_f3_shift_f3_and_uncaptured_escape() {
    use crate::repository_widget::RepositoryAction;
    use cosmic::iced::keyboard::{self, Event, Key, Location, Modifiers, key::Named};

    let card = CardId::new();
    let press = |named: Named, modifiers: Modifiers| Event::KeyPressed {
        key: Key::Named(named),
        modified_key: Key::Named(named),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };

    assert!(matches!(
        find_next_key_action(card, &press(Named::F3, Modifiers::empty())),
        Some(RepositoryAction::FindNext { card: c }) if c == card
    ));
    assert!(matches!(
        find_next_key_action(card, &press(Named::F3, Modifiers::SHIFT)),
        Some(RepositoryAction::FindPrevious { card: c }) if c == card
    ));
    assert!(find_next_key_action(card, &press(Named::F3, Modifiers::CTRL)).is_none());
    assert!(matches!(
        find_key_action(card, &press(Named::Escape, Modifiers::empty()), false),
        Some(RepositoryAction::CloseFind { card: c }) if c == card
    ));
    assert!(find_key_action(card, &press(Named::Escape, Modifiers::empty()), true).is_none());
}
