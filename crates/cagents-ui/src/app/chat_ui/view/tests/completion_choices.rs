use super::*;
use crate::app::chat_ui::file_suggestions::ReadResult;
use iced::advanced::{Layout, Shell, clipboard, widget::operation};
use iced::keyboard::key::{Code, Named};
use iced::mouse::Cursor;

const FILE: &str = "readme";
const TWO_WORDS: &str = "@re @re";

pub(super) fn move_caret(app: &mut Cagents, target: Target, column: usize) {
    drop(app.handle_chat_ui(Action::ComposerCursor(
        target,
        text_editor::Cursor {
            position: text_editor::Position { line: 0, column },
            selection: None,
        },
    )));
}

fn fixture(text: &str, column: usize, enter_sends: bool) -> (Cagents, Target) {
    fixture_with(&[FILE], text, column, enter_sends)
}

fn fixture_with(files: &[&str], text: &str, column: usize, enter_sends: bool) -> (Cagents, Target) {
    let (mut app, target, _) = mounted_chat(&[]);
    app.settings.chat_enter_sends = enter_sends;
    let runtime = app.chat_runtime_mut(target).unwrap();
    let checkout = &runtime.session.launch.recipe.working_directory;
    let now = std::time::Instant::now();
    let request = runtime
        .file_suggestions
        .begin(checkout, now, false)
        .unwrap();
    runtime.file_suggestions.finish(
        checkout,
        request,
        Ok(ReadResult::Listed(
            files.iter().map(|&file| file.to_owned()).collect(),
            None,
        )),
        now,
    );
    Arc::make_mut(&mut runtime.snapshot).skills = vec![chat::Skill {
        name: "review".into(),
        invocation: "$review".into(),
        description: "Review the change".into(),
    }];
    runtime.replace_draft(text_editor::Content::with_text(text));
    move_caret(&mut app, target, column);
    (app, target)
}

pub(super) fn drawn_action(app: &Cagents, target: Target, key: Option<(Named, Code)>) -> Action {
    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(700.0, 800.0));
    let mut view = app.chat_view(target.card);
    let (mut tree, node) = laid_out(&mut view, &renderer, viewport.size());
    let layout = Layout::new(&node);
    let mut messages = Vec::new();
    if let Some((named, code)) = key {
        operated(
            &mut view,
            &mut tree,
            &node,
            &renderer,
            operation::focusable::focus::<()>(card_control_id(target.card, "chat-composer")),
        );
        view.as_widget_mut().update(
            &mut tree,
            &iced::Event::Keyboard(coded_key(named, code)),
            layout,
            Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
    } else {
        let bounds = operated(
            &mut view,
            &mut tree,
            &node,
            &renderer,
            PlacedTexts::default(),
        )
        .0
        .into_iter()
        .find_map(|(label, bounds)| (label == FILE).then_some(bounds))
        .expect("the file completion is drawn");
        click(
            &mut view,
            &mut tree,
            layout,
            &renderer,
            Cursor::Available(bounds.center()),
            &viewport,
            &mut messages,
        );
    }
    messages
        .into_iter()
        .find_map(|message| match message {
            Message::ChatUi(action @ (Action::Complete(..) | Action::Submit(..))) => Some(action),
            _ => None,
        })
        .expect("the real composer view publishes the input action")
}

pub(super) fn type_text(app: &mut Cagents, target: Target, text: &str) {
    for character in text.chars() {
        drop(app.handle_chat_ui(Action::Composer(
            target,
            text_editor::Action::Edit(text_editor::Edit::Insert(character)),
        )));
    }
}

#[test]
fn choices_from_a_previous_word_leave_the_current_word_alone() {
    for input in [
        None,
        Some((Named::Tab, Code::Tab)),
        Some((Named::Enter, Code::Enter)),
    ] {
        let (mut app, target) = fixture(TWO_WORDS, 3, false);
        let old_choice = drawn_action(&app, target, input);
        assert!(matches!(old_choice, Action::Complete(..)));
        move_caret(&mut app, target, 7);
        let current_choice = drawn_action(&app, target, input);
        assert!(matches!(current_choice, Action::Complete(..)));

        drop(app.handle_chat_ui(old_choice));
        let runtime = chat_runtime(&app, target.card);
        assert_eq!(runtime.composer.text(), TWO_WORDS, "{input:?}");
        assert_eq!(runtime.composer.cursor().position.column, 7);

        drop(app.handle_chat_ui(current_choice));
        assert_eq!(
            chat_runtime(&app, target.card).composer.text(),
            "@re readme "
        );
    }
}

