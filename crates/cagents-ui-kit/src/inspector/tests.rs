use super::*;
use crate::lsp::{LspPosition, LspRange};
use crate::splitter::{Edge as SplitterEdge, Splitter};
use cosmic::iced::{
    advanced::{Layout, layout, mouse, widget::Tree},
    id::Id,
};

#[test]
fn modal_keeps_only_foreground_native_bounds_and_action_anchors_in_scroll_coordinates() {
    use crate::workspace_widget::forwarding_test::{native_button, native_controls, renderer};
    use cosmic::iced::{Point, Vector};
    use iced_accessibility::accesskit::Rect;

    let renderer = renderer();
    let size = Size::new(100.0, 60.0);
    let mut widget = Element::new(ModalOverlay::new(
        native_button("Background", size),
        native_button("Foreground", size),
    ));
    let mut tree = Tree::new(&widget);
    let node = widget
        .as_widget_mut()
        .layout(&mut tree, &renderer, &layout::Limits::new(Size::ZERO, size))
        .move_to(Point::new(20.0, 30.0));
    let offset = Vector::new(4.0, -20.0);
    assert_eq!(
        native_controls(&mut widget, &mut tree, &node, offset, &renderer),
        vec![(
            "Foreground".to_owned(),
            Rect::new(16.0, 50.0, 116.0, 110.0),
            vec![(
                "Foreground",
                offset,
                Rectangle::new(Point::new(20.0, 30.0), size)
            )],
        )]
    );
}

#[test]
fn modal_forwards_drop_targets_only_from_the_foreground() {
    use crate::workspace_widget::forwarding_test::{leaf, renderer};
    use cosmic::iced::{Point, Vector, advanced::clipboard::DndDestinationRectangles};
    let renderer = renderer();
    let target = Rectangle::new(Point::ORIGIN, Size::new(80.0, 40.0));
    let (background, background_visits) = leaf::<()>(Size::new(100.0, 60.0), vec![(1, target)]);
    let (foreground, foreground_visits) =
        leaf::<()>(Size::new(100.0, 60.0), vec![(2, target), (3, target)]);
    let mut widget = Element::new(ModalOverlay::new(background, foreground));
    let mut tree = Tree::new(&widget);
    let node = widget
        .as_widget_mut()
        .layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(100.0, 60.0)),
        )
        .move_to(Point::new(20.0, 30.0));
    let offset = Vector::new(4.0, -20.0);
    let mut destinations = DndDestinationRectangles::new();
    widget.as_widget().drag_destinations(
        &tree,
        Layout::new(&node).with_virtual_offset(offset),
        &renderer,
        &mut destinations,
    );
    let actual: Vec<_> = destinations
        .into_native_rectangles()
        .into_iter()
        .map(|destination| {
            (
                destination.id,
                destination.rectangle.x,
                destination.rectangle.y,
            )
        })
        .collect();
    assert_eq!(actual, vec![(3, 20.0, 30.0), (2, 20.0, 30.0)]);
    assert!(background_visits.offsets("drag").is_empty());
    assert_eq!(foreground_visits.offsets("drag"), vec![offset]);
}

#[test]
fn inspector_collapses_and_switches_between_docked_and_overlay_mounts() {
    assert_eq!(
        mount_for_width(design::WIDE_BREAKPOINT, true, true),
        Some(InspectorLayout::Docked)
    );
    assert_eq!(
        mount_for_width(design::WIDE_BREAKPOINT - 1.0, true, true),
        Some(InspectorLayout::Overlay)
    );
    assert_eq!(mount_for_width(design::WIDE_BREAKPOINT, false, true), None);
    assert_eq!(mount_for_width(design::WIDE_BREAKPOINT, true, false), None);
}

