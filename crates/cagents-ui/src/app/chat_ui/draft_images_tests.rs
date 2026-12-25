//! A draft's `[Image N]` references and its attachments stay one object
//! through the composer's real edit, undo, paste and tray paths (#3259).
use super::tests::{
    assert_chat_copy_task_writes, chat_runtime, composer_key_messages, draft_chat,
    draft_chat_for_provider, live_chat, task_focuses, write,
};
use super::*;
use crate::app::chat_ui::test_support::{a11y_nodes, laid_out, operated};

/// A draft chat holding `images` pasted at the end of `prefix`, through the
/// asynchronous insertion path a clipboard paste takes.
fn draft_with_images(app: &mut Cagents, prefix: &str, images: &[Attachment]) -> Target {
    let card = draft_chat(app);
    let target = chat_runtime(app, card).target;
    write(app, card, prefix);
    let runtime = app.chat_runtime_mut(target).unwrap();
    for image in images {
        let ticket = runtime.begin_attachment_insert();
        assert!(runtime.finish_attachment_insert(&ticket, "", vec![image.clone()]));
    }
    target
}

/// The id of the `occurrence`th chip of the draft's `index`th attachment.
fn chip_id(app: &Cagents, target: Target, index: usize, occurrence: usize) -> iced::widget::Id {
    let runtime = chat_runtime(app, target.card);
    let reference = runtime.attachments[index].reference.as_ref().unwrap();
    view::inline_chip_id(target.card, reference.number, occurrence)
}

fn token(image: &Attachment) -> String {
    image.reference.as_ref().unwrap().token()
}

fn numbers(attachments: &[Attachment]) -> Vec<u64> {
    attachments
        .iter()
        .map(|attachment| attachment.reference.as_ref().unwrap().number)
        .collect()
}

/// Places the caret just after the first occurrence of `text` in the draft.
fn caret_after(runtime: &mut Runtime, text: &str) {
    let draft = runtime.composer.text();
    let at = draft.find(text).unwrap() + text.len();
    let line = draft[..at].matches('\n').count();
    let column = at - draft[..at].rfind('\n').map_or(0, |newline| newline + 1);
    runtime.composer_undo.seal();
    attachment_draft::move_to(
        &mut runtime.composer,
        text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        },
    );
}

fn edit(runtime: &mut Runtime, edit: text_editor::Edit) {
    runtime.composer_action(text_editor::Action::Edit(edit));
}

fn sent_attachments(runtime: &Runtime) -> Vec<Attachment> {
    let Command::Prompt { attachments, .. } = submission(
        &runtime.composer.text(),
        &runtime.snapshot,
        &runtime.attachments,
        PromptMode::Send,
    )
    .unwrap() else {
        panic!("a prompt");
    };
    attachments
}

#[test]
fn deleting_a_reference_removes_its_image_and_undo_brings_both_back() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let third = chat::attachment_assets::test_image("third.png");
        let all = [first.clone(), second.clone(), third.clone()];
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Compare ", &all);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let full = runtime.composer.text();
        assert_eq!(numbers(&runtime.attachments), numbers(&all));

        // One Backspace takes the whole reference, and its image with it;
        // the others keep their numbers.
        caret_after(runtime, &token(&second));
        edit(runtime, text_editor::Edit::Backspace);
        let reference = token(&second);
        assert_eq!(
            runtime.composer.text(),
            full.replacen(&reference, "", 1),
            "the whole reference is gone"
        );
        assert_eq!(runtime.attachments, [first.clone(), third.clone()]);
        assert_eq!(sent_attachments(runtime), [first.clone(), third.clone()]);

        // Undo restores the text and the same receipt, in its place.
        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.composer.text(), full);
        assert_eq!(runtime.attachments, all);
        assert_eq!(sent_attachments(runtime), all);

        // Redo takes both out again.
        drop(app.handle_chat_ui(Action::ComposerUndo(target, true)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(!runtime.composer.text().contains(&token(&second)));
        assert_eq!(runtime.attachments, [first.clone(), third.clone()]);
    });
}

#[test]
fn a_duplicate_reference_on_a_long_line_keeps_its_image_until_the_last_deletion() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, &"key:value,".repeat(22_000), &[image.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let reference = token(&image);
        edit(
            runtime,
            text_editor::Edit::Paste(Arc::new(reference.clone())),
        );
        let two_occurrences = runtime.composer.text();

        caret_after(runtime, &reference);
        edit(runtime, text_editor::Edit::Backspace);
        assert_eq!(runtime.composer.text().matches(&reference).count(), 1);
        assert_eq!(runtime.attachments, [image.clone()]);
        caret_after(runtime, &reference);
        edit(runtime, text_editor::Edit::Backspace);
        assert!(!runtime.composer.text().contains(&reference));
        assert!(runtime.attachments.is_empty());

        assert!(runtime.undo_composer(false));
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), two_occurrences);
        assert_eq!(runtime.attachments, [image]);
    });
}

#[test]
fn removing_a_tile_removes_every_reference_to_it_and_undo_restores_both() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[first.clone(), second.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        // The reader mentions the first image twice.
        let end = runtime.composer.text().len();
        attachment_draft::move_to(
            &mut runtime.composer,
            text_editor::Cursor {
                position: text_editor::Position {
                    line: 0,
                    column: end,
                },
                selection: None,
            },
        );
        edit(
            runtime,
            text_editor::Edit::Paste(Arc::new(format!("then {} again", token(&first)))),
        );
        let full = runtime.composer.text();

        drop(app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Key)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(!runtime.composer.text().contains(&token(&first)));
        assert!(runtime.composer.text().contains(&token(&second)));
        assert_eq!(runtime.attachments, [second.clone()]);

        // One undo puts back every reference the removal took, and the tile.
        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.composer.text(), full);
        assert_eq!(runtime.attachments, [first.clone(), second.clone()]);
    });
}

#[test]
fn a_key_keeps_the_keyboard_in_the_tray_and_the_x_returns_it_to_the_message() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let third = chat::attachment_assets::test_image("third.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[first, second, third]);
        let composer = card_control_id(target.card, "chat-composer");

        // Delete on the first image's chip moves the keyboard to the chip of
        // the image that took its place, so the next Delete removes that.
        let task = app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Key));
        let chip = chip_id(&app, target, 0, 0);
        assert_eq!(task_focuses(task, &chip), (true, false));

        // A press of the × leaves the tray to the pointer: the next key
        // edits the message, and Ctrl+Z there takes the removal back.
        let task = app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Pointer));
        assert_eq!(task_focuses(task, &composer), (true, false));
        assert_eq!(app.chat_runtime_mut(target).unwrap().attachments.len(), 1);

        // Emptying the tray by key returns the keyboard to the message too.
        let task = app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Key));
        assert_eq!(task_focuses(task, &composer), (true, false));
    });
}

/// A Claude draft takes any number of images: a deleted reference pasted
/// back into a draft of 30 brings its image back.
#[test]
fn a_reference_pasted_back_into_a_draft_of_thirty_images_brings_its_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let mut images = vec![first];
        images.extend((2..=30).map(|n| chat::attachment_assets::test_image(&format!("{n}.png"))));
        let waiting = chat::attachment_assets::test_image("waiting.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat_for_provider(&mut app, Provider::Claude);
        let target = chat_runtime(&app, card).target;
        write(&mut app, card, "Look ");
        let runtime = app.chat_runtime_mut(target).unwrap();
        let insert = |runtime: &mut Runtime, image: &Attachment| {
            let ticket = runtime.begin_attachment_insert();
            assert!(runtime.finish_attachment_insert(&ticket, "", vec![image.clone()]));
        };
        insert(runtime, &waiting);
        for image in &images {
            insert(runtime, image);
        }
        assert_eq!(runtime.attachments.len(), 31);
        caret_after(runtime, &token(&waiting));
        edit(runtime, text_editor::Edit::Backspace);
        assert_eq!(runtime.attachments, images);

        let draft = runtime.composer.text();
        caret_after(runtime, &draft);
        edit(runtime, text_editor::Edit::Paste(Arc::new(token(&waiting))));
        assert_eq!(runtime.attachments.len(), 31);
        assert!(runtime.attachments.contains(&waiting));
        assert_eq!(runtime.composer_note(), None);
    });
}

