//! Whether Notices shows the whole of a notice's details or the few lines it
//! cuts them to, with a control for it only where they are really cut.
//!
//! They are measured once, as Notices first shows them: the list is drawn far
//! too often to shape them each time.
use super::notice_row::{Action, Source};
use super::*;
use iced::advanced::text::{self, Paragraph as _};

type Paragraph = <cosmic::Renderer as text::Renderer>::Paragraph;

#[derive(Debug, Default)]
pub(super) struct State {
    known: Vec<Known>,
}

/// The details of a notice that Notices has shown.
#[derive(Debug)]
struct Known {
    source: Source,
    text: String,
    room: Room,
    /// The typography `cut` was measured in.
    typography: u64,
    cut: bool,
    open: bool,
}

/// What the details share their lines with, and so how wide they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Room {
    BesideDismiss,
    /// In the notice's footer, under its Dismiss.
    Footer,
}

/// The details of a notice as Notices is about to show them.
struct Shown<'a> {
    source: Source,
    /// Every notice told as this one, itself included.
    alike: Vec<Source>,
    text: Cow<'a, str>,
    room: Room,
}

impl State {
    /// Whether the details of `source` are shown whole, if they are cut
    /// otherwise.
    pub(super) fn open(&self, source: Source) -> Option<bool> {
        self.known
            .iter()
            .find(|known| known.source == source && known.cut)
            .map(|known| known.open)
    }

    /// Shows the whole details of `source`, or cuts them again: whether they
    /// are now whole.
    fn toggle(&mut self, source: Source) -> Option<bool> {
        let known = self
            .known
            .iter_mut()
            .find(|known| known.source == source && known.cut)?;
        known.open = !known.open;
        Some(known.open)
    }
}

/// The focus identity of the control that shows the details of `source`.
pub(super) fn control_id(source: Source) -> String {
    match source {
        Source::Logged(id) => format!("chrome.notices.details.{id}"),
        Source::Stop(id) => format!("chrome.notices.details.stop.{id}"),
    }
}

/// A notice's details, and the control for the rest of them where they are
/// cut: `open` as [`State::open`] says.
pub(super) fn view<'a>(
    source: Source,
    text: impl Into<Cow<'a, str>> + 'a,
    open: Option<bool>,
) -> Vec<Element<'a, Message>> {
    let shown = if open == Some(true) {
        notice_detail(text)
    } else {
        notice_surface_details(text)
    };
    let control = open.map(|open| {
        crate::ui_controls::button::quiet("Show all")
            .instead("Show less", open)
            .outdent()
            .name(if open {
                "Show less of the details"
            } else {
                "Show all of the details"
            })
            .id(widget::Id::new(control_id(source)))
            .on_press(Message::NoticeRow(Action::ToggleDetails(source)))
            .into()
    });
    std::iter::once(shown).chain(control).collect()
}

/// `content` shaped as it wraps at `width`.
fn paragraph(content: &str, width: f32, size: f32, line_height: text::LineHeight) -> Paragraph {
    Paragraph::with_text(text::Text {
        content,
        bounds: iced::Size::new(width, f32::INFINITY),
        size: iced::Pixels(size),
        line_height,
        font: cosmic::font::default(),
        align_x: text::Alignment::Default,
        align_y: iced::alignment::Vertical::Top,
        shaping: text::Shaping::default(),
        wrapping: text::Wrapping::WordOrGlyph,
        ellipsize: text::Ellipsize::None,
    })
}

fn shaped(content: &str, width: f32, size: f32, line_height: text::LineHeight) -> iced::Size {
    paragraph(content, width, size, line_height).min_bounds()
}

/// How wide Notices draws a notice's details in `room`.
fn details_width(room: Room) -> f32 {
    let list = design::with_vertical_rail(chrome_ui::NOTICES_LIST_PADDING);
    let body = design::NOTICE_POPOVER_WIDTH
        - list.left
        - list.right
        - 2.0 * space::M
        - f32::from(NOTICE_ICON_SIZE)
        - space::S;
    match room {
        Room::Footer => body,
        Room::BesideDismiss => {
            // `notice_surface_quiet_action`'s text button.
            let label = shaped(
                "Dismiss",
                f32::INFINITY,
                14.0,
                text::LineHeight::Absolute(iced::Pixels(20.0)),
            );
            body - space::S - label.width - 2.0 * f32::from(cosmic::theme::spacing().space_s)
        }
    }
}