#[test]
fn modal_overlay_exposes_only_its_foreground_accessibility_tree() {
    let card = CardId::new();
    let splitter = |id, label| -> Element<'static, InspectorAction> {
        Splitter::new(
            Id::new(id),
            label,
            360.0,
            320.0,
            420.0,
            SplitterEdge::Leading,
            false,
            move |width| InspectorAction::Resize { card, width },
            || InspectorAction::ResizeFinished,
        )
        .into()
    };
    let element: Element<'_, InspectorAction> = ModalOverlay::new(
        splitter("background", "Background splitter"),
        splitter("foreground", "Foreground splitter"),
    )
    .into();
    let tree = Tree::new(&element);
    let child = || layout::Node::new(Size::new(4.0, 480.0));
    let node = layout::Node::with_children(Size::new(4.0, 480.0), vec![child(), child()]);
    let accessible =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);

    assert_eq!(accessible.root().len(), 1);
    assert_eq!(
        accessible.root()[0].node().label(),
        Some("Foreground splitter")
    );
}

/// A leaf whose overlay answers a click, so a test can tell an overlay
/// that was dropped from one that was raised but held inert.
struct Talkative;

struct TalkativeOverlay;

impl Widget<&'static str, Theme, Renderer> for Talkative {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }
    fn layout(
        &mut self,
        _tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        layout::Node::new(limits.max())
    }
    fn draw(
        &self,
        _tree: &Tree,
        _renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }
    fn overlay<'a>(
        &'a mut self,
        _tree: &'a mut Tree,
        _layout: Layout<'a>,
        _renderer: &Renderer,
        _viewport: &Rectangle,
        _translation: cosmic::iced::Vector,
    ) -> Option<overlay::Element<'a, &'static str, Theme, Renderer>> {
        Some(overlay::Element::new(Box::new(TalkativeOverlay)))
    }
}

impl overlay::Overlay<&'static str, Theme, Renderer> for TalkativeOverlay {
    fn layout(&mut self, _renderer: &Renderer, _bounds: Size) -> layout::Node {
        layout::Node::new(Size::new(16.0, 16.0))
    }
    fn draw(
        &self,
        _renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
    ) {
    }
    fn update(
        &mut self,
        _event: &Event,
        _layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, &'static str>,
    ) {
        shell.publish("background overlay took the event");
    }
}