#[test]
fn a_file_tile_goes_without_touching_the_text_and_undo_brings_it_back() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    write(&mut app, card, "Read this");
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.attach([
        PathBuf::from("/project/notes.pdf"),
        PathBuf::from("/project/plan.md"),
    ]);
    let files = runtime.attachments.clone();
    drop(app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Key)));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.attachments, files[1..]);
    assert_eq!(runtime.composer.text(), "Read this");
    drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
    let runtime = chat_runtime(&app, card);
    assert_eq!(runtime.attachments, files, "back in its place");
    assert_eq!(runtime.composer.text(), "Read this");
    drop(app.handle_chat_ui(Action::ComposerUndo(target, true)));
    assert_eq!(chat_runtime(&app, card).attachments, files[1..]);
    // The step before it is the text's, which undo reaches next.
    drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
    drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
    assert_eq!(chat_runtime(&app, card).composer.text(), "");
}

/// An image-only message brought back holds its image with no reference in
/// the text (#3680); removing its tile is still a step undo takes back.
#[test]
fn removing_an_image_the_text_never_named_can_be_undone() {
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat(&mut app);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.take_back("", vec![image.clone()], PromptMode::Queue);
        assert!(!runtime.composer.text().contains(&token(&image)));
        assert!(!runtime.composer_undo.can_undo());

        drop(app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Pointer)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.attachments.is_empty());
        assert!(runtime.composer_undo.can_undo());

        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.attachments, [image.clone()]);
        assert_eq!(sent_attachments(runtime), [image.clone()]);
        assert_eq!(runtime.composer.text(), "");

        drop(app.handle_chat_ui(Action::ComposerUndo(target, true)));
        assert!(chat_runtime(&app, card).attachments.is_empty());
    });
}

/// An image paste still being saved when the reader undoes an earlier step
/// lands where it was aimed, which the undone text moved (#3713).
#[test]
fn undo_moves_an_image_paste_still_saving_along_with_the_text() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat(&mut app);
        let target = chat_runtime(&app, card).target;
        write(&mut app, card, "one");
        let runtime = app.chat_runtime_mut(target).unwrap();
        caret_after(runtime, "");
        for character in "zero ".chars() {
            edit(runtime, text_editor::Edit::Insert(character));
        }
        caret_after(runtime, "one");
        let ticket = runtime.begin_attachment_insert();

        // The reader takes back "zero " before the image has saved.
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), "one");
        assert!(
            runtime
                .attachment_inserts
                .admission
                .staging_contains(ticket.id()),
            "still wanted"
        );
        assert!(runtime.finish_attachment_insert(&ticket, "", vec![image.clone()]));
        assert_eq!(runtime.composer.text(), format!("one {} ", token(&image)));
        assert_eq!(runtime.attachments, [image.clone()]);

        // One whose place the undone step rewrote is given up, and says so.
        let runtime = app.chat_runtime_mut(target).unwrap();
        let draft = runtime.composer.text();
        caret_after(runtime, &draft);
        for character in "two".chars() {
            edit(runtime, text_editor::Edit::Insert(character));
        }
        caret_after(runtime, " tw");
        let ticket = runtime.begin_attachment_insert();
        assert!(runtime.undo_composer(false));
        assert!(
            !runtime
                .attachment_inserts
                .admission
                .staging_contains(ticket.id())
        );
        assert!(!runtime.finish_attachment_insert(&ticket, "", vec![image.clone()]));
    });
}

/// What the focused image control `id` does in the laid-out chat: the
/// messages each key sends, and its accessible node's description.
fn tile_keys(
    app: &Cagents,
    card: CardId,
    id: iced::widget::Id,
    keys: &[iced::keyboard::Event],
) -> (Vec<Vec<Message>>, Option<String>) {
    use iced::advanced::{Layout, Shell, clipboard};
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(720.0, 720.0));
    let mut element = app.chat_view(card);
    let (mut tree, node) = laid_out(&mut element, &renderer, viewport.size());
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, iced::mouse::Cursor::Unavailable);
    let a11y_id = iced_accessibility::A11yId::from(id.clone());
    let description = a11y_nodes(&accessible)
        .find(|node| *node.id() == a11y_id)
        .expect("the tile is in the accessibility tree")
        .node()
        .description()
        .map(str::to_owned);
    operated(
        &mut element,
        &mut tree,
        &node,
        &renderer,
        iced::advanced::widget::operation::focusable::focus::<()>(id),
    );
    let sent = keys
        .iter()
        .map(|key| {
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &iced::Event::Keyboard(key.clone()),
                Layout::new(&node),
                iced::mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
        })
        .collect();
    (sent, description)
}

/// While the composer refuses edits, its tray does too: a tile offers no
/// removal to the keyboard or to assistive tools, and leaves the message's
/// history alone (#3713).
#[test]
fn a_read_only_drafts_tiles_neither_remove_nor_step_its_history() {
    use iced::keyboard::{self, key::Code, key::Named, key::Physical};
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some("read-only-tray"));
        let target = chat_runtime(&app, card).target;
        write(&mut app, card, "Look ");
        let runtime = app.chat_runtime_mut(target).unwrap();
        let ticket = runtime.begin_attachment_insert();
        assert!(runtime.finish_attachment_insert(&ticket, "", vec![image.clone()]));
        assert!(runtime.composer_undo.can_undo());
        let key = |key: keyboard::Key, physical, modifiers| keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: Physical::Code(physical),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        };
        let keys = [
            key(
                keyboard::Key::Named(Named::Delete),
                Code::Delete,
                keyboard::Modifiers::empty(),
            ),
            key(
                keyboard::Key::Character("z".into()),
                Code::KeyZ,
                keyboard::Modifiers::COMMAND,
            ),
        ];
        let removes = |messages: &[Message]| {
            messages.iter().any(|message| {
                matches!(message, Message::ChatUi(Action::RemoveAttachment(found, 0, _)) if *found == target)
            })
        };
        let undoes = |messages: &[Message]| {
            messages.iter().any(|message| {
                matches!(message, Message::ChatUi(Action::ComposerUndo(found, false)) if *found == target)
            })
        };

        // An editable draft's tile removes and undoes.
        let (sent, description) = tile_keys(&app, card, chip_id(&app, target, 0, 0), &keys);
        assert!(removes(&sent[0]) && undoes(&sent[1]));
        assert!(description.unwrap().contains("Delete removes it"));

        // A refused saved conversation that can't start fresh fixes it.
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.start_blocked = Some(blocked_recovery::Reopen::UpdateStopped);
        let (sent, description) = tile_keys(&app, card, chip_id(&app, target, 0, 0), &keys);
        assert!(!removes(&sent[0]), "Delete removes nothing");
        assert!(!undoes(&sent[1]), "Ctrl+Z is left to the workspace");
        assert!(
            !description.is_some_and(|text| text.contains("Delete")),
            "assistive tools are not offered a removal"
        );
        assert_eq!(chat_runtime(&app, card).attachments, [image]);
    });
}

#[test]
fn undoing_an_image_paste_takes_out_its_reference_and_its_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", &[image.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.composer.text().contains(&token(&image)));
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), "See ");
        assert!(runtime.attachments.is_empty());
        assert!(runtime.undo_composer(true));
        assert!(runtime.composer.text().contains(&token(&image)));
        assert_eq!(runtime.attachments, [image.clone()]);
        // Typing undoes a word at a time, and the image stays until its own
        // step comes up.
        caret_after(runtime, &token(&image));
        for character in " and here".chars() {
            edit(runtime, text_editor::Edit::Insert(character));
        }
        assert!(runtime.undo_composer(false));
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.attachments, [image.clone()]);
    });
}

#[test]
fn a_reference_cut_and_pasted_elsewhere_keeps_its_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "First ", &[image.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let reference = token(&image);
        let draft = runtime.composer.text();
        let at = draft.find(&reference).unwrap();
        attachment_draft::move_to(
            &mut runtime.composer,
            text_editor::Cursor {
                position: text_editor::Position {
                    line: 0,
                    column: at + reference.len(),
                },
                selection: Some(text_editor::Position {
                    line: 0,
                    column: at,
                }),
            },
        );
        edit(runtime, text_editor::Edit::Paste(Arc::new(String::new())));
        assert!(runtime.attachments.is_empty());
        attachment_draft::move_to(
            &mut runtime.composer,
            text_editor::Cursor {
                position: text_editor::Position { line: 0, column: 0 },
                selection: None,
            },
        );
        edit(
            runtime,
            text_editor::Edit::Paste(Arc::new(reference.clone())),
        );
        assert!(runtime.composer.text().starts_with(&reference));
        assert_eq!(runtime.attachments, [image.clone()]);
    });
}

