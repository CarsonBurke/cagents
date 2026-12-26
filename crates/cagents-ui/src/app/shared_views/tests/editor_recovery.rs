use super::*;

#[derive(Clone, Copy, Debug)]
enum FileState {
    Clean,
    Recovery,
    Durability,
}

fn open_editor(card: CardId, state: FileState) -> RepositoryRuntime {
    match state {
        FileState::Clean => RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n").0,
        FileState::Recovery => {
            let (mut runtime, identity) =
                RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n");
            let authority = crate::recovery_authority::RecoverySlot::reserve()
                .unwrap()
                .retain("pending editor cleanup".into(), || Ok(()));
            drop(runtime.update(RepositoryAction::RetainedSaveFinished {
                identity,
                ticket: 0,
                revision: 0,
                saved_text: "saved\n".into(),
                result: Err(crate::editor::retained_save::RetainedSaveError::Recovery {
                    message: "pending editor cleanup".into(),
                    authority,
                }),
            }));
            assert!(runtime.has_editor_recovery());
            runtime
        }
        FileState::Durability => {
            let mut runtime = RepositoryRuntime::post_persist_warning_fixture(card);
            // Reset the edited buffer to its saved text. This does not
            // confirm the directory sync that kept the durability warning.
            drop(runtime.update(RepositoryAction::DiscardEdits { card }));
            assert!(runtime.has_durability_warning());
            runtime
        }
    }
}

fn fixture_with_editor(state: FileState) -> (Cagents, View, Pane) {
    let (mut app, channel, _, mut pane) = fixture();
    let runtime = open_editor(pane.id, state);
    assert!(!runtime.is_dirty(), "{state:?}");
    assert!(!runtime.is_saving(), "{state:?}");
    pane.kind = CardKind::Repository(runtime.descriptor.clone());
    let mut view = View::empty(channel);
    view.panes.push(pane.clone());
    drop(app.project_shared_view(&view, &HashSet::from([pane.id])));
    app.cards
        .insert(pane.id, CardRuntime::Repository(Box::new(runtime)));
    (app, view, pane)
}

fn editor(app: &Cagents, card: CardId) -> &RepositoryRuntime {
    let Some(CardRuntime::Repository(runtime)) = app.cards.get(&card) else {
        panic!("the repository runtime must stay attached");
    };
    runtime
}

#[test]
fn peer_removal_keeps_clean_editors_that_still_hold_recovery() {
    for state in [FileState::Clean, FileState::Recovery, FileState::Durability] {
        let (mut app, mut view, pane) = fixture_with_editor(state);
        let editor_before = editor(&app, pane.id);
        let identity = std::ptr::from_ref(editor_before);
        let text = editor_before.editor_text();

        view.panes.clear();
        view.retired.push(pane.id);
        drop(app.project_shared_view(&view, &HashSet::new()));

        if matches!(state, FileState::Clean) {
            assert!(!app.card_state(pane.id).unwrap().existence.is_open());
            assert!(!app.local_view_cards(&view.scope).contains(&pane.id));
        } else {
            assert!(app.shared_views.retained.contains(&pane.id), "{state:?}");
            assert!(app.local_view_cards(&view.scope).contains(&pane.id));
            assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
            let retained = editor(&app, pane.id);
            assert!(std::ptr::eq(identity, retained));
            assert_eq!(retained.editor_text(), text);
            assert_eq!(
                retained.has_editor_recovery(),
                matches!(state, FileState::Recovery)
            );
            assert_eq!(
                retained.has_durability_warning(),
                matches!(state, FileState::Durability)
            );
        }
    }
}