#[test]
fn modal_overlay_paints_the_background_overlay_without_letting_it_take_input() {
    use cosmic::iced::advanced::{clipboard, renderer::Headless};
    let renderer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(Renderer::new(
            cosmic::iced::Font::default(),
            cosmic::iced::Pixels(14.0),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut element: Element<'_, &'static str> = ModalOverlay::new(
        Element::new(Talkative),
        widget::container(cosmic::iced::widget::Space::new())
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .into();
    let mut tree = Tree::new(&element);
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(400.0, 300.0)),
    );
    let viewport = Rectangle::new(cosmic::iced::Point::ORIGIN, Size::new(400.0, 300.0));
    let mut raised = element
        .as_widget_mut()
        .overlay(
            &mut tree,
            Layout::new(&node),
            &renderer,
            &viewport,
            cosmic::iced::Vector::ZERO,
        )
        .expect("the painted background keeps the overlay it raised");
    let laid_out = raised.as_overlay_mut().layout(&renderer, viewport.size());
    assert_eq!(laid_out.size(), Size::new(16.0, 16.0));

    let mut messages = Vec::new();
    raised.as_overlay_mut().update(
        &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Layout::new(&laid_out),
        mouse::Cursor::Available(cosmic::iced::Point::new(8.0, 8.0)),
        &renderer,
        &mut clipboard::Null,
        &mut Shell::new(&mut messages),
    );
    assert!(
        messages.is_empty(),
        "the obscured background must not answer input aimed at the modal"
    );
}

fn diagnostic(line: u32, severity: LspSeverity, message: &str) -> LspDiagnostic {
    LspDiagnostic::new(
        LspRange::new(LspPosition::new(line, 0), LspPosition::new(line, 4)),
        severity,
        message.to_owned(),
        None,
        None,
    )
}

fn location(target: LspTarget, coordinates: LspCoordinates) -> LspLocation {
    LspLocation {
        target,
        range: LspRange::new(LspPosition::new(7, 2), LspPosition::new(7, 9)),
        coordinates,
    }
}

/// The section a Problems or Locations pane draws `title` from.
fn lsp_section(card: CardId, lsp: &LspInspectorContext, title: &str) -> Section {
    diagnostics_section(card, &lsp.attachment.results.diagnostics)
        .into_iter()
        .chain(
            lsp.attachment
                .results
                .locations
                .as_ref()
                .map(|(kind, locations)| locations_section(card, *kind, locations)),
        )
        .find(|section| section.title == title)
        .unwrap_or_else(|| panic!("no {title:?} section for {lsp:?}"))
}

#[test]
fn a_quiet_or_healthy_language_server_has_no_problems_section() {
    assert!(!has_problems(&LspInspectorContext::default()));
    assert!(!has_problems(&LspInspectorContext {
        status: Some(LspStatus::Disabled),
        ..LspInspectorContext::default()
    }));
    for status in [LspStatus::Ready, LspStatus::Starting] {
        assert!(!has_problems(&LspInspectorContext {
            status: Some(status),
            ..LspInspectorContext::default()
        }));
    }
    assert!(has_problems(&LspInspectorContext {
        status: Some(LspStatus::Failed {
            server: "rust-analyzer".into(),
            reason: "exited".into(),
            stderr_tail: Vec::new(),
        }),
        ..LspInspectorContext::default()
    }));
}

#[test]
fn the_worst_reported_severity_tones_the_problems_count() {
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            diagnostics: vec![
                diagnostic(0, LspSeverity::Hint, "hint"),
                diagnostic(1, LspSeverity::Warning, "warning"),
                diagnostic(2, LspSeverity::Information, "info"),
            ],
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    assert_eq!(worst_severity(&lsp), Some(LspSeverity::Warning));
    assert_eq!(worst_severity(&LspInspectorContext::default()), None);
}

#[test]
fn diagnostic_inspector_bounds_previews_and_retains_shared_full_copy() {
    let card = CardId::new();
    let message = "😀".repeat(crate::lsp::DIAGNOSTIC_PREVIEW_BYTES) + " FULL MESSAGE END";
    let item = LspDiagnostic::new(
        LspRange::default(),
        LspSeverity::Error,
        message.clone(),
        Some("λ".repeat(crate::lsp::DIAGNOSTIC_PREVIEW_BYTES)),
        Some("κ".repeat(crate::lsp::DIAGNOSTIC_PREVIEW_BYTES)),
    );
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            diagnostics: vec![item.clone()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let section = lsp_section(card, &lsp, "Diagnostics");
    let fact = &section.facts[0];
    assert!(fact.value.len() <= crate::lsp::DIAGNOSTIC_PREVIEW_BYTES);
    assert!(fact.label.len() <= crate::lsp::DIAGNOSTIC_PREVIEW_BYTES);
    assert!(fact.value.contains("preview truncated"));
    assert!(!fact.value.contains("FULL MESSAGE END"));
    let copy = fact
        .copy_diagnostic
        .as_ref()
        .expect("explicit full-copy control");
    assert!(std::sync::Arc::ptr_eq(&copy.protocol, &item.protocol));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&copy.copy_text()).unwrap()["message"],
        message
    );
    let _view = fact_element(fact.clone());
}

#[test]
fn an_activatable_fact_carries_exactly_its_own_action() {
    let card = CardId::new();
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            diagnostics: vec![
                diagnostic(0, LspSeverity::Error, "first"),
                diagnostic(1, LspSeverity::Warning, "second"),
            ],
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    let section = lsp_section(card, &lsp, "Diagnostics");
    let facts = &section.facts;

    assert_eq!(
        facts[0].action,
        Some(InspectorAction::JumpToLspDiagnostic {
            card,
            at: LspPosition::new(0, 0)
        })
    );
    assert_eq!(
        facts[1].action,
        Some(InspectorAction::JumpToLspDiagnostic {
            card,
            at: LspPosition::new(1, 0)
        })
    );
}

fn with_status(status: LspStatus) -> LspInspectorContext {
    LspInspectorContext {
        status: Some(status),
        ..LspInspectorContext::default()
    }
}

fn typescript_missing() -> LspInspectorContext {
    with_status(LspStatus::Missing {
        server: "typescript-language-server".into(),
        program: "typescript-language-server".into(),
    })
}