/// Whether `notice_surface_details` leaves any of `text` out at `width`: it
/// wraps over more lines than those are held to.
fn is_cut(text: &str, width: f32) -> bool {
    paragraph(
        text,
        width,
        design::text_caption(),
        text::LineHeight::default(),
    )
    .buffer()
    .layout_runs()
    .nth(NOTICE_DETAIL_LINES)
    .is_some()
}

impl Cagents {
    fn shown_notice_details(&self) -> Vec<Shown<'_>> {
        let stops = self.stop_notices().into_iter().filter_map(|(id, notice)| {
            let source = Source::Stop(id);
            Some(Shown {
                source,
                alike: vec![source],
                text: notice.details?,
                room: Room::BesideDismiss,
            })
        });
        let logged = self.listed_notices().into_iter().filter_map(|listed| {
            let (entry, alike, room) = match listed {
                Listed::One(entry) => (
                    entry,
                    vec![Source::Logged(entry.id)],
                    if self.notice_has_footer(entry) {
                        Room::Footer
                    } else {
                        Room::BesideDismiss
                    },
                ),
                Listed::Joined(joined) => (
                    joined[0],
                    joined
                        .iter()
                        .map(|entry| Source::Logged(entry.id))
                        .collect(),
                    Room::BesideDismiss,
                ),
            };
            Some(Shown {
                source: Source::Logged(entry.id),
                alike,
                text: entry.notice.details.as_deref()?.into(),
                room,
            })
        });
        stops.chain(logged).collect()
    }

    /// Follows the details Notices shows, once an update is done. Those of a
    /// notice that says the same again stay as the reader left them, also
    /// when it is told with others of its cause; new or changed ones start
    /// cut.
    pub(super) fn settle_notice_details(&mut self) {
        if self.chrome_ui.open_popup() != Some(chrome_ui::Popup::Notices) {
            return;
        }
        let typography = design::typography_epoch();
        let mut before = std::mem::take(&mut self.chrome_ui.notice_details.known);
        let known = self
            .shown_notice_details()
            .into_iter()
            .map(|shown| {
                let measure = |text: &str| is_cut(text, details_width(shown.room));
                let kept = before.iter().position(|known| {
                    shown.alike.contains(&known.source) && known.text == shown.text
                });
                match kept.map(|index| before.swap_remove(index)) {
                    Some(known) => Known {
                        source: shown.source,
                        cut: if known.room == shown.room && known.typography == typography {
                            known.cut
                        } else {
                            measure(&known.text)
                        },
                        room: shown.room,
                        typography,
                        ..known
                    },
                    None => Known {
                        source: shown.source,
                        cut: measure(&shown.text),
                        text: shown.text.into_owned(),
                        room: shown.room,
                        typography,
                        open: false,
                    },
                }
            })
            .collect();
        self.chrome_ui.notice_details.known = known;
    }

    pub(super) fn toggle_notice_details(&mut self, source: Source) -> Task<Message> {
        match self.chrome_ui.notice_details.toggle(source) {
            // The reader reads on from here, so nothing scrolls to the
            // control, which went to the end of the text.
            Some(true) => {
                self.hold_notice_control(&control_id(source));
                Task::none()
            }
            // The text that was in view may be gone; its notice isn't.
            Some(false) => {
                self.hold_notice_control(&control_id(source));
                self.refocus_notices()
            }
            None => Task::none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        accessible_nodes, alt_tab_test_app, context_inspector_test_app, headless_renderer,
    };
    use super::*;

    const LONG: &str = "The background service refused to reopen the conversation because its \
        saved record names a worktree that is no longer there, and the copy it kept of the \
        record could not be read either: unexpected end of file at line 214, column 8, while \
        reading the list of messages that were still waiting to be sent when the window \
        closed. Nothing was removed.";

    fn failed(details: &str) -> TransientNotice {
        TransientNotice::error(Raised::Background, "Couldn't reopen “Release notes”.")
            .with_details(details)
            .with_key(NoticeKey::AccountLink)
    }

    /// `notice` in the open Notices, by itself.
    fn listed(app: &mut Cagents, notice: TransientNotice) -> Source {
        app.notices.clear();
        app.notices.record(notice);
        if app.chrome_ui.open_popup().is_none() {
            drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        }
        settle(app);
        newest(app)
    }

    /// The rest of an update, which records nothing here.
    fn settle(app: &mut Cagents) {
        drop(app.update(Message::ExpireNotices));
    }

    fn newest(app: &Cagents) -> Source {
        Source::Logged(app.notices.recent().next().unwrap().id)
    }

    fn toggle(app: &mut Cagents, source: Source) {
        drop(app.update(Message::NoticeRow(Action::ToggleDetails(source))));
    }

    /// The size `text` is drawn at in Notices, and whether a control for the
    /// rest of it is.
    fn drawn(app: &Cagents, text: &str) -> (iced::Size, bool) {
        let nodes = accessible_nodes(
            &mut app.notices_list(),
            &headless_renderer(),
            iced::Size::new(design::NOTICE_POPOVER_WIDTH, 600.0),
        );
        let size = nodes
            .iter()
            .find(|node| node.node().label() == Some(text))
            .and_then(|node| node.node().bounds())
            .map(|bounds| iced::Size::new(bounds.width() as f32, bounds.height() as f32))
            .expect("the details are drawn");
        let control = nodes.iter().any(|node| {
            matches!(
                node.node().label(),
                Some("Show all of the details" | "Show less of the details")
            )
        });
        (size, control)
    }

    /// What is measured is what is drawn, beside Dismiss and under it, so the
    /// control is there exactly where some of the text is missing.
    #[test]
    fn only_details_that_are_cut_have_a_control() {
        let mut app = context_inspector_test_app(true);
        let words: Vec<_> = LONG.split_whitespace().collect();
        let paragraphs = "one line\nand another\nand a third\na fourth\na fifth\na sixth";
        let mut seen = [0; 2];
        for (message, room) in [
            ("Couldn't reopen it.", Room::BesideDismiss),
            (
                "Couldn't reopen it. Check with `cagents daemon status`.",
                Room::Footer,
            ),
        ] {
            let texts = (1..=words.len())
                .step_by(3)
                .map(|count| words[..count].join(" "))
                .chain([paragraphs.to_owned(), format!("{paragraphs}\n{LONG}")]);
            for text in texts {
                listed(
                    &mut app,
                    TransientNotice::error(Raised::Background, message).with_details(text.as_str()),
                );
                let (size, control) = drawn(&app, &text);
                assert!(
                    (size.width - details_width(room)).abs() < 0.5,
                    "{room:?}: drawn {} wide, measured {}",
                    size.width,
                    details_width(room)
                );
                let whole = shaped(
                    &text,
                    size.width,
                    design::TEXT_CAPTION,
                    text::LineHeight::default(),
                );
                let missing = whole.height > size.height + 0.5;
                assert_eq!(control, missing, "{room:?}: {text}");
                seen[usize::from(missing)] += 1;
            }
        }
        assert!(seen[0] > 4 && seen[1] > 4, "both were seen: {seen:?}");
    }

    #[test]
    fn details_stay_whole_through_a_repeat_and_start_cut_once_changed() {
        let mut app = context_inspector_test_app(true);
        let source = listed(&mut app, failed(LONG));
        let cut = drawn(&app, LONG).0;
        toggle(&mut app, source);
        let whole = drawn(&app, LONG).0;
        assert!(whole.height > cut.height, "{whole:?} is more than {cut:?}");

        app.notices.record(failed(LONG));
        settle(&mut app);
        assert_eq!(newest(&app), source);
        assert_eq!(drawn(&app, LONG).0, whole);

        // Also with Notices closed in between.
        for _ in 0..2 {
            drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        }
        assert_eq!(drawn(&app, LONG).0, whole);

        let changed = format!("{LONG} Try again.");
        app.notices.record(failed(&changed));
        settle(&mut app);
        assert_eq!(app.chrome_ui.notice_details.open(newest(&app)), Some(false));
        // A press meant for what it replaced does nothing.
        toggle(&mut app, source);
        assert_eq!(app.chrome_ui.notice_details.open(newest(&app)), Some(false));

        let source = newest(&app);
        toggle(&mut app, source);
        toggle(&mut app, source);
        assert_eq!(app.chrome_ui.notice_details.open(newest(&app)), Some(false));
    }

    /// Failures told as one share their details, whichever came last.
    #[test]
    fn joined_details_stay_whole_when_another_of_them_repeats() {
        let mut app = context_inspector_test_app(true);
        let failure = |what: &str| {
            TransientNotice::failure(Raised::Background, format!("Couldn't save {what}."), LONG)
        };
        listed(&mut app, failure("a"));
        app.notices.record(failure("b"));
        settle(&mut app);
        let first = newest(&app);
        toggle(&mut app, first);
        app.notices.record(failure("a"));
        settle(&mut app);
        assert_ne!(newest(&app), first);
        assert_eq!(app.listed_notices().len(), 1);
        assert_eq!(app.chrome_ui.notice_details.open(newest(&app)), Some(true));
    }

    /// However long the text, the list scrolls instead of growing.
    #[test]
    fn whole_details_leave_the_popup_its_height() {
        let mut app = context_inspector_test_app(true);
        let text = [LONG; 40].join(" ");
        let source = listed(&mut app, failed(&text));
        toggle(&mut app, source);
        assert!(drawn(&app, &text).0.height > 1_000.0);
        let mut list = app.notices_list();
        let mut tree = iced::advanced::widget::Tree::new(&list);
        let node = list.as_widget_mut().layout(
            &mut tree,
            &headless_renderer(),
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(900.0, 600.0)),
        );
        assert!(node.size().height <= 408.0, "{:?}", node.size());
    }

    /// Every control under `element` by its focus identity.
    fn controls(mut element: Element<'_, Message>) -> HashSet<String> {
        use iced::advanced::widget::{Operation, Tree, operation::Focusable};
        struct Found(HashSet<String>);
        impl Operation for Found {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                _: iced::Rectangle,
                _: &mut dyn Focusable,
            ) {
                self.0.extend(id.map(ToString::to_string));
            }
        }
        let renderer = headless_renderer();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &iced::advanced::layout::Limits::new(iced::Size::ZERO, iced::Size::new(408.0, 600.0)),
        );
        let mut found = Found(HashSet::new());
        element.as_widget_mut().operate(
            &mut tree,
            iced::advanced::Layout::new(&node),
            &renderer,
            &mut found,
        );
        found.0
    }

    /// Tab reaches the way to the pane and the details' control, in the order
    /// they are drawn, and goes on from the control once it was pressed.
    #[test]
    fn tab_reaches_a_notices_details_and_its_pane() {
        let (mut app, _) = alt_tab_test_app();
        let away = app.durable.cards[2].id;
        let source = listed(
            &mut app,
            TransientNotice::error(Raised::Background, "Couldn't reconnect “zsh”.")
                .with_details(LONG)
                .with_key(NoticeKey::TerminalStart(away)),
        );
        let Source::Logged(id) = source else {
            unreachable!()
        };
        let drawn = controls(app.notices_list());
        let tab = super::super::tests::KeyPress::named(keyboard::key::Named::Tab)
            .code(keyboard::key::Code::Tab)
            .event();
        // Opens on Close, then the notice's own.
        for expected in [
            chrome_ui::notice_dismiss_id(id),
            chrome_ui::notice_open_pane_id(id),
            control_id(source),
        ] {
            drop(app.chrome_key_event(&tab));
            assert_eq!(app.focused_popup_control().as_ref(), Some(&expected));
            assert!(drawn.contains(&expected), "{expected} is drawn");
        }

        // Pressed with the pointer, while Tab was elsewhere.
        drop(app.chrome_key_event(&tab));
        for _ in 0..2 {
            toggle(&mut app, source);
            assert_eq!(app.focused_popup_control(), Some(control_id(source)));
        }
    }

    /// A stop's reason, which stands outside the log, has the same control,
    /// drawn over what the notice offers.
    #[test]
    fn a_stops_details_have_their_control_in_the_ring() {
        let source = Source::Stop(crate::model::TerminalId::new());
        let action = |id: &str| NoticeAction::new("Stop it", "Stop it", id, Message::NewTerminal);
        let content = || NoticeContent {
            severity: NoticeSeverity::Error,
            message: "“Release notes” is still running.".into(),
            note: None,
            details: Some(LONG.into()),
            actions: vec![action("stop")],
            dismiss: Some(action("dismiss")),
        };
        let ring: Vec<_> = content().focus_ids(source, Some(false)).collect();
        assert_eq!(
            ring,
            ["dismiss".to_owned(), control_id(source), "stop".into()]
        );
        let drawn = controls(content().view(source, Some(false)));
        assert!(ring.iter().all(|id| drawn.contains(id)), "{drawn:?}");
        let uncut: Vec<_> = content().focus_ids(source, None).collect();
        assert_eq!(uncut, ["dismiss", "stop"]);
    }
}