#[test]
fn pasting_image_references_back_out_of_removal_order_places_them_by_text() {
    // Both the editor's own paste and the clipboard paste behind Ctrl+V.
    for from_clipboard in [false, true] {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|first| {
            let second = chat::attachment_assets::test_image("second.png");
            let third = chat::attachment_assets::test_image("third.png");
            let images = [first.clone(), second.clone(), third.clone()];
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let target = draft_with_images(&mut app, "Compare ", &images);
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.attach([PathBuf::from("notes.txt")]);
            let notes = runtime.attachments.last().unwrap().clone();

            for image in [&first, &second] {
                caret_after(runtime, &token(image));
                edit(runtime, text_editor::Edit::Backspace);
            }
            assert_eq!(runtime.attachments, [third.clone(), notes.clone()]);

            let paste = |app: &mut Cagents, after: &str, text: String| {
                let runtime = app.chat_runtime_mut(target).unwrap();
                caret_after(runtime, after);
                if from_clipboard {
                    let ticket = runtime.begin_text_paste();
                    drop(app.handle_chat_ui(Action::PastedText(ticket, Ok(Some(text)))));
                } else {
                    edit(runtime, text_editor::Edit::Paste(Arc::new(text)));
                }
            };
            paste(&mut app, "Compare ", format!("{} ", token(&first)));
            assert_eq!(
                app.chat_runtime_mut(target).unwrap().attachments,
                [first.clone(), third.clone(), notes.clone()]
            );

            paste(&mut app, &token(&first), format!(" {}", token(&second)));
            let runtime = app.chat_runtime_mut(target).unwrap();
            let restored = [first.clone(), second, third.clone(), notes.clone()];
            assert_eq!(runtime.attachments, restored, "clipboard: {from_clipboard}");
            assert!(runtime.undo_composer(false));
            assert_eq!(
                runtime.attachments,
                [first.clone(), third.clone(), notes.clone()]
            );
            assert!(runtime.undo_composer(true));
            assert_eq!(runtime.attachments, restored);
            // Walking back past both pastes and both deletions, and forward
            // again, keeps the tray in the order the text names them.
            for _ in 0..4 {
                assert!(runtime.undo_composer(false));
            }
            assert_eq!(runtime.attachments, restored);
            for _ in 0..2 {
                assert!(runtime.undo_composer(true));
            }
            assert_eq!(runtime.attachments, [third, notes]);
            for _ in 0..2 {
                assert!(runtime.undo_composer(true));
            }
            assert_eq!(runtime.attachments, restored);
        });
    }
}

#[test]
fn a_new_image_pasted_with_a_returning_reference_takes_its_place_by_the_text() {
    // The new image is either one the paste saves itself or a copied image
    // the pasted text carries.
    for copied in [false, true] {
        let _admission = attachment_draft::test_admission();
        chat::attachment_assets::with_test_image(|first| {
            let second = chat::attachment_assets::test_image("second.png");
            let new = chat::attachment_assets::test_image("new.png");
            let mut app = crate::app::tests::context_inspector_test_app(false);
            let target = draft_with_images(&mut app, "Compare ", &[first.clone(), second.clone()]);
            let runtime = app.chat_runtime_mut(target).unwrap();
            caret_after(runtime, &token(&first));
            edit(runtime, text_editor::Edit::Backspace);
            assert_eq!(runtime.attachments, [second.clone()]);
            caret_after(runtime, "Compare ");

            if copied {
                let pasted = format!("{} {}", token(&first), token(&new));
                let source = draft_with_images(&mut app, "", &[first.clone(), new.clone()]);
                place(&mut app, source, pasted.chars().count(), Some(0));
                drop(app.handle_chat_ui(Action::ComposerCopied(source)));
                // This draft's provider takes images of any size, so the
                // copied image needs no size check and the paste applies at
                // once.
                let ticket = app.chat_runtime_mut(target).unwrap().begin_text_paste();
                drop(app.handle_chat_ui(Action::PastedText(ticket, Ok(Some(pasted)))));
            } else {
                let runtime = app.chat_runtime_mut(target).unwrap();
                let ticket = runtime.begin_attachment_insert();
                let pasted = format!("{} ", token(&first));
                assert!(runtime.finish_attachment_insert(&ticket, &pasted, vec![new.clone()]));
            }

            let runtime = app.chat_runtime_mut(target).unwrap();
            let draft = runtime.composer.text();
            let at = |image: &Attachment| draft.find(&token(image)).unwrap();
            assert!(at(&first) < at(&new) && at(&new) < at(&second), "{draft}");
            let placed = [first.clone(), new.clone(), second.clone()];
            assert_eq!(runtime.attachments, placed, "copied: {copied}");
            // Undo takes the paste out whole, and Redo places it as it was.
            assert!(runtime.undo_composer(false));
            assert_eq!(runtime.attachments, [second.clone()]);
            assert!(runtime.undo_composer(true));
            assert_eq!(runtime.attachments, placed);
        });
    }
}

#[test]
fn undo_puts_an_image_back_in_a_tray_that_does_not_follow_the_text() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Compare ", std::slice::from_ref(&first));
        let runtime = app.chat_runtime_mut(target).unwrap();
        // A new image pasted before the first one's reference joins the end
        // of the tray, so the tray no longer follows the text.
        caret_after(runtime, "Compare ");
        let ticket = runtime.begin_attachment_insert();
        assert!(runtime.finish_attachment_insert(&ticket, "", vec![second.clone()]));
        let draft = runtime.composer.text();
        assert!(draft.find(&token(&second)) < draft.find(&token(&first)));
        let tray = [first.clone(), second.clone()];
        assert_eq!(runtime.attachments, tray);

        caret_after(runtime, &token(&first));
        edit(runtime, text_editor::Edit::Backspace);
        assert_eq!(runtime.attachments, [second]);
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.attachments, tray);
    });
}

#[test]
fn take_back_and_history_walks_keep_the_mapping() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|queued| {
        let draft = chat::attachment_assets::test_image("draft.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Also ", &[draft.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let unsent = runtime.composer.text();
        runtime.remember_with_attachments(format!("Sent {}", token(&queued)), vec![queued.clone()]);
        // A walk through sent messages and back keeps the draft's undo.
        runtime.recall(true);
        assert_eq!(runtime.attachments, [queued.clone()]);
        runtime.recall(false);
        assert_eq!(runtime.composer.text(), unsent);
        assert!(runtime.undo_composer(false));
        assert!(runtime.attachments.is_empty(), "undo took back the paste");
        assert!(runtime.undo_composer(true));
        assert_eq!(runtime.attachments, [draft.clone()]);

        // A queued message taken back joins the draft with its image; its
        // reference still decides whether the image goes.
        let queued_text = format!("Queued {}", token(&queued));
        runtime.take_back(&queued_text, vec![queued.clone()], PromptMode::Queue);
        assert_eq!(runtime.attachments, [queued.clone(), draft.clone()]);
        caret_after(runtime, &token(&queued));
        edit(runtime, text_editor::Edit::Backspace);
        assert_eq!(runtime.attachments, [draft.clone()]);
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.attachments, [queued.clone(), draft.clone()]);
        assert_eq!(sent_attachments(runtime), [queued.clone(), draft.clone()]);
        assert_eq!(
            numbers(&sent_attachments(runtime)),
            numbers(&[queued, draft])
        );
    });
}

#[test]
fn an_image_only_message_brought_back_keeps_its_image_while_text_is_typed() {
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat(&mut app);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.take_back("", vec![image.clone()], PromptMode::Queue);
        edit(runtime, text_editor::Edit::Insert('x'));
        assert_eq!(
            runtime.attachments,
            [image.clone()],
            "no edit removed a reference it never had"
        );
    });
}

#[test]
fn the_caret_on_a_reference_marks_its_tile() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "A ", &[first.clone(), second.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        caret_after(runtime, &token(&first));
        runtime.follow_caret_reference();
        assert_eq!(
            runtime.caret_reference,
            first.reference.as_ref().map(|reference| reference.id)
        );
        attachment_draft::move_to(
            &mut runtime.composer,
            text_editor::Cursor {
                position: text_editor::Position { line: 0, column: 0 },
                selection: None,
            },
        );
        runtime.follow_caret_reference();
        assert_eq!(runtime.caret_reference, None);
    });
}

#[test]
fn the_focused_composer_takes_undo_and_redo_chords() {
    use iced::keyboard::{self, key::Code, key::Physical};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    write(&mut app, card, "draft");
    let renderer = crate::app::tests::headless_renderer();
    let chord = |character: &str, code, modifiers| keyboard::Event::KeyPressed {
        key: keyboard::Key::Character(character.into()),
        modified_key: keyboard::Key::Character(character.into()),
        physical_key: Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let control = keyboard::Modifiers::COMMAND;
    let takes = |app: &Cagents, event, redo: bool| {
        let messages = composer_key_messages(app, card, 720.0, event, &renderer);
        assert!(
            messages.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::ComposerUndo(found, found_redo))
                    if *found == target && *found_redo == redo
            )),
            "redo: {redo}"
        );
        messages
    };
    for message in takes(&app, chord("z", Code::KeyZ, control), false) {
        drop(app.update(message));
    }
    assert_eq!(chat_runtime(&app, card).composer.text(), "");
    // With the step undone there is one to redo, on either chord.
    takes(
        &app,
        chord("z", Code::KeyZ, control | keyboard::Modifiers::SHIFT),
        true,
    );
    takes(&app, chord("y", Code::KeyY, control), true);
}