#[test]
fn enter_breaks_the_line_after_the_same_word_is_typed_out() {
    let (mut app, target) = fixture("/rev this", 4, false);
    let enter = drawn_action(&app, target, Some((Named::Enter, Code::Enter)));
    assert!(matches!(&enter, Action::Complete(_, choice, _) if choice.insertion == "$review"));
    type_text(&mut app, target, "iew");
    drop(app.handle_chat_ui(enter));
    assert_eq!(
        chat_runtime(&app, target.card).composer.text(),
        "/review\n this"
    );
}

#[test]
fn enter_breaks_the_line_after_the_caret_reaches_the_end_of_the_same_word() {
    let (mut app, target) = fixture("/review this", 4, false);
    let enter = drawn_action(&app, target, Some((Named::Enter, Code::Enter)));
    assert!(matches!(&enter, Action::Complete(_, choice, _) if choice.insertion == "$review"));
    move_caret(&mut app, target, "/review".len());
    drop(app.handle_chat_ui(enter));
    assert_eq!(
        chat_runtime(&app, target.card).composer.text(),
        "/review\n this"
    );
}

#[test]
fn replacing_a_draft_invalidates_a_choice_for_identical_text() {
    let (mut app, target) = fixture(TWO_WORDS, 3, false);
    let tab = drawn_action(&app, target, Some((Named::Tab, Code::Tab)));
    assert!(matches!(tab, Action::Complete(..)));
    let runtime = app.chat_runtime_mut(target).unwrap();
    runtime.replace_draft(text_editor::Content::with_text(TWO_WORDS));
    move_caret(&mut app, target, 3);
    drop(app.handle_chat_ui(tab));
    assert_eq!(chat_runtime(&app, target.card).composer.text(), TWO_WORDS);
}

#[test]
fn enter_from_an_old_list_cannot_act_on_rewritten_text() {
    let (mut app, target) = fixture("/rev old draft", 4, false);
    let enter = drawn_action(&app, target, Some((Named::Enter, Code::Enter)));
    assert!(matches!(&enter, Action::Complete(_, choice, _) if choice.insertion == "$review"));
    let replacement = "/review a different draft";
    drop(app.handle_chat_ui(Action::Composer(target, text_editor::Action::SelectAll)));
    drop(app.handle_chat_ui(Action::Composer(
        target,
        text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(replacement.into()))),
    )));
    move_caret(&mut app, target, "/review".len());
    drop(app.handle_chat_ui(enter));
    assert_eq!(chat_runtime(&app, target.card).composer.text(), replacement);
}

#[test]
fn enter_sends_normally_when_the_drawn_word_is_already_complete() {
    let (app, target) = fixture("/review", "/review".len(), true);
    assert!(matches!(
        drawn_action(&app, target, Some((Named::Enter, Code::Enter))),
        Action::Submit(found, _) if found == target
    ));
}

#[test]
fn a_file_is_offered_until_its_whole_path_is_typed_and_enter_then_sends_it() {
    const PATH: &str = "app/(auth)/[id]/page.tsx";
    let draft = format!("read @{PATH}");
    let (mut app, target) = fixture_with(&[PATH], "read ", 5, true);
    type_text(&mut app, target, "@");
    for character in PATH.chars() {
        type_text(&mut app, target, &character.to_string());
        let (_, rows) = chat_runtime(&app, target.card)
            .completion()
            .unwrap_or_else(|| panic!("the list closed at {character:?}"));
        assert_eq!(rows[0].name, PATH);
    }
    assert!(matches!(
        drawn_action(&app, target, Some((Named::Enter, Code::Enter))),
        Action::Submit(found, _) if found == target
    ));
    assert_eq!(chat_runtime(&app, target.card).composer.text(), draft);
    // Tab still puts the plain path in its place.
    let tab = drawn_action(&app, target, Some((Named::Tab, Code::Tab)));
    drop(app.handle_chat_ui(tab));
    assert_eq!(
        chat_runtime(&app, target.card).composer.text(),
        format!("read {PATH} ")
    );
}

#[test]
fn enter_sends_a_file_name_that_another_spells_in_another_case() {
    for name in ["makefile", "Makefile"] {
        let (mut app, target) = fixture_with(&["Makefile", "makefile"], "read ", 5, true);
        type_text(&mut app, target, &format!("@{name}"));
        assert_eq!(
            chat_runtime(&app, target.card)
                .completion()
                .unwrap()
                .1
                .len(),
            2
        );
        assert!(matches!(
            drawn_action(&app, target, Some((Named::Enter, Code::Enter))),
            Action::Submit(found, _) if found == target
        ));
    }
}