#[test]
fn peer_replacement_keeps_the_document_until_its_recovery_is_resolved() {
    for state in [FileState::Clean, FileState::Recovery, FileState::Durability] {
        let (mut app, mut view, pane) = fixture_with_editor(state);
        let editor_before = editor(&app, pane.id);
        let identity = std::ptr::from_ref(editor_before);
        let text = editor_before.editor_text();
        let mut replacement = editor_before.descriptor.clone();
        replacement.selected_file = Some("replacement.txt".into());
        view.panes[0].kind = CardKind::Repository(replacement.clone());

        drop(app.project_shared_view(&view, &HashSet::from([pane.id])));

        let current = editor(&app, pane.id);
        if matches!(state, FileState::Clean) {
            assert_eq!(current.descriptor, replacement);
        } else {
            assert!(std::ptr::eq(identity, current), "{state:?}");
            assert_eq!(current.editor_text(), text);
            assert_eq!(app.card_state(pane.id).unwrap().kind, pane.kind);
            assert_eq!(
                current.has_editor_recovery(),
                matches!(state, FileState::Recovery)
            );
            assert_eq!(
                current.has_durability_warning(),
                matches!(state, FileState::Durability)
            );
            assert!(
                app.shared_views
                    .retained_editor_changes
                    .contains_key(&pane.id)
            );
            drop(app.update_repository(RepositoryAction::ApplyMarkdownMode {
                card: pane.id,
                preview: false,
            }));
            assert!(
                app.shared_views
                    .retained_editor_changes
                    .contains_key(&pane.id)
            );
        }
    }
}

fn editor_notice(app: &Cagents, card: CardId) -> Option<&crate::app::LoggedNotice> {
    app.notices
        .recent()
        .find(|entry| entry.notice.key == Some(NoticeKey::SharedEditorChange(card)))
}

fn report_editor_recovery(
    app: &mut Cagents,
    identity: repository_widget::AsyncIdentity,
) -> crate::recovery_authority::RecoveryAuthority {
    let authority = crate::recovery_authority::RecoverySlot::reserve()
        .unwrap()
        .retain("pending editor cleanup".into(), || Ok(()));
    let _ = app.update(Message::Repository(
        RepositoryAction::RetainedSaveFinished {
            identity,
            ticket: 0,
            revision: 0,
            saved_text: "saved\n".into(),
            result: Err(crate::editor::retained_save::RetainedSaveError::Recovery {
                message: "pending editor cleanup".into(),
                authority: authority.clone(),
            }),
        },
    ));
    authority
}

async fn finish_file_recovery(
    app: &mut Cagents,
    authority: crate::recovery_authority::RecoveryAuthority,
) {
    use crate::operation_recovery::Action;
    use cosmic::iced::futures::StreamExt;

    let retry = app.update(Message::OperationRecovery(Action::Retry(authority)));
    let mut stream = iced::runtime::task::into_stream(retry).unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(cosmic::Action::App(
                message @ Message::OperationRecovery(Action::Finished { result: Ok(()), .. }),
            )) = action
            {
                return message;
            }
        }
        panic!("the file recovery did not complete");
    })
    .await
    .unwrap();
    let _ = app.update(finished);
}

#[tokio::test]
async fn completing_file_recovery_releases_notices_for_replaced_and_removed_editors() {
    for peer_removes in [false, true] {
        let (mut app, mut view, pane) = fixture_with_editor(FileState::Clean);
        let (runtime, identity) = RepositoryRuntime::open_fixture(pane.id, "notes.txt", "saved\n");
        app.cards
            .insert(pane.id, CardRuntime::Repository(Box::new(runtime)));
        let authority = report_editor_recovery(&mut app, identity);
        assert!(editor(&app, pane.id).has_editor_recovery());

        let mut replacement = editor(&app, pane.id).descriptor.clone();
        replacement.selected_file = Some("replacement.txt".into());
        let mut owned = HashSet::new();
        if peer_removes {
            view.panes.clear();
            view.retired.push(pane.id);
        } else {
            view.panes[0].kind = CardKind::Repository(replacement.clone());
            owned.insert(pane.id);
        }
        let _ = app.project_shared_view(&view, &owned);
        let original_notice = editor_notice(&app, pane.id).unwrap();
        assert!(
            original_notice
                .notice
                .message
                .contains("Retry file recovery")
        );
        let notice_id = original_notice.id;
        let _ = app.project_shared_view(&view, &owned);
        assert_eq!(editor_notice(&app, pane.id).unwrap().id, notice_id);

        finish_file_recovery(&mut app, authority).await;
        assert!(!editor(&app, pane.id).blocks_navigation());
        assert!(editor_notice(&app, pane.id).is_none());
        assert!(
            !app.shared_views
                .retained_editor_changes
                .contains_key(&pane.id)
        );

        let _ = app.project_shared_view(&view, &owned);
        if peer_removes {
            assert!(!app.card_state(pane.id).unwrap().existence.is_open());
        } else {
            assert_eq!(editor(&app, pane.id).descriptor, replacement);
        }
    }
}

