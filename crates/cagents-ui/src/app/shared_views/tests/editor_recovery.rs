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

#[tokio::test]
async fn completing_file_recovery_releases_the_peer_replacement_notice() {
    use crate::operation_recovery::Action;
    use cosmic::iced::futures::StreamExt;

    let (mut app, mut view, pane) = fixture_with_editor(FileState::Clean);
    let (runtime, identity) = RepositoryRuntime::open_fixture(pane.id, "notes.txt", "saved\n");
    app.cards
        .insert(pane.id, CardRuntime::Repository(Box::new(runtime)));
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
    assert!(editor(&app, pane.id).has_editor_recovery());

    let mut replacement = editor(&app, pane.id).descriptor.clone();
    replacement.selected_file = Some("replacement.txt".into());
    view.panes[0].kind = CardKind::Repository(replacement.clone());
    let owned = HashSet::from([pane.id]);
    let _ = app.project_shared_view(&view, &owned);
    let notice = || NoticeKey::SharedEditorChange(pane.id);
    assert!(app.notice_stands(notice()));

    let retry = app.update(Message::OperationRecovery(Action::Retry(authority)));
    assert!(app.notice_stands(notice()));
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
    assert!(!editor(&app, pane.id).blocks_navigation());
    assert!(!app.notice_stands(notice()));
    assert!(
        !app.shared_views
            .retained_editor_changes
            .contains_key(&pane.id)
    );

    let _ = app.project_shared_view(&view, &owned);
    assert_eq!(editor(&app, pane.id).descriptor, replacement);
}