#[test]
fn undo_keeps_the_line_endings_each_step_recorded() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    let runtime = app.chat_runtime_mut(target).unwrap();
    edit(
        runtime,
        text_editor::Edit::Paste(Arc::new("\r\nbody".into())),
    );
    let pasted = runtime.composer.text();
    runtime.composer_undo.seal();
    attachment_draft::move_to(
        &mut runtime.composer,
        text_editor::Cursor {
            position: text_editor::Position { line: 0, column: 0 },
            selection: None,
        },
    );
    edit(runtime, text_editor::Edit::Enter);
    runtime.composer_action(text_editor::Action::SelectAll);
    edit(runtime, text_editor::Edit::Insert('x'));
    assert_eq!(runtime.composer.text(), "x");

    // Undoing the replacement puts back a newline the person typed beside
    // a pasted CR LF, and undoing that takes out only the typed one.
    for _ in 0..2 {
        drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
    }
    let runtime = app.chat_runtime_mut(target).unwrap();
    assert_eq!(runtime.composer.text(), pasted);
}

fn request_preview(app: &mut Cagents, target: Target, index: usize) -> uuid::Uuid {
    drop(app.update(Message::ChatUi(Action::OpenAttachment(target, index))));
    app.chat_runtime_mut(target)
        .unwrap()
        .opening_attachment
        .as_ref()
        .unwrap()
        .request
}

#[test]
fn only_the_image_opened_last_shows_when_loads_finish_out_of_order() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Compare ", &[first.clone(), second.clone()]);
        let first_request = request_preview(&mut app, target, 0);
        let second_request = request_preview(&mut app, target, 1);
        let failed = || images::Loaded::Failed("could not read it".into());
        drop(app.handle_chat_ui(Action::AttachmentOpened(target, first_request, failed())));
        assert_eq!(
            app.chat_runtime_mut(target).unwrap().error,
            None,
            "the earlier load is ignored"
        );
        drop(app.handle_chat_ui(Action::AttachmentOpened(target, second_request, failed())));
        assert_eq!(
            app.chat_runtime_mut(target).unwrap().error.as_deref(),
            Some("could not read it")
        );
    });
}

/// The keyboard goes back to the chip whose image was opened, whatever the
/// reader pressed while it was being read.
#[test]
fn an_attached_image_closes_back_to_what_a_key_opened_it_from() {
    use crate::app::dialog_ui::tests::{key_control, key_press};
    use keyboard::key::Named;
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", std::slice::from_ref(&image));
        let press = |id: &str, key| {
            let id = iced::widget::Id::new(id.to_owned());
            let button = widget::button::custom(iced::widget::Space::new())
                .id(id.clone())
                .on_press(Message::ChatUi(Action::Tick));
            let window = crate::interaction::window_input(button, true);
            drop(key_control(window, id, key_press(key)));
        };
        press("the chip", Named::Enter);
        let request = request_preview(&mut app, target, 0);
        press("something else", Named::Enter);
        let loaded = images::attachment_preview(&image);
        drop(app.handle_chat_ui(Action::AttachmentOpened(target, request, loaded)));
        let keyboard = Some(images::ViewerFocus::Image { ringed: true });
        drop(app.handle_chat_ui(Action::ImageKeyboard(target, keyboard)));
        press("the image", Named::Escape);
        let pane = images::ViewerHost::Pane(target);
        assert!(app.image_viewer(pane).is_some());
        let task = app.handle_chat_ui(Action::CloseImage(pane));
        assert!(task_focuses(task, &iced::widget::Id::new("the chip")).0);
    });
}

#[test]
fn find_supersedes_a_preview_even_if_the_same_attachment_is_opened_again() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", std::slice::from_ref(&image));
        let pane = images::ViewerHost::Pane(target);
        let deliver = |app: &mut Cagents, request| {
            let loaded = images::attachment_preview(&image);
            assert!(matches!(loaded, images::Loaded::Ready(_)));
            drop(app.update(Message::ChatUi(Action::AttachmentOpened(
                target, request, loaded,
            ))));
        };

        let initial = request_preview(&mut app, target, 0);
        let find = app.open_chat_find().expect("the chat owns keyboard focus");
        drop(find);
        deliver(&mut app, initial);
        assert!(app.chat_runtime_mut(target).unwrap().find.is_some());
        assert!(app.image_viewer(pane).is_none());

        let old = request_preview(&mut app, target, 0);
        let current = request_preview(&mut app, target, 0);
        deliver(&mut app, old);
        assert!(app.image_viewer(pane).is_none());
        deliver(&mut app, current);
        assert!(app.image_viewer(pane).is_some());
    });
}

#[test]
fn an_old_image_preview_cannot_return_after_the_draft_changes() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", std::slice::from_ref(&image));
        let pane = images::ViewerHost::Pane(target);

        let reject = |app: &mut Cagents, request| {
            let loaded = images::attachment_preview(&image);
            assert!(matches!(loaded, images::Loaded::Ready(_)));
            drop(app.update(Message::ChatUi(Action::AttachmentOpened(
                target, request, loaded,
            ))));
            assert!(app.image_viewer(pane).is_none());
        };

        let before_removal = request_preview(&mut app, target, 0);
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert!(runtime.remove_attachment(0));
        assert!(runtime.undo_composer(false));
        reject(&mut app, before_removal);

        let before_replacement = request_preview(&mut app, target, 0);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let draft = runtime.composer.text();
        runtime.replace_draft(text_editor::Content::with_text(&draft));
        reject(&mut app, before_replacement);

        let before_transcript_reset = request_preview(&mut app, target, 0);
        app.chat_runtime_mut(target).unwrap().forget_transcript();
        reject(&mut app, before_transcript_reset);
    });
}

#[test]
fn a_name_put_in_from_the_menu_is_an_edit_like_any_other() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", std::slice::from_ref(&image));
        let runtime = app.chat_runtime_mut(target).unwrap();
        let full = runtime.composer.text();
        // The caret inside "[Image N]": the name splits the reference, and
        // its image leaves with it.
        caret_after(runtime, "[Image");
        runtime.follow_caret_reference();
        assert!(runtime.caret_reference.is_some(), "the tile is marked");
        runtime.name_in_draft("notes.md", completion::Kind::File);
        assert!(runtime.composer.text().contains("notes.md"));
        assert!(runtime.attachments.is_empty());
        assert_eq!(runtime.caret_reference, None, "no tile stays marked");
        assert!(sent_attachments(runtime).is_empty());
        // One undo takes the name out and brings the image back.
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), full);
        assert_eq!(runtime.attachments, [image]);
    });
}

#[test]
fn a_draft_image_still_loading_stays_closed_once_another_image_opens() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", std::slice::from_ref(&image));
        let runtime = app.chat_runtime_mut(target).unwrap();
        let content = ItemContent::Image {
            path: "/fixture/image.png".into(),
            description: "Generated image".into(),
            reference: None,
            steered: false,
        };
        let mut cached = CachedItem::new(&content, runtime.syntax_theme);
        cached.image = Some(iced::widget::image::Handle::from_rgba(
            1,
            1,
            vec![0, 0, 0, 255],
        ));
        runtime.cache.edit().insert("image".into(), cached);
        Arc::make_mut(&mut runtime.snapshot).items = vec![
            chat::Item {
                id: "image".into(),
                role: chat::Role::Assistant,
                content,
                started_at: None,
                at: None,
            }
            .into(),
        ];
        // The tile is asked for, then a transcript image is opened and
        // closed before the tile's image has loaded.
        let request = request_preview(&mut app, target, 0);
        drop(app.update(Message::ChatUi(Action::OpenImage(target, "image".into()))));
        let pane = images::ViewerHost::Pane(target);
        assert!(app.image_viewer(pane).is_some());
        drop(app.update(Message::ChatUi(Action::CloseImage(pane))));
        let loaded = images::attachment_preview(&image);
        assert!(matches!(loaded, images::Loaded::Ready(_)));
        drop(app.update(Message::ChatUi(Action::AttachmentOpened(
            target, request, loaded,
        ))));
        assert!(app.image_viewer(pane).is_none());
    });
}