#[test]
fn a_missing_server_is_one_line_naming_it_with_only_retry() {
    let card = CardId::new();
    let lsp = typescript_missing();
    assert!(has_problems(&lsp));
    let lines = status_lines(card, &lsp);
    let [line] = lines.as_slice() else {
        panic!("one fact deserves one line: {lines:?}");
    };
    assert_eq!(line.tone, StatusTone::Warning);
    // Not "isn't installed": it may be, just not on the app's PATH.
    assert_eq!(line.summary, "TypeScript language server not found");
    // The executable is code, never a pair of raw backticks.
    assert_eq!(
        line.detail,
        vec![
            Run::code("typescript-language-server"),
            Run::words(" wasn't found on PATH. Install it, or set its full path in "),
            Run::code("settings.toml"),
            Run::words(", then choose Try again."),
        ]
    );
    assert!(!line.reason.contains('`'), "{}", line.reason);
    assert!(
        line.reason
            .starts_with("typescript-language-server wasn't found")
    );
    // Restarting can't install anything; retrying after installing can.
    let action = line.action.as_ref().expect("Try again");
    assert_eq!(action.label, "Try again");
    assert_eq!(action.message, InspectorAction::RestartLanguageServer(card));
    assert!(action.name.contains("TypeScript language server"));
    // A server this app doesn't know by name is called by its identifier.
    let custom = with_status(LspStatus::Missing {
        server: "zls".into(),
        program: "zls".into(),
    });
    assert_eq!(status_lines(card, &custom)[0].summary, "zls not found");
}

#[test]
fn unfolded_details_fold_when_the_server_changes_state() {
    let mut lsp = typescript_missing();
    lsp.details_open = true;
    // The same kind of state, such as a fresh stderr tail, keeps them.
    lsp.set_status(LspStatus::Missing {
        server: "typescript-language-server".into(),
        program: "typescript-language-server".into(),
    });
    assert!(lsp.details_open);
    lsp.set_status(LspStatus::Ready);
    assert!(!lsp.details_open);
    lsp.details_open = true;
    lsp.set_status(LspStatus::Failed {
        server: "typescript-language-server".into(),
        reason: "exited".into(),
        stderr_tail: Vec::new(),
    });
    assert!(!lsp.details_open);
}

#[test]
fn a_failed_server_is_one_line_with_restart_and_keeps_its_output() {
    let card = CardId::new();
    let lsp = with_status(LspStatus::Failed {
        server: "typescript-language-server".into(),
        reason: "`tsserver` exited: initialize failed".into(),
        stderr_tail: vec!["thread panicked".into(), "at src/main.rs:1".into()],
    });
    let lines = status_lines(card, &lsp);
    let [line] = lines.as_slice() else {
        panic!("{lines:?}");
    };
    assert_eq!(line.tone, StatusTone::Error);
    // Which server stopped fits a narrow line; why is the tooltip and
    // the detail, not a tail fading after a second colon.
    assert_eq!(line.summary, "TypeScript language server stopped");
    assert_eq!(line.reason, "Tsserver exited: initialize failed");
    assert_eq!(
        line.detail,
        vec![
            Run::code("tsserver"),
            Run::words(" exited: initialize failed")
        ]
    );
    // The tail is the only evidence of why the session died.
    assert_eq!(
        line.output.as_deref(),
        Some(["thread panicked".to_owned(), "at src/main.rs:1".to_owned()].as_slice())
    );
    assert!(line.unfolds());
    assert_eq!(
        line.action.as_ref().map(|action| action.label),
        Some("Restart")
    );
    assert_eq!(
        restart_action(card, &lsp),
        Some(InspectorAction::RestartLanguageServer(card))
    );
    for open in [false, true] {
        let _view = problems_view(
            card,
            &LspInspectorContext {
                details_open: open,
                ..lsp.clone()
            },
        );
    }
}