#[tokio::test]
async fn peer_change_guidance_tracks_save_recovery_without_reopening_a_dismissed_notice() {
    for dismissed in [false, true] {
        let (mut app, mut view, pane) = fixture_with_editor(FileState::Clean);
        let (runtime, completion) = RepositoryRuntime::post_persist_failure_fixture(pane.id);
        assert!(runtime.is_saving());
        let mut replacement = runtime.descriptor.clone();
        replacement.selected_file = Some("replacement.txt".into());
        app.card_state_mut(pane.id).unwrap().kind =
            CardKind::Repository(runtime.descriptor.clone());
        app.cards
            .insert(pane.id, CardRuntime::Repository(Box::new(runtime)));
        view.panes[0].kind = CardKind::Repository(replacement.clone());
        let owned = HashSet::from([pane.id]);
        let _ = app.project_shared_view(&view, &owned);
        let waiting = editor_notice(&app, pane.id).unwrap();
        assert!(
            waiting
                .notice
                .message
                .contains("Wait for the editor's save")
        );
        let waiting_id = waiting.id;
        if dismissed {
            app.notices.dismiss(waiting_id);
        }

        let RepositoryAction::SaveFinished { ref identity, .. } = completion else {
            panic!("the save fixture must produce a save receipt");
        };
        let identity = identity.clone();
        let _ = app.update(Message::Repository(completion));
        assert!(editor(&app, pane.id).has_durability_warning());
        if !dismissed {
            let durability = editor_notice(&app, pane.id).unwrap();
            assert_ne!(durability.id, waiting_id);
            assert!(
                durability
                    .notice
                    .message
                    .contains("Choose Retry save or Reload")
            );
        }

        let authority = report_editor_recovery(&mut app, identity);
        assert!(editor(&app, pane.id).has_editor_recovery());
        if !dismissed {
            assert!(
                editor_notice(&app, pane.id)
                    .unwrap()
                    .notice
                    .message
                    .contains("Retry file recovery")
            );
        }
        finish_file_recovery(&mut app, authority).await;
        assert!(editor(&app, pane.id).has_durability_warning());
        let _ = app.project_shared_view(&view, &owned);
        if dismissed {
            assert!(editor_notice(&app, pane.id).is_none());
            replacement.selected_file = Some("new-replacement.txt".into());
            view.panes[0].kind = CardKind::Repository(replacement);
            let _ = app.project_shared_view(&view, &owned);
        }
        assert!(
            editor_notice(&app, pane.id)
                .unwrap()
                .notice
                .message
                .contains("Choose Retry save or Reload")
        );
    }
}

/// The next process shows the shared pane, so it takes only the text of a file
/// that is still in it, or in a pane of this window's own.
#[test]
fn an_update_waits_for_unsaved_text_whose_pane_another_window_took() {
    for (case, waits) in [
        ("replaced", true),
        ("closed", true),
        ("never shared", false),
    ] {
        let (mut app, mut view, pane) = fixture_with_editor(FileState::Clean);
        let runtime = RepositoryRuntime::dirty_fixture(pane.id);
        let mut replacement = runtime.descriptor.clone();
        app.card_state_mut(pane.id).unwrap().kind =
            CardKind::Repository(runtime.descriptor.clone());
        app.cards
            .insert(pane.id, CardRuntime::Repository(Box::new(runtime)));
        assert_eq!(app.window_update_blocker(), None, "{case}");

        replacement.selected_file = Some("replacement.txt".into());
        let mut owned = HashSet::new();
        match case {
            "replaced" => {
                view.panes[0].kind = CardKind::Repository(replacement);
                owned.insert(pane.id);
            }
            "closed" => {
                view.panes.clear();
                view.retired.push(pane.id);
            }
            _ => view.panes.clear(),
        }
        let _ = app.project_shared_view(&view, &owned);
        assert!(editor(&app, pane.id).is_dirty(), "{case}");
        assert_eq!(app.window_update_blocker().is_some(), waits, "{case}");

        let discard = RepositoryAction::DiscardEdits { card: pane.id };
        let _ = app.update(Message::Repository(discard));
        assert_eq!(app.window_update_blocker(), None, "{case}");
    }
}