#[test]
fn closing_a_viewer_cancels_the_next_attachment_preview() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", &[first.clone(), second.clone()]);
        let pane = images::ViewerHost::Pane(target);

        let request = request_preview(&mut app, target, 0);
        drop(app.update(Message::ChatUi(Action::AttachmentOpened(
            target,
            request,
            images::attachment_preview(&first),
        ))));
        assert!(app.image_viewer(pane).is_some());
        let request = request_preview(&mut app, target, 1);
        drop(app.update(Message::ChatUi(Action::CloseImage(pane))));
        drop(app.update(Message::ChatUi(Action::AttachmentOpened(
            target,
            request,
            images::attachment_preview(&second),
        ))));
        assert!(app.image_viewer(pane).is_none());
    });
}

#[test]
fn changing_transcripts_cancels_a_pending_attachment_preview() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", std::slice::from_ref(&image));
        let runtime = app.chat_runtime_mut(target).unwrap();
        Arc::make_mut(&mut runtime.snapshot).subagents = vec![super::tests::subagent(
            "child",
            chat::ToolStatus::Running,
            vec![],
        )];

        let request = request_preview(&mut app, target, 0);
        drop(app.update(Message::ChatUi(Action::SelectSubagent(
            target,
            Some("child".into()),
        ))));
        drop(app.update(Message::ChatUi(Action::AttachmentOpened(
            target,
            request,
            images::attachment_preview(&image),
        ))));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(runtime.selected_subagent.as_deref(), Some("child"));
        assert!(runtime.image_viewer.is_none());
    });
}

#[test]
fn a_tile_opens_in_its_own_pane_beside_another_panes_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let left = draft_with_images(&mut app, "Compare ", std::slice::from_ref(&first));
        let right = draft_with_images(&mut app, "With ", std::slice::from_ref(&second));
        assert_ne!(left.card, right.card);
        let left_request = request_preview(&mut app, left, 0);
        let right_request = request_preview(&mut app, right, 0);
        // Each pane has its own viewer, so neither load is superseded by
        // the other's, whichever finishes first, and no dialog covers the
        // workspace.
        for (target, request, image) in [
            (right, right_request, &second),
            (left, left_request, &first),
        ] {
            let loaded = images::attachment_preview(image);
            assert!(matches!(loaded, images::Loaded::Ready(_)));
            drop(app.update(Message::ChatUi(Action::AttachmentOpened(
                target, request, loaded,
            ))));
            assert!(app.image_viewer(images::ViewerHost::Pane(target)).is_some());
        }
        assert!(app.image_viewer(images::ViewerHost::Dialog).is_none());
        assert!(!app.modal_is_open());
    });
}

/// Places the cursor at byte `position` of the one-line draft, selecting
/// from `anchor` when given, as an assistive tool or a click would.
fn place(app: &mut Cagents, target: Target, position: usize, anchor: Option<usize>) {
    let at = |column| text_editor::Position { line: 0, column };
    drop(app.handle_chat_ui(Action::ComposerCursor(
        target,
        text_editor::Cursor {
            position: at(position),
            selection: anchor.map(at),
        },
    )));
}

fn cursor(runtime: &Runtime) -> (usize, Option<usize>) {
    let cursor = runtime.composer.cursor();
    (
        cursor.position.column,
        cursor.selection.map(|anchor| anchor.column),
    )
}

#[test]
fn the_caret_steps_over_a_reference_and_never_stops_inside_it() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "See ", &[image.clone()]);
        let reference = token(&image);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let start = runtime.composer.text().find(&reference).unwrap();
        let end = start + reference.len();
        let step = |app: &mut Cagents, action| {
            drop(app.handle_chat_ui(Action::Composer(target, action)));
            cursor(app.chat_runtime_mut(target).unwrap())
        };
        let right = text_editor::Action::Move(text_editor::Motion::Right);
        let left = text_editor::Action::Move(text_editor::Motion::Left);

        place(&mut app, target, start, None);
        assert_eq!(
            step(&mut app, right.clone()),
            (end, None),
            "Right crosses it"
        );
        assert_eq!(
            step(&mut app, left.clone()),
            (start, None),
            "Left crosses back"
        );
        // A caret put inside goes to the nearer side.
        place(&mut app, target, start + 2, None);
        assert_eq!(cursor(app.chat_runtime_mut(target).unwrap()), (start, None));
        place(&mut app, target, end - 2, None);
        assert_eq!(cursor(app.chat_runtime_mut(target).unwrap()), (end, None));
        // Selecting into it takes all of it.
        place(&mut app, target, start, None);
        let select = text_editor::Action::Select(text_editor::Motion::Right);
        assert_eq!(step(&mut app, select), (end, Some(start)));
        // Selecting back lets go of all of it, rather than stick at its end.
        let unselect = text_editor::Action::Select(text_editor::Motion::Left);
        assert_eq!(step(&mut app, unselect.clone()).0, start);
        let selected = |app: &mut Cagents| {
            let runtime = app.chat_runtime_mut(target).unwrap();
            runtime.composer.selection().filter(|text| !text.is_empty())
        };
        assert_eq!(selected(&mut app), None);
        // And the same leftward: from the end, over it and back.
        place(&mut app, target, end, None);
        assert_eq!(step(&mut app, unselect), (start, Some(end)));
        let reselect = text_editor::Action::Select(text_editor::Motion::Right);
        assert_eq!(step(&mut app, reselect).0, end);
        assert_eq!(selected(&mut app), None);
        assert_eq!(app.chat_runtime_mut(target).unwrap().attachments, [image]);
    });
}

#[test]
fn delete_or_a_partial_selection_takes_the_whole_reference_and_its_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "A ", &[first.clone(), second.clone()]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        let full = runtime.composer.text();
        let (one, two) = (token(&first), token(&second));
        let start = full.find(&one).unwrap();

        // Forward Delete just before a reference takes all of it.
        place(&mut app, target, start, None);
        let runtime = app.chat_runtime_mut(target).unwrap();
        edit(runtime, text_editor::Edit::Delete);
        assert_eq!(runtime.composer.text(), full.replacen(&one, "", 1));
        assert_eq!(runtime.attachments, [second.clone()]);
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), full);
        assert_eq!(runtime.attachments, [first.clone(), second.clone()]);

        // Typing over a selection that took the end of one reference and the
        // start of the next replaces both whole: no `[Imag` is left.
        let at = full.find(&two).unwrap();
        place(&mut app, target, at + 3, Some(start + one.len() - 2));
        let runtime = app.chat_runtime_mut(target).unwrap();
        edit(runtime, text_editor::Edit::Insert('x'));
        let typed = format!("{}x{}", &full[..start], &full[at + two.len()..]);
        assert_eq!(runtime.composer.text(), typed);
        assert!(runtime.attachments.is_empty());
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), full);
        assert_eq!(runtime.attachments, [first, second]);
    });
}

#[test]
fn text_that_only_looks_like_a_reference_edits_as_text() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "[Image 999] and ", &[image.clone()]);
        place(&mut app, target, "[Image 999]".len(), None);
        let runtime = app.chat_runtime_mut(target).unwrap();
        edit(runtime, text_editor::Edit::Backspace);
        assert!(runtime.composer.text().starts_with("[Image 999 and "));
        assert_eq!(runtime.attachments, [image]);
    });
}

#[test]
fn copying_a_reference_into_another_draft_brings_its_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let source = draft_with_images(&mut app, "Here ", &[image.clone()]);
        let reference = token(&image);
        let full = app.chat_runtime_mut(source).unwrap().composer.text();
        let start = full.find(&reference).unwrap();
        place(&mut app, source, start + reference.len(), Some(start));
        drop(app.handle_chat_ui(Action::ComposerCopied(source)));

        let card = draft_chat(&mut app);
        let other = chat_runtime(&app, card).target;
        let paste = |app: &mut Cagents, text: &str| {
            let ticket = app.chat_runtime_mut(other).unwrap().begin_text_paste();
            drop(app.handle_chat_ui(Action::PastedText(ticket, Ok(Some(text.to_owned())))));
        };
        // Text from anywhere else that merely says the same names nothing.
        paste(&mut app, &format!("{reference} too"));
        let runtime = app.chat_runtime_mut(other).unwrap();
        assert!(runtime.attachments.is_empty());
        assert!(runtime.undo_composer(false));
        paste(&mut app, &reference);
        let runtime = app.chat_runtime_mut(other).unwrap();
        assert_eq!(runtime.composer.text(), reference);
        assert_eq!(runtime.attachments, [image.clone()]);
        // Undoing the paste takes the image back out with its reference.
        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), "");
        assert!(runtime.attachments.is_empty());
        assert!(runtime.undo_composer(true));
        assert_eq!(runtime.attachments, [image.clone()]);
        // The draft it came from still has it.
        assert_eq!(app.chat_runtime_mut(source).unwrap().attachments, [image]);
    });
}