#[test]
fn starting_and_progress_are_one_busy_line_without_an_empty_state() {
    let card = CardId::new();
    let starting = with_status(LspStatus::Starting);
    let lines = status_lines(card, &starting);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].tone, StatusTone::Busy);
    assert_eq!(lines[0].action, None);
    assert!(!lines[0].unfolds());

    // Progress says more than "starting", so it replaces that line, and
    // "no problems" would be premature while the server is working.
    for status in [LspStatus::Starting, LspStatus::Ready] {
        let lsp = LspInspectorContext {
            notice: Some(LspNotice::Progress("Indexing (40%)".into())),
            ..with_status(status)
        };
        let lines = status_lines(card, &lsp);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].summary, "Indexing (40%)");
        assert!(!says_no_problems(&lsp));
    }
}

#[test]
fn a_retry_keeps_the_section_with_a_spinner_until_the_server_settles() {
    let card = CardId::new();
    let mut lsp = typescript_missing();
    // What the application does when the user presses Retry.
    lsp.begin_retry();
    lsp.set_status(LspStatus::Starting);
    assert!(has_problems(&lsp), "the section vanished while retrying");
    let lines = status_lines(card, &lsp);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].tone, StatusTone::Busy);
    // Still missing: the line comes back where it was.
    lsp.set_status(typescript_missing().status.unwrap());
    assert!(!lsp.restarting);
    assert!(has_problems(&lsp));
    // Running: an ordinary later start draws no section.
    lsp.set_status(LspStatus::Ready);
    lsp.set_status(LspStatus::Starting);
    assert!(!has_problems(&lsp));
}

/// A server that isn't there fails again before the spinner can be seen, and
/// the same line coming back would look as if Retry did nothing.
#[test]
fn a_retry_that_fails_the_same_way_says_that_it_ran() {
    let card = CardId::new();
    let missing = || typescript_missing().status.unwrap();
    let summary = |lsp: &LspInspectorContext| status_lines(card, lsp)[0].summary.clone();
    let retry = |lsp: &mut LspInspectorContext, outcome: LspStatus| {
        lsp.begin_retry();
        lsp.set_status(LspStatus::Starting);
        lsp.set_status(outcome);
    };
    let mut lsp = typescript_missing();
    retry(&mut lsp, missing());
    assert_eq!(
        summary(&lsp),
        "Retried: TypeScript language server not found"
    );
    // The same state reported again is no other try.
    lsp.set_status(missing());
    assert_eq!(
        summary(&lsp),
        "Retried: TypeScript language server not found"
    );
    retry(&mut lsp, missing());
    assert_eq!(
        summary(&lsp),
        "Retried 2 times: TypeScript language server not found"
    );
    // The account of what to do stays as it was.
    assert_eq!(
        status_lines(card, &lsp)[0].reason,
        status_lines(card, &typescript_missing())[0].reason
    );
    // Another failure is a new line anyway, and named by its own button.
    let stopped = || LspStatus::Failed {
        server: "typescript-language-server".into(),
        reason: "exited".into(),
        stderr_tail: Vec::new(),
    };
    retry(&mut lsp, stopped());
    assert_eq!(summary(&lsp), "TypeScript language server stopped");
    retry(&mut lsp, stopped());
    assert_eq!(
        summary(&lsp),
        "Restarted: TypeScript language server stopped"
    );
    // One that ran in between failed afresh.
    retry(&mut lsp, LspStatus::Ready);
    lsp.set_status(stopped());
    assert_eq!(summary(&lsp), "TypeScript language server stopped");
}

#[test]
fn an_unusable_server_line_leads_with_its_first_sentence() {
    let card = CardId::new();
    let lsp = with_status(LspStatus::Unavailable {
        reason: "This file is already open for language tools in another pane. Close it there, then choose Try again here.".into(),
    });
    let line = &status_lines(card, &lsp)[0];
    assert_eq!(
        line.summary,
        "This file is already open for language tools in another pane"
    );
    assert!(
        line.reason.ends_with("choose Try again here."),
        "{}",
        line.reason
    );
    assert_eq!(
        line.action.as_ref().map(|action| action.label),
        Some("Try again")
    );
}