#[test]
fn a_choice_still_applies_after_more_of_its_word_is_typed() {
    for input in [
        None,
        Some((Named::Tab, Code::Tab)),
        Some((Named::Enter, Code::Enter)),
    ] {
        let (mut app, target) = fixture("@re", 3, false);
        let choice = drawn_action(&app, target, input);
        assert!(matches!(choice, Action::Complete(..)), "{input:?}");
        type_text(&mut app, target, "a");
        drop(app.handle_chat_ui(choice));
        assert_eq!(
            chat_runtime(&app, target.card).composer.text(),
            "readme ",
            "{input:?}"
        );
    }
}

#[test]
fn a_choice_does_not_apply_once_its_word_has_ended() {
    let (mut app, target) = fixture("@re", 3, false);
    let tab = drawn_action(&app, target, Some((Named::Tab, Code::Tab)));
    type_text(&mut app, target, " a");
    drop(app.handle_chat_ui(tab));
    assert_eq!(chat_runtime(&app, target.card).composer.text(), "@re a");
}

/// The composer keeps keyboard focus while Up and Down move the completion
/// highlight, so it names the highlighted suggestion to a screen reader: it
/// controls the suggestions' list box, whose highlighted option is the one
/// marked selected and is the composer's active descendant. Each option
/// keeps its node from one frame to the next, so a redraw announces
/// nothing new.
#[test]
fn the_composer_names_the_highlighted_suggestion_to_assistive_technologies() {
    use iced_accessibility::{
        A11yId, IdEq,
        accesskit::{NodeId, Role},
    };
    let (mut app, target) = fixture("$", 1, false);
    Arc::make_mut(&mut app.chat_runtime_mut(target).unwrap().snapshot)
        .skills
        .push(chat::Skill {
            name: "refactor".into(),
            invocation: "$refactor".into(),
            description: "Tidy the code".into(),
        });
    let renderer = crate::app::tests::headless_renderer();
    let size = iced::Size::new(700.0, 800.0);
    // The composer's active descendant and the list's options, by label.
    let read = |app: &Cagents| {
        let mut view = app.chat_view(target.card);
        let (tree, node) = laid_out(&mut view, &renderer, size);
        let accessible =
            view.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
        let nodes: Vec<_> = a11y_nodes(&accessible).collect();
        let by_id = |id: NodeId| {
            let id = A11yId::from(id);
            nodes
                .iter()
                .find(|node| IdEq::eq(node.id(), &id))
                .map(|node| node.node())
                .expect("the node is in the tree")
        };
        let composer = nodes
            .iter()
            .map(|node| node.node())
            .find(|node| node.role() == Role::MultilineTextInput && node.label() == Some("Message"))
            .expect("the composer is in the tree");
        let [list] = composer.controls() else {
            panic!("the composer controls one list: {:?}", composer.controls());
        };
        let list = by_id(*list);
        assert_eq!(list.role(), Role::ListBox);
        let options: Vec<_> = list
            .children()
            .iter()
            .map(|id| {
                let option = by_id(*id);
                assert_eq!(option.role(), Role::ListBoxOption);
                (*id, option.label().map(str::to_owned), option.is_selected())
            })
            .collect();
        (composer.active_descendant(), options)
    };
    let (active, options) = read(&app);
    assert_eq!(options.len(), 2, "{options:?}");
    assert_eq!(
        options
            .iter()
            .map(|(_, label, _)| label.as_deref())
            .collect::<Vec<_>>(),
        [Some("Skill: $review"), Some("Skill: $refactor")],
        "each suggestion is named for what it is"
    );
    assert_eq!(active, Some(options[0].0));
    assert_eq!(options[0].2, Some(true));
    assert_eq!(options[1].2, Some(false));
    assert_eq!(read(&app).1, options, "a redraw keeps every option's node");

    drop(app.handle_chat_ui(Action::CompletionMove(target, true)));
    let (moved, after) = read(&app);
    assert_eq!(
        after
            .iter()
            .map(|(id, label, _)| (*id, label.clone()))
            .collect::<Vec<_>>(),
        options
            .iter()
            .map(|(id, label, _)| (*id, label.clone()))
            .collect::<Vec<_>>(),
    );
    assert_eq!(moved, Some(options[1].0));
    assert_eq!(after[0].2, Some(false));
    assert_eq!(after[1].2, Some(true));

    // Once the word is done the list closes, and the composer names no
    // suggestion.
    type_text(&mut app, target, "x ");
    let mut view = app.chat_view(target.card);
    let (tree, node) = laid_out(&mut view, &renderer, size);
    let accessible = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, Cursor::Unavailable);
    let composer = a11y_nodes(&accessible)
        .map(|node| node.node())
        .find(|node| node.role() == Role::MultilineTextInput && node.label() == Some("Message"))
        .expect("the composer is in the tree");
    assert_eq!(composer.active_descendant(), None);
    assert!(composer.controls().is_empty());
}