/// A copied image pasted into a Claude draft already holding 30 files
/// attaches with its reference, and undo takes both back out.
#[test]
fn a_copied_image_pasted_into_a_draft_of_thirty_files_attaches_with_its_reference() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let source = draft_with_images(&mut app, "Here ", &[image.clone()]);
        let reference = token(&image);
        let full = app.chat_runtime_mut(source).unwrap().composer.text();
        let start = full.find(&reference).unwrap();
        place(&mut app, source, start + reference.len(), Some(start));
        drop(app.handle_chat_ui(Action::ComposerCopied(source)));

        let card = draft_chat_for_provider(&mut app, Provider::Claude);
        let other = chat_runtime(&app, card).target;
        let files: Vec<PathBuf> = (0..30)
            .map(|n| PathBuf::from(format!("/project/notes-{n}.txt")))
            .collect();
        app.chat_runtime_mut(other).unwrap().attach(files);
        let ticket = app.chat_runtime_mut(other).unwrap().begin_text_paste();
        drop(app.handle_chat_ui(Action::PastedText(ticket, Ok(Some(reference.clone())))));
        let runtime = app.chat_runtime_mut(other).unwrap();
        assert_eq!(runtime.composer.text(), reference);
        assert_eq!(runtime.attachments.len(), 31);
        assert!(runtime.attachments.contains(&image));
        assert_eq!(runtime.composer_note(), None);

        assert!(runtime.undo_composer(false));
        assert_eq!(runtime.composer.text(), "");
        assert_eq!(runtime.attachments.len(), 30);
        assert!(!runtime.attachments.contains(&image));
    });
}

#[test]
fn undo_and_redo_chords_reach_the_workspace_when_the_message_has_no_step() {
    use iced::keyboard::{self, key::Code, key::Physical};
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    let renderer = crate::app::tests::headless_renderer();
    let chord = |shift: bool| keyboard::Event::KeyPressed {
        key: keyboard::Key::Character("z".into()),
        modified_key: keyboard::Key::Character(if shift { "Z" } else { "z" }.into()),
        physical_key: Physical::Code(Code::KeyZ),
        location: keyboard::Location::Standard,
        modifiers: if shift {
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT
        } else {
            keyboard::Modifiers::COMMAND
        },
        text: None,
        repeat: false,
    };
    let undo_messages = |app: &Cagents, shift| {
        composer_key_messages(app, card, 720.0, chord(shift), &renderer)
            .into_iter()
            .filter(|message| matches!(message, Message::ChatUi(Action::ComposerUndo(..))))
            .count()
    };
    // A fresh message has nothing to undo or redo: Ctrl+Shift+Z stays the
    // workspace's reopen.
    assert_eq!(undo_messages(&app, false), 0);
    assert_eq!(undo_messages(&app, true), 0);
    write(&mut app, card, "typed");
    assert_eq!(undo_messages(&app, false), 1);
    assert_eq!(undo_messages(&app, true), 0);
    drop(app.handle_chat_ui(Action::ComposerUndo(target, false)));
    assert_eq!(undo_messages(&app, true), 1);
}

#[test]
fn copy_and_cut_chords_note_what_the_composer_copies() {
    use iced::keyboard::{self, key::Code, key::Physical};
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let editable = draft_with_images(&mut app, "Here ", &[image]);
        let card = live_chat(&mut app, Some("read-only-copy"));
        write(&mut app, card, "Look ");
        let read_only = chat_runtime(&app, card).target;
        app.chat_runtime_mut(read_only).unwrap().start_blocked =
            Some(blocked_recovery::Reopen::UpdateStopped);
        let renderer = crate::app::tests::headless_renderer();
        for target in [editable, read_only] {
            for (character, code) in [("c", Code::KeyC), ("x", Code::KeyX)] {
                let messages = composer_key_messages(
                    &app,
                    target.card,
                    720.0,
                    keyboard::Event::KeyPressed {
                        key: keyboard::Key::Character(character.into()),
                        modified_key: keyboard::Key::Character(character.into()),
                        physical_key: Physical::Code(code),
                        location: keyboard::Location::Standard,
                        modifiers: keyboard::Modifiers::COMMAND,
                        text: None,
                        repeat: false,
                    },
                    &renderer,
                );
                assert!(
                    matches!(
                        messages.first(),
                        Some(Message::ChatUi(Action::ComposerCopied(found))) if *found == target
                    ),
                    "Ctrl+{character}, read-only: {}",
                    target == read_only
                );
            }
        }
    });
}

/// A draft that can be read but not changed, as while its chat moves, still
/// gives up a reference whole and with its image (#3692).
#[test]
fn a_read_only_composer_copies_a_reference_whole_with_its_image() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Here ", &[image.clone()]);
        place(&mut app, target, "Here ".len(), None);
        drop(app.handle_chat_ui(Action::ReadComposer(
            target,
            text_editor::Action::Select(text_editor::Motion::Right),
        )));
        assert_eq!(
            chat_runtime(&app, target.card).composer.selection(),
            Some(token(&image))
        );
        drop(app.handle_chat_ui(Action::ComposerCopied(target)));
        let copied = app.chat_ui.copied_images.as_ref().unwrap();
        assert_eq!(copied.carried(&token(&image)), [image]);
    });
}

/// Images that Ctrl+Up brings back with their messages stay tied to their
/// `[Image N]` text: deleting a reference lets its image go, as it does for
/// one pasted into the draft.
#[test]
fn an_image_taken_back_with_the_whole_queue_leaves_with_its_reference() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = draft_chat(&mut app);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.followups.push(Followup::new(
            0,
            format!("Compare {}", token(&first)),
            vec![first.clone()],
            None,
        ));
        runtime.followups.push(Followup::new(
            1,
            format!("with {}", token(&second)),
            vec![second.clone()],
            None,
        ));
        assert!(runtime.reference_counts.is_none());
        drop(app.handle_chat_ui(Action::TakeBackAllQueued(target)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        assert_eq!(
            runtime.composer.text(),
            format!("Compare {}\n\nwith {}", token(&first), token(&second))
        );
        assert_eq!(runtime.attachments, [first.clone(), second.clone()]);

        caret_after(runtime, &token(&first));
        edit(runtime, text_editor::Edit::Backspace);
        assert!(!runtime.composer.text().contains(&token(&first)));
        assert_eq!(runtime.attachments, [second.clone()]);
        assert_eq!(sent_attachments(runtime), [second]);
    });
}

/// The label and bounds of the accessible node `id` in the laid-out chat,
/// if it is there.
fn chip_node(
    app: &Cagents,
    card: CardId,
    id: iced::widget::Id,
) -> Option<(Option<String>, iced_accessibility::accesskit::Rect)> {
    let renderer = crate::app::tests::headless_renderer();
    let mut element = app.chat_view(card);
    let (tree, node) = laid_out(&mut element, &renderer, iced::Size::new(720.0, 720.0));
    let accessible = element.as_widget().a11y_nodes(
        iced::advanced::Layout::new(&node),
        &tree,
        iced::mouse::Cursor::Unavailable,
    );
    let id = iced_accessibility::A11yId::from(id);
    a11y_nodes(&accessible)
        .find(|node| *node.id() == id)
        .map(|node| {
            let node = node.node();
            (
                node.label().map(str::to_owned),
                node.bounds().expect("the node has bounds"),
            )
        })
}

/// Each image the text names stands where its reference does, as a chip
/// numbered from 1 in this message whatever its device-wide number, once per
/// reference; only what the text does not name stays in the tray.
#[test]
fn chips_stand_at_their_references_numbered_from_one_per_message() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let third = chat::attachment_assets::test_image("third.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[first, second, third]);
        let card = target.card;
        // The first image goes, so the others keep device-wide numbers past
        // 1 while their chips count from 1.
        drop(app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Pointer)));
        let runtime = app.chat_runtime_mut(target).unwrap();
        let [second, third] = <[Attachment; 2]>::try_from(runtime.attachments.clone()).unwrap();
        assert!(
            numbers(&[second.clone(), third.clone()])
                .iter()
                .all(|n| *n > 1)
        );
        let draft = runtime.composer.text();
        caret_after(runtime, &draft);
        edit(
            runtime,
            text_editor::Edit::Paste(Arc::new(format!(" then {}", token(&second)))),
        );
        let draft = runtime.composer.text();
        assert_eq!(draft.matches(&token(&second)).count(), 2);

        let chip = |index, occurrence| {
            chip_node(&app, card, chip_id(&app, target, index, occurrence))
                .unwrap_or_else(|| panic!("chip {index}.{occurrence} is laid out"))
        };
        let node_of = |id| chip_node(&app, card, id);
        let (second_label, second_at) = chip(0, 0);
        let (again_label, again_at) = chip(0, 1);
        let (third_label, third_at) = chip(1, 0);
        assert_eq!(second_label.as_deref(), Some("Image 1, second.png"));
        assert_eq!(again_label, second_label);
        assert_eq!(third_label.as_deref(), Some("Image 2, third.png"));
        assert!(node_of(chip_id(&app, target, 1, 1)).is_none());
        // In text order on one line, none overlapping the next.
        assert!(second_at.x1 <= third_at.x0 && third_at.x1 <= again_at.x0);
        for at in [second_at, third_at, again_at] {
            assert!((at.y0 - second_at.y0).abs() < 0.5, "one line");
            assert!(at.y1 - at.y0 <= 20.0, "a chip fits the line");
        }
        // Named images leave the tray.
        for index in 0..2 {
            assert!(node_of(view::attachment_tile_id(card, index)).is_none());
        }
    });
}