#[test]
fn an_abbreviation_does_not_end_the_first_sentence() {
    let summary = |reason: &str| {
        let lsp = with_status(LspStatus::Unavailable {
            reason: reason.into(),
        });
        status_lines(CardId::new(), &lsp)[0].summary.clone()
    };
    assert_eq!(
        summary("Name a server, e.g. zls, in the settings. Then choose Try again."),
        "Name a server, e.g. zls, in the settings"
    );
    assert_eq!(summary("Only one sentence."), "Only one sentence.");
}

#[test]
fn a_running_server_draws_nothing_but_its_empty_state() {
    let card = CardId::new();
    let ready = with_status(LspStatus::Ready);
    assert!(status_lines(card, &ready).is_empty());
    assert!(says_no_problems(&ready));
    assert!(!says_no_problems(&LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            diagnostics: vec![diagnostic(0, LspSeverity::Hint, "h")],
            ..Default::default()
        }),
        ..ready.clone()
    }));
    // What failed may be the check itself.
    assert!(!says_no_problems(&LspInspectorContext {
        notice: Some(LspNotice::Failure("Failed to discover workspace.".into())),
        ..ready
    }));
    // An unconfigured file type has no restart, line or empty state.
    let disabled = with_status(LspStatus::Disabled);
    assert_eq!(restart_action(card, &disabled), None);
    assert!(status_lines(card, &disabled).is_empty());
    assert!(!says_no_problems(&disabled));
}

#[test]
fn reasons_lose_their_backticks_to_code_runs() {
    assert_eq!(
        code_runs("`a` and `b c`"),
        vec![Run::code("a"), Run::words(" and "), Run::code("b c")]
    );
    assert_eq!(code_runs("plain"), vec![Run::words("plain")]);
    // An unpaired backtick is the server's text, kept as written.
    assert_eq!(
        code_runs("`a` and ` stray"),
        vec![Run::code("a"), Run::words(" and ` stray")]
    );
    assert_eq!(code_runs(""), Vec::<Run>::new());
    assert_eq!(sentence("the server exited"), "The server exited");
    assert_eq!(sentence("éclair"), "Éclair");
}

#[test]
fn a_long_diagnostic_list_is_bounded_and_says_what_it_withheld() {
    let card = CardId::new();
    let total = LSP_ROW_LIMIT + 5;
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            diagnostics: (0..total)
                .map(|line| {
                    diagnostic(
                        u32::try_from(line).unwrap(),
                        LspSeverity::Error,
                        &format!("problem {line}"),
                    )
                })
                .collect(),
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    let section = lsp_section(card, &lsp, "Diagnostics");
    let facts = &section.facts;

    assert_eq!(
        facts.iter().filter(|fact| fact.action.is_some()).count(),
        LSP_ROW_LIMIT,
        "the rendered rows are not bounded"
    );
    let withheld = facts.last().unwrap();
    assert_eq!(withheld.action, None);
    assert_eq!(withheld.value, "5 further diagnostics are not shown.");
}

#[test]
fn diagnostics_read_in_file_order_and_carry_their_own_position() {
    let card = CardId::new();
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            diagnostics: vec![
                diagnostic(9, LspSeverity::Warning, "later"),
                diagnostic(2, LspSeverity::Error, "earlier"),
            ],
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    let section = lsp_section(card, &lsp, "Diagnostics");
    let facts = &section.facts;

    assert_eq!(facts[0].value, "earlier");
    assert_eq!(
        facts[0].action,
        Some(InspectorAction::JumpToLspDiagnostic {
            card,
            at: LspPosition::new(2, 0)
        }),
        "a row must carry the position it displays, not a place in a list \
             the server can replace before the press arrives"
    );
    assert_eq!(facts[1].value, "later");
    assert_eq!(
        facts[1].action,
        Some(InspectorAction::JumpToLspDiagnostic {
            card,
            at: LspPosition::new(9, 0)
        })
    );
    assert!(
        facts[0].label.starts_with("Error · line 3"),
        "{:?}",
        facts[0]
    );
}