#[test]
fn completion_wheel_scroll_updates_offset_without_messages_for_keyboard_step() {
    let (mut app, target, _) = mounted_chat(&[]);
    let runtime = app.chat_runtime_mut(target).unwrap();
    Arc::make_mut(&mut runtime.snapshot).skills = (0..24)
        .map(|i| chat::Skill {
            name: format!("skill-{i:02}"),
            invocation: format!("/skill-{i:02}"),
            description: format!("Run skill {i}"),
        })
        .collect();
    runtime.replace_draft(text_editor::Content::with_text("/"));
    move_caret(&mut app, target, 1);

    let renderer = crate::app::tests::headless_renderer();
    let viewport = iced::Rectangle::with_size(iced::Size::new(700.0, 800.0));
    let list_id = card_control_id(target.card, COMPLETION_LIST);

    struct ScrollBounds {
        id: iced::widget::Id,
        bounds: Option<iced::Rectangle>,
    }
    impl iced::advanced::widget::Operation for ScrollBounds {
        fn traverse(
            &mut self,
            operate: &mut dyn FnMut(&mut dyn iced::advanced::widget::Operation),
        ) {
            operate(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&iced::widget::Id>,
            bounds: iced::Rectangle,
            _content: iced::Rectangle,
            _translation: iced::Vector,
            _state: &mut dyn operation::Scrollable,
        ) {
            if id == Some(&self.id) {
                self.bounds = Some(bounds);
            }
        }
    }

    let mut shown = app.chat_view(target.card);
    let (mut shown_tree, shown_node) = laid_out(&mut shown, &renderer, viewport.size());
    let list_bounds = operated(
        &mut shown,
        &mut shown_tree,
        &shown_node,
        &renderer,
        ScrollBounds {
            id: list_id.clone(),
            bounds: None,
        },
    )
    .bounds
    .expect("completion scrollable is mounted");

    let mut kept = app.chat_view(target.card);
    let (mut kept_tree, kept_node) = laid_out(&mut kept, &renderer, viewport.size());
    let redraw = iced::Event::Window(iced::window::Event::RedrawRequested(
        iced::time::Instant::now(),
    ));
    let mut messages = Vec::new();
    shown.as_widget_mut().update(
        &mut shown_tree,
        &redraw,
        Layout::new(&shown_node),
        Cursor::Available(list_bounds.center()),
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    kept.as_widget_mut().update(
        &mut kept_tree,
        &redraw,
        Layout::new(&kept_node),
        Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert!(messages.is_empty());

    let wheel = iced::Event::Mouse(iced::mouse::Event::WheelScrolled {
        delta: iced::mouse::ScrollDelta::Pixels { x: 0.0, y: -36.0 },
    });
    for step in 1..=5 {
        shown.as_widget_mut().update(
            &mut shown_tree,
            &wheel,
            Layout::new(&shown_node),
            Cursor::Available(list_bounds.center()),
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &viewport,
        );
        assert!(
            messages.is_empty(),
            "wheeling the completion list must emit 0 messages: {messages:?}"
        );
        assert_eq!(
            chat_runtime(&app, target.card).completion.offset(),
            step as f32 * 36.0
        );
    }

    // An older kept copy redrawing must not clobber the live completion offset (#8003).
    kept.as_widget_mut().update(
        &mut kept_tree,
        &redraw,
        Layout::new(&kept_node),
        Cursor::Unavailable,
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
        &viewport,
    );
    assert_eq!(chat_runtime(&app, target.card).completion.offset(), 180.0);
    drop(kept);
    drop(shown);

    // Stepping with the keyboard starts from the wheeled offset (180.0) and
    // reveals row 1 rather than assuming offset 0.0.
    let runtime = app.chat_runtime_mut(target).unwrap();
    let count = runtime.completion().unwrap().1.len();
    let (row, extent, inset) = completion_extent(count);
    let revealed = runtime.completion.step(true, count, row, extent, inset);
    assert!(
        revealed.is_some_and(|offset| offset < 180.0),
        "keyboard step must scroll back from wheeled offset 180.0, got {revealed:?}"
    );
    assert_eq!(runtime.completion.offset(), revealed.unwrap());
}