/// A draft restored with its images, as after a relaunch, shows them as
/// chips at once rather than in the tray until the first edit.
#[test]
fn a_restored_draft_shows_its_images_as_chips() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let written = draft_with_images(&mut app, "Look ", &[image]);
        let runtime = chat_runtime(&app, written.card);
        let (text, attachments) = (runtime.composer.text(), runtime.attachments.clone());
        let card = draft_chat(&mut app);
        let target = chat_runtime(&app, card).target;
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.replace_draft(text_editor::Content::with_text(&text));
        runtime.replace_attachments(attachments);
        assert!(chip_node(&app, card, chip_id(&app, target, 0, 0)).is_some());
        assert!(chip_node(&app, card, view::attachment_tile_id(card, 0)).is_none());
    });
}

/// Chips count in the order the text names their images, not the order the
/// images came: one pasted ahead of another is 1, and the other 2.
#[test]
fn chips_count_in_the_order_the_text_names_them() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|later| {
        let earlier = chat::attachment_assets::test_image("earlier.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "then ", &[later.clone()]);
        let card = target.card;
        let runtime = app.chat_runtime_mut(target).unwrap();
        attachment_draft::move_to(
            &mut runtime.composer,
            text_editor::Cursor {
                position: text_editor::Position { line: 0, column: 0 },
                selection: None,
            },
        );
        let ticket = runtime.begin_attachment_insert();
        assert!(runtime.finish_attachment_insert(&ticket, "", vec![earlier.clone()]));
        let text = runtime.composer.text();
        assert!(text.find(&token(&earlier)) < text.find(&token(&later)));
        assert_eq!(runtime.attachments, [later, earlier]);
        let label = |index| {
            chip_node(&app, card, chip_id(&app, target, index, 0))
                .and_then(|(label, _)| label)
                .unwrap()
        };
        assert!(label(1).starts_with("Image 1"), "{}", label(1));
        assert!(label(0).starts_with("Image 2"), "{}", label(0));
    });
}

/// A press on a chip opens its image and leaves the keyboard in the text,
/// wherever the keyboard was: the next Backspace edits the message rather
/// than removing the image.
#[test]
fn a_chip_press_opens_its_image_and_keeps_the_keyboard_in_the_text() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[image]);
        let card = target.card;
        let (_, at) = chip_node(&app, card, chip_id(&app, target, 0, 0)).unwrap();
        let pointer = crate::app::chat_ui::test_support::centre(at);
        for focused in [
            card_control_id(card, "chat-composer"),
            chip_id(&app, target, 0, 0),
        ] {
            let mut chat = KeptChat::new(&app, card);
            chat.focus(&app, focused.clone());
            chat.send(
                &app,
                iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: pointer }),
                pointer,
            );
            let pressed = chat.send(
                &app,
                iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Left)),
                pointer,
            );
            assert!(
                pressed.iter().any(|message| matches!(
                    message,
                    Message::ChatUi(Action::OpenAttachment(found, 0)) if *found == target
                )),
                "{focused:?}: {pressed:?}"
            );
            chat.send(
                &app,
                iced::Event::Mouse(iced::mouse::Event::ButtonReleased(
                    iced::mouse::Button::Left,
                )),
                pointer,
            );
            let typed = chat.send(&app, key(iced::keyboard::key::Named::Backspace), pointer);
            assert!(
                !typed.iter().any(|message| matches!(
                    message,
                    Message::ChatUi(Action::RemoveAttachment(..))
                )),
                "{focused:?}: {typed:?}"
            );
            assert!(
                typed.iter().any(
                    |message| matches!(message, Message::ChatUi(Action::Composer(found, _)) if *found == target)
                ),
                "{focused:?}: the message takes the key: {typed:?}"
            );
        }
    });
}

/// A chip keeps its own keyboard focus when a chip before it goes, rather
/// than handing it to whichever chip now stands in its place.
#[test]
fn a_focused_chip_keeps_its_focus_when_an_earlier_one_goes() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[first, second]);
        let card = target.card;
        let mut chat = KeptChat::new(&app, card);
        chat.focus(&app, chip_id(&app, target, 1, 0));
        drop(app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Pointer)));
        let removed = chat.send(
            &app,
            key(iced::keyboard::key::Named::Delete),
            iced::Point::ORIGIN,
        );
        assert!(
            removed.iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::RemoveAttachment(found, 0, Removal::Key)) if *found == target
            )),
            "the second image's chip still has the keyboard: {removed:?}"
        );
    });
}

fn key(named: iced::keyboard::key::Named) -> iced::Event {
    let code = match named {
        iced::keyboard::key::Named::Delete => iced::keyboard::key::Code::Delete,
        _ => iced::keyboard::key::Code::Backspace,
    };
    iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
        key: iced::keyboard::Key::Named(named),
        modified_key: iced::keyboard::Key::Named(named),
        physical_key: iced::keyboard::key::Physical::Code(code),
        location: iced::keyboard::Location::Standard,
        modifiers: iced::keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    })
}

/// A chat's widget state kept across events and rebuilds, so that what
/// its widgets remember, such as focus, carries over as the app changes.
struct KeptChat {
    card: CardId,
    tree: iced::advanced::widget::Tree,
    renderer: cosmic::Renderer,
}

const VIEWPORT: iced::Size = iced::Size::new(720.0, 720.0);

impl KeptChat {
    fn new(app: &Cagents, card: CardId) -> Self {
        let renderer = crate::app::tests::headless_renderer();
        let mut element = app.chat_view(card);
        let (tree, _) = laid_out(&mut element, &renderer, VIEWPORT);
        Self {
            card,
            tree,
            renderer,
        }
    }

    /// `app`'s chat as it is now, on the kept state, and its layout.
    fn current<'a>(
        &mut self,
        app: &'a Cagents,
    ) -> (Element<'a, Message>, iced::advanced::layout::Node) {
        let mut element = app.chat_view(self.card);
        self.tree.diff(&mut element);
        let node = element.as_widget_mut().layout(
            &mut self.tree,
            &self.renderer,
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, VIEWPORT),
        );
        (element, node)
    }

    fn focus(&mut self, app: &Cagents, id: iced::widget::Id) {
        let (mut element, node) = self.current(app);
        operated(
            &mut element,
            &mut self.tree,
            &node,
            &self.renderer,
            iced::advanced::widget::operation::focusable::focus::<()>(id),
        );
    }

    fn send(&mut self, app: &Cagents, event: iced::Event, pointer: iced::Point) -> Vec<Message> {
        let (mut element, node) = self.current(app);
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            &mut self.tree,
            &event,
            iced::advanced::Layout::new(&node),
            iced::mouse::Cursor::Available(pointer),
            &self.renderer,
            &mut iced::advanced::clipboard::Null,
            &mut iced::advanced::Shell::new(&mut messages),
            &iced::Rectangle::with_size(VIEWPORT),
        );
        messages
    }
}

/// Delete on a chip when the next image's chip is scrolled out of view lands
/// focus on the nearest placed chip (or back on the composer text when none
/// are placed) instead of sending focus to an invisible chip (#8219).
#[test]
fn delete_focuses_nearest_placed_chip_or_composer_when_next_is_unplaced() {
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let third = chat::attachment_assets::test_image("third.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[first, second, third]);
        let composer = card_control_id(target.card, "chat-composer");
        let second_chip = chip_id(&app, target, 1, 0);
        let third_chip = chip_id(&app, target, 2, 0);

        // Remove the first attachment by keyboard; pretend only the third chip
        // is placed in view (the immediate next chip, second_chip, is scrolled
        // out of view). Focus must skip the unplaced second chip and land on
        // the nearest placed chip (third_chip).
        let task = app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Key));
        assert_eq!(
            crate::app::tests::task_focuses_from(task, &third_chip, &composer),
            (true, false),
            "nearest placed chip receives focus when immediate next is absent"
        );

        // Remove again when no remaining chip is placed in view: focus must
        // fall back to the composer text editor rather than staying nowhere.
        let task = app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Key));
        let _ = second_chip;
        assert_eq!(
            task_focuses(task, &composer),
            (true, false),
            "composer receives focus when no chip is placed"
        );
    });
}