#[test]
fn a_location_outside_the_worktree_states_a_reason_instead_of_a_jump() {
    let card = CardId::new();
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            locations: Some((
                LocationKind::Definition,
                vec![location(
                    LspTarget::External {
                        path: PathBuf::from("/usr/lib/std.rs"),
                    },
                    LspCoordinates::Scalar,
                )],
            )),
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    let section = lsp_section(card, &lsp, "Definition");
    let facts = &section.facts;

    assert_eq!(facts[0].action, None, "an unopenable file offered a jump");
    assert!(facts[0].value.contains("/usr/lib/std.rs"), "{:?}", facts[0]);
    assert!(facts[0].value.contains("worktree"), "{:?}", facts[0]);
}

#[test]
fn an_unconverted_location_offers_its_line_without_claiming_a_column() {
    let card = CardId::new();
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            locations: Some((
                LocationKind::References,
                vec![
                    location(
                        LspTarget::Workspace {
                            path: PathBuf::from("/repo/src/lib.rs"),
                        },
                        LspCoordinates::Utf16,
                    ),
                    location(
                        LspTarget::Workspace {
                            path: PathBuf::from("/repo/src/main.rs"),
                        },
                        LspCoordinates::Scalar,
                    ),
                    location(
                        LspTarget::Uri {
                            uri: "jdt://contents".into(),
                        },
                        LspCoordinates::Scalar,
                    ),
                ],
            )),
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    let section = lsp_section(card, &lsp, "References");
    let facts = &section.facts;

    assert_eq!(
        facts[0].action,
        Some(InspectorAction::JumpToLspLocation {
            card,
            path: PathBuf::from("/repo/src/lib.rs"),
            at: LspPosition::new(7, 2),
            coordinates: LspCoordinates::Utf16
        }),
        "an unconverted location must still open its file, and must say so"
    );
    assert!(
        facts[0].label.contains("column resolved on open"),
        "an unconverted row must say when its column is settled: {:?}",
        facts[0]
    );
    assert!(
        !facts[0].label.contains("column 3"),
        "an unconverted row must not claim a column this editor cannot place: {:?}",
        facts[0]
    );
    assert!(
        facts[0].label.contains("line 8"),
        "a line counts the same in either coordinate space: {:?}",
        facts[0]
    );
    assert_eq!(
        facts[1].action,
        Some(InspectorAction::JumpToLspLocation {
            card,
            path: PathBuf::from("/repo/src/main.rs"),
            at: LspPosition::new(7, 2),
            coordinates: LspCoordinates::Scalar
        }),
        "a converted workspace location must stay pressable"
    );
    assert!(
        facts[1].label.contains("column 3"),
        "a converted row must name the column it can honour: {:?}",
        facts[1]
    );
    assert_eq!(facts[2].action, None, "a non-file URI offered a jump");
}

#[test]
fn a_location_list_is_bounded_like_diagnostics() {
    let card = CardId::new();
    let extra = 3;
    let lsp = LspInspectorContext {
        attachment: AttachmentState::with_results(crate::editor_assistance::Results {
            locations: Some((
                LocationKind::References,
                (0..LSP_ROW_LIMIT + extra)
                    .map(|index| {
                        location(
                            LspTarget::Workspace {
                                path: PathBuf::from(format!("/repo/src/{index}.rs")),
                            },
                            LspCoordinates::Scalar,
                        )
                    })
                    .collect(),
            )),
            ..Default::default()
        }),
        ..LspInspectorContext::default()
    };
    let section = lsp_section(card, &lsp, "References");
    let facts = &section.facts;
    assert_eq!(
        facts.iter().filter(|fact| fact.action.is_some()).count(),
        LSP_ROW_LIMIT,
        "references are not bounded"
    );
    assert_eq!(
        facts.last().unwrap().value,
        format!("{extra} further locations are not shown.")
    );
}

#[test]
fn a_failed_request_is_a_warning_line_the_header_dismisses() {
    let lsp = LspInspectorContext {
        notice: Some(LspNotice::Failure("hover request failed".into())),
        ..LspInspectorContext::default()
    };
    assert!(
        has_problems(&lsp),
        "a notice must reach the Problems section"
    );
    let lines = status_lines(CardId::new(), &lsp);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].tone, StatusTone::Warning);
    assert_eq!(lines[0].summary, "Hover request failed");
    assert_eq!(lines[0].action, None);
}