/// The editor's accessible line text presents an inline image token using the
/// chip's per-message label ("Image 1") rather than the raw device-wide token
/// ("[Image N]") so screen readers do not hear two different numbers (#8219).
#[test]
fn editor_a11y_line_presents_per_message_chip_label_instead_of_device_token() {
    use iced_accessibility::accesskit::Role;
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|first| {
        let second = chat::attachment_assets::test_image("second.png");
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Check ", &[first, second.clone()]);
        let card = target.card;
        // Remove the first image so the surviving image has a device-wide token
        // > 1 while its per-message chip number is 1.
        drop(app.handle_chat_ui(Action::RemoveAttachment(target, 0, Removal::Pointer)));
        let raw_token = token(&second);
        assert_ne!(raw_token, "[Image 1]", "device token must exceed 1");
        let mut element = app.chat_view(card);
        let renderer = crate::app::tests::headless_renderer();
        let (tree, node) = laid_out(&mut element, &renderer, VIEWPORT);
        let a11y = element.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        let text_runs: Vec<String> = a11y_nodes(&a11y)
            .filter(|node| node.node().role() == Role::TextRun)
            .filter_map(|node| node.node().value().map(str::to_owned))
            .collect();
        assert!(
            text_runs.iter().any(|text| text.contains("Image 1")),
            "accessible text run should present per-message Image 1: {text_runs:?}"
        );
        assert!(
            !text_runs.iter().any(|text| text.contains(&raw_token)),
            "accessible text run must not repeat raw device token {raw_token}: {text_runs:?}"
        );
    });
}

/// Space on a focused chip in a read-only refused saved conversation opens its
/// preview just like Enter does (#8219).
#[test]
fn space_on_a_read_only_inline_chip_opens_its_preview() {
    use iced::keyboard::{self, key::Code, key::Physical};
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat(&mut app, Some("read-only-space"));
        let target = chat_runtime(&app, card).target;
        write(&mut app, card, "Look ");
        let runtime = app.chat_runtime_mut(target).unwrap();
        let ticket = runtime.begin_attachment_insert();
        assert!(runtime.finish_attachment_insert(&ticket, "", vec![image]));
        runtime.start_blocked = Some(blocked_recovery::Reopen::UpdateStopped);
        let space = keyboard::Event::KeyPressed {
            key: keyboard::Key::Character(" ".into()),
            modified_key: keyboard::Key::Character(" ".into()),
            physical_key: Physical::Code(Code::Space),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: Some(" ".into()),
            repeat: false,
        };
        let (sent, _) = tile_keys(&app, card, chip_id(&app, target, 0, 0), &[space]);
        assert!(
            sent[0].iter().any(|message| matches!(
                message,
                Message::ChatUi(Action::OpenAttachment(found, 0)) if *found == target
            )),
            "Space on a read-only chip should open its preview: {:?}",
            sent[0]
        );
    });
}

/// The menu's Copy and Cut take a reference with its image, as their keys
/// do, and undo gives back what Cut took.
#[test]
fn the_composer_menu_copies_and_cuts_a_reference_with_its_image() {
    let _admission = attachment_draft::test_admission();
    let _order = text_copy::isolated_context();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let source = draft_with_images(&mut app, "Here ", std::slice::from_ref(&image));
        let reference = token(&image);
        let full = chat_runtime(&app, source.card).composer.text();
        let start = full.find(&reference).unwrap();
        for cut in [false, true] {
            app.chat_ui.copied_images = None;
            place(&mut app, source, start + reference.len(), Some(start));
            let task = app.handle_chat_ui(Action::CopyFromComposer(source, cut));
            assert_chat_copy_task_writes(task, &reference);
            let left = chat_runtime(&app, source.card);
            assert_eq!(left.composer.text().contains(&reference), !cut);
            assert_eq!(left.attachments.is_empty(), cut);

            let card = draft_chat(&mut app);
            let other = chat_runtime(&app, card).target;
            let ticket = app.chat_runtime_mut(other).unwrap().begin_text_paste();
            drop(app.handle_chat_ui(Action::PastedText(ticket, Ok(Some(reference.clone())))));
            assert_eq!(
                chat_runtime(&app, card).attachments,
                std::slice::from_ref(&image),
                "cut: {cut}"
            );
        }
        drop(app.handle_chat_ui(Action::ComposerUndo(source, false)));
        let restored = chat_runtime(&app, source.card);
        assert_eq!(restored.composer.text(), full);
        assert_eq!(restored.attachments, [image]);
    });
}

#[test]
fn the_composer_menu_offers_only_what_would_do_something() {
    use field_menu::Entry;
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = draft_chat(&mut app);
    let target = chat_runtime(&app, card).target;
    let offered =
        |app: &Cagents, read_only| chat_runtime(app, card).field_entries(target, read_only);
    let all = |read_only| Entry::SelectAll { target, read_only };
    assert_eq!(offered(&app, false), [Entry::Paste(target)]);
    assert!(offered(&app, true).is_empty());
    write(&mut app, card, "Look here");
    assert_eq!(offered(&app, false), [Entry::Paste(target), all(false)]);
    assert_eq!(offered(&app, true), [all(true)]);
    place(&mut app, target, 4, Some(0));
    assert_eq!(
        offered(&app, false),
        [
            Entry::Cut(target),
            Entry::Copy(target),
            Entry::Paste(target),
            all(false)
        ]
    );
    assert_eq!(offered(&app, true), [Entry::Copy(target), all(true)]);
}

/// A right click in the message, on its text or on an image in it, opens the
/// menu and leaves the draft, its caret and its selection as they were.
#[test]
fn a_right_click_in_the_composer_opens_its_menu() {
    use iced::mouse;
    use iced::runtime::user_interface::{Cache, UserInterface};
    let _admission = attachment_draft::test_admission();
    chat::attachment_assets::with_test_image(|image| {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let target = draft_with_images(&mut app, "Look ", &[image]);
        let card = target.card;
        let (_, chip) = chip_node(&app, card, chip_id(&app, target, 0, 0)).unwrap();
        let chip = crate::app::chat_ui::test_support::centre(chip);
        place(&mut app, target, 4, Some(0));
        let app = &app;
        for at in [chip, chip + iced::Vector::new(200.0, 0.0)] {
            // The menu's own place is its widget's to choose, so press where
            // it could be until an entry answers.
            let chosen = (-13..=13).any(|step| {
                let mut renderer = crate::app::tests::headless_renderer();
                let mut cache = Cache::new();
                let mut frame = |events: &[iced::Event], pointer: iced::Point| {
                    let mut messages: Vec<Message> = Vec::new();
                    let mut ui = UserInterface::build(
                        app.chat_view(card),
                        VIEWPORT,
                        std::mem::take(&mut cache),
                        &mut renderer,
                    );
                    let _ = ui.update(
                        events,
                        mouse::Cursor::Available(pointer),
                        &mut renderer,
                        &mut iced::advanced::clipboard::Null,
                        &mut messages,
                    );
                    cache = ui.into_cache();
                    messages
                };
                let pressed = |button| iced::Event::Mouse(mouse::Event::ButtonPressed(button));
                let released = |button| iced::Event::Mouse(mouse::Event::ButtonReleased(button));
                frame(&[], at);
                let clicked = frame(
                    &[
                        pressed(mouse::Button::Right),
                        released(mouse::Button::Right),
                    ],
                    at,
                );
                assert!(
                    !clicked.iter().any(|message| matches!(
                        message,
                        Message::ChatUi(
                            Action::Composer(..)
                                | Action::ComposerCursor(..)
                                | Action::OpenAttachment(..)
                        )
                    )),
                    "{clicked:?}"
                );
                frame(
                    &[iced::Event::Window(iced::window::Event::RedrawRequested(
                        std::time::Instant::now(),
                    ))],
                    at,
                );
                let entry = at + iced::Vector::new(40.0, step as f32 * 12.0);
                frame(&[], entry);
                let mut messages = frame(&[pressed(mouse::Button::Left)], entry);
                messages.extend(frame(&[released(mouse::Button::Left)], entry));
                messages.iter().any(|message| {
                    matches!(
                        message,
                        Message::ChatUi(
                            Action::CopyFromComposer(..)
                                | Action::Paste(_)
                                | Action::Composer(_, text_editor::Action::SelectAll)
                        )
                    )
                })
            });
            assert!(chosen, "no menu at {at:?}");
        }
    });
}
