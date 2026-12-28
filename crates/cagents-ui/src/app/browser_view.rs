//! Finding text in a browser pane's page, zooming it, and what the pane says
//! of its server.

use super::*;
use crate::pdf_viewer::PdfAction;

#[derive(Clone, Debug)]
pub enum Action {
    /// Opens the find bar, or goes back to its text if it is open.
    OpenFind,
    CloseFind,
    Query(String),
    /// Goes to the next match, or the one before.
    Next {
        back: bool,
    },
    Case,
    /// One step larger (`1`) or smaller (`-1`), or the page's own size (`0`).
    Zoom(i8),
    /// Goes on with a page that can't load more: see [`cut_off_notice`].
    LeaveCutOff,
    /// Brings the page here from another window: see [`elsewhere_notice`].
    ShowHere,
}

/// The find bar open over a page.
#[derive(Debug, Default)]
pub(super) struct Find {
    query: String,
    case_sensitive: bool,
    /// Which match is selected and how many there are, once the page has
    /// been searched.
    found: Option<(u32, u32)>,
}

impl Find {
    pub(super) fn found(&mut self, current: u32, total: u32) {
        if !self.query.is_empty() {
            self.found = Some((current, total));
        }
    }

    fn count(&self) -> String {
        match self.found {
            None => String::new(),
            Some((_, 0)) => "No matches".into(),
            Some((current, total)) => format!("{current} of {total}"),
        }
    }
}

fn input_id(card: CardId) -> widget::Id {
    card_control_id(card, "browser.find")
}

impl Cagents {
    pub(super) fn update_browser_view(&mut self, card: CardId, action: Action) -> Task<Message> {
        // None touches anything an agent has.
        if !matches!(
            action,
            Action::CloseFind | Action::LeaveCutOff | Action::ShowHere
        ) && self.browser_input_waits_for_workspace(card)
            && self.refuse_workspace_write()
        {
            return Task::none();
        }
        match action {
            Action::OpenFind => self.open_browser_find(card),
            Action::CloseFind => self.close_browser_find(card),
            Action::Query(query) => {
                let Some(find) = self.browser_find(card) else {
                    return Task::none();
                };
                // The page would go on to the next match.
                if find.query == query {
                    return Task::none();
                }
                find.query = query;
                self.search_browser_page(card, true, false)
            }
            Action::Case => {
                let Some(find) = self.browser_find(card) else {
                    return Task::none();
                };
                find.case_sensitive = !find.case_sensitive;
                let search = self.search_browser_page(card, true, false);
                Task::batch([search, self.return_to_find_field(card)])
            }
            Action::Next { back } => {
                let search = self.search_browser_page(card, !back, true);
                Task::batch([search, self.return_to_find_field(card)])
            }
            Action::LeaveCutOff => {
                if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
                    browser.cut_off = false;
                }
                Task::none()
            }
            Action::ShowHere => browser_command(
                &self.cards,
                card,
                |handle| handle.take_page(),
                &mut self.status,
            ),
            Action::Zoom(step) => {
                if let Some((generation, _)) = self.browser_pdf(card) {
                    let zoom = match step {
                        0 => PdfAction::FitWidth,
                        ..0 => PdfAction::ZoomOut,
                        1.. => PdfAction::ZoomIn,
                    };
                    return self.update_browser_document(
                        card,
                        browser_document::Action::Viewer(generation, zoom),
                    );
                }
                // What else the pane shows in its page's place isn't zoomed.
                if self.page_of(card).is_none() {
                    return Task::none();
                }
                let task = browser_command(
                    &self.cards,
                    card,
                    |handle| handle.zoom(step),
                    &mut self.status,
                );
                self.browser_toolbar_action(card, task)
            }
        }
    }

    fn browser_find(&mut self, card: CardId) -> Option<&mut Find> {
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Browser(browser)) => browser.find.as_mut(),
            _ => None,
        }
    }

    /// Browser pane `card`, if it shows its page rather than something in the
    /// page's place, and the page is here and doesn't wait on a dialog.
    fn page_of(&mut self, card: CardId) -> Option<&mut BrowserRuntime> {
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Browser(browser))
                if browser.document.is_none() && browser.dialog.is_none() && !browser.elsewhere =>
            {
                Some(browser)
            }
            _ => None,
        }
    }

    /// Puts the keyboard back in the find field after a press on one of the
    /// bar's controls, so what is typed next edits the search and Enter goes
    /// on through the matches. A control reached with Tab keeps it.
    fn return_to_find_field(&mut self, card: CardId) -> Task<Message> {
        if !self.card_holds_keyboard(card) {
            return Task::none();
        }
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Browser(browser))
                if browser.find.is_some() && browser.typing != Some(ChromeControl::Other) =>
            {
                browser.typing = Some(ChromeControl::Find);
                iced::widget::operation::focus(input_id(card))
            }
            _ => Task::none(),
        }
    }

    fn open_browser_find(&mut self, card: CardId) -> Task<Message> {
        // What the pane shows in its page's place isn't the page's text.
        let Some(browser) = self.page_of(card) else {
            return Task::none();
        };
        browser.find.get_or_insert_default();
        browser.typing = Some(ChromeControl::Find);
        iced::widget::operation::focus(input_id(card))
            .chain(iced::widget::operation::select_all(input_id(card)))
    }

    fn close_browser_find(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        if browser.find.take().is_none() {
            return Task::none();
        }
        // A control's focus goes with it, so the page takes the keyboard
        // back, with the match it was on selected. Closing from one of the
        // bar's own buttons leaves `Other` until the next frame unless it is
        // cleared here; the address bar keeps its own focus.
        if matches!(
            browser.typing,
            Some(ChromeControl::Find | ChromeControl::Other)
        ) {
            browser.typing = None;
        }
        browser_command(
            &self.cards,
            card,
            |handle| handle.stop_finding(),
            &mut self.status,
        )
    }

    /// Searches the page for what the find bar says, or goes to the `next`
    /// match of it, `forward` or back.
    fn search_browser_page(&mut self, card: CardId, forward: bool, next: bool) -> Task<Message> {
        let Some(find) = self.browser_find(card) else {
            return Task::none();
        };
        if !next {
            find.found = None;
        }
        let (query, case_sensitive) = (find.query.clone(), find.case_sensitive);
        let task = browser_command(
            &self.cards,
            card,
            |handle| {
                if query.is_empty() {
                    handle.stop_finding()
                } else {
                    handle.find(query, case_sensitive, forward, next)
                }
            },
            &mut self.status,
        );
        self.browser_toolbar_action(card, task)
    }
}

/// `toolbar`, a browser pane's toolbar and find bar, telling the pane which
/// of its controls has the keyboard wherever `browser` has that wrong. The
/// page must not hear the keys a control over it takes.
pub(super) fn reports_typing<'a>(
    card: CardId,
    browser: Option<&BrowserRuntime>,
    toolbar: Element<'a, Message>,
) -> Element<'a, Message> {
    let believed = browser.map(|browser| browser.typing);
    let (address, find) = (card_control_id(card, "browser.address"), input_id(card));
    crate::interaction::focus_reported(toolbar, move |focused| {
        let control = focused.map(|focused| {
            if focused.is(&address) {
                ChromeControl::Address
            } else if focused.is(&find) {
                ChromeControl::Find
            } else {
                ChromeControl::Other
            }
        });
        (control != believed?).then_some(Message::BrowserTyping { card, control })
    })
}

/// The find bar, which takes its own row above the page: the page's native
/// surface draws over whatever the window draws on it.
pub(super) fn find_bar(card: CardId, find: &Find) -> Element<'_, Message> {
    let message = move |action| Message::BrowserView(card, action);
    let input = crate::interaction::focused_key(
        crate::ui_controls::field::search("Find in page", &find.query)
            .id(input_id(card))
            .on_input(move |query| message(Action::Query(query)))
            .width(Length::Fill),
        move |event| match event {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Escape),
                ..
            } => Some(message(Action::CloseFind)),
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modifiers,
                ..
            } => Some(message(Action::Next {
                back: modifiers.shift(),
            })),
            _ => None,
        },
    );
    widget::row::with_children(vec![
        input,
        widget::text(find.count()).into(),
        crate::interaction::tooltip(
            crate::ui_controls::field::checkbox(find.case_sensitive)
                .label("Aa")
                .name("Match case")
                .on_toggle(move |_| message(Action::Case)),
            "Match case",
        ),
        crate::ui_controls::icon_button(Icon::ChevronUp, crate::interaction::find_tips::previous())
            .on_press(message(Action::Next { back: true }))
            .into(),
        crate::ui_controls::icon_button(Icon::ChevronDown, crate::interaction::find_tips::next())
            .on_press(message(Action::Next { back: false }))
            .into(),
        crate::ui_controls::icon_button(Icon::Close, crate::interaction::find_tips::close())
            .on_press(message(Action::CloseFind))
            .into(),
    ])
    .spacing(space::XS)
    .align_y(Alignment::Center)
    .padding(space::XS)
    .into()
}

/// How large a zoomed page is, which puts it back to its own size; nothing
/// for a page at its own size.
pub(super) fn zoom_reset(card: CardId, percent: u32) -> Option<Element<'static, Message>> {
    (percent != cagents_browser::zoom::FULL).then(|| {
        crate::interaction::tooltip_above(
            crate::ui_controls::button::secondary(format!("{percent}%"))
                .name(format!("Reset zoom, {percent}%"))
                .id(card_control_id(card, "browser.zoom"))
                .on_press(Message::BrowserView(card, Action::Zoom(0))),
            crate::interaction::RichTip::new("Reset zoom")
                .shortcut(format!("{}+0", settings::ModifierNames::CURRENT.primary)),
        )
    })
}

/// Says, for as long as it shows, that the page's server couldn't be verified.
pub(super) fn unverified_mark() -> Element<'static, Message> {
    crate::interaction::tooltip_above(
        crate::design::caption("Not verified"),
        crate::interaction::RichTip::new(
            "You opened this page though its certificate can't be verified",
        ),
    )
}

/// Says that the page opens once another version of cagents lets go of the
/// browser, as while it is updated.
pub(super) fn waiting_notice() -> Element<'static, Message> {
    widget::container(crate::design::body(
        "Another version of cagents is using the browser. This page opens once you close its windows.",
    ))
    .width(Length::Fill)
    .padding([space::XS, space::S])
    .into()
}

/// Says that the page, an agent's, is in another window, and offers to bring it
/// here. It goes on there meanwhile, and as it moves.
pub(super) fn elsewhere_notice(card: CardId) -> Element<'static, Message> {
    let show = crate::ui_controls::button::primary("Show it here")
        .id(card_control_id(card, "browser.show-here"))
        .name("Show this page here")
        .on_press(Message::BrowserView(card, Action::ShowHere));
    widget::row::with_children(vec![
        crate::design::body("This page is open in another window.")
            .width(Length::Fill)
            .into(),
        show.into(),
    ])
    .align_y(Alignment::Center)
    .spacing(space::S)
    .padding([space::XS, space::S])
    .into()
}

/// Says that the page can't load more from its server, which was let stand
/// unverified, and offers to load it again. The page waits on nothing: it
/// keeps the keyboard, and goes on as well as it can.
pub(super) fn cut_off_notice(card: CardId) -> Element<'static, Message> {
    let leave = crate::ui_controls::button::secondary("Not now")
        .id(card_control_id(card, "browser.cut-off-leave"))
        .on_press(Message::BrowserView(card, Action::LeaveCutOff));
    let reload = crate::ui_controls::button::primary("Reload")
        .id(card_control_id(card, "browser.cut-off-reload"))
        .name("Reload this page")
        .on_press(Message::BrowserReload(card));
    widget::row::with_children(vec![
        crate::design::body(
            "This page can't load more, since you went to another server on this computer.",
        )
        .width(Length::Fill)
        .into(),
        leave.into(),
        reload.into(),
    ])
    .align_y(Alignment::Center)
    .spacing(space::S)
    .padding([space::XS, space::S])
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(app: &Cagents, card: CardId) -> Option<&Find> {
        match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.find.as_ref(),
            _ => panic!("the pane has a browser"),
        }
    }

    fn report(app: &mut Cagents, card: CardId, event: crate::browser::BrowserEvent) {
        drop(app.handle_browser_event(card, event));
    }

    #[test]
    fn the_find_bar_counts_its_own_matches_and_closes_with_the_page() {
        use crate::browser::{BrowserEvent, DocumentArrival};
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        let act = |app: &mut Cagents, action| {
            drop(app.update_browser_view(card, action));
        };
        // Nothing to search with no bar open.
        act(&mut app, Action::Next { back: false });
        assert!(find(&app, card).is_none());

        act(&mut app, Action::OpenFind);
        assert_eq!(typing(&app, card), Some(ChromeControl::Find));
        act(&mut app, Action::Query("owl".into()));
        assert_eq!(find(&app, card).unwrap().count(), "");
        report(
            &mut app,
            card,
            BrowserEvent::Found {
                current: 1,
                total: 3,
            },
        );
        assert_eq!(find(&app, card).unwrap().count(), "1 of 3");
        // Stepping keeps the count until the page says the new one.
        act(&mut app, Action::Next { back: false });
        assert_eq!(find(&app, card).unwrap().count(), "1 of 3");
        report(
            &mut app,
            card,
            BrowserEvent::Found {
                current: 0,
                total: 0,
            },
        );
        assert_eq!(find(&app, card).unwrap().count(), "No matches");
        // A late count of a query since cleared isn't shown.
        act(&mut app, Action::Query(String::new()));
        report(
            &mut app,
            card,
            BrowserEvent::Found {
                current: 1,
                total: 3,
            },
        );
        assert_eq!(find(&app, card).unwrap().count(), "");

        report(
            &mut app,
            card,
            BrowserEvent::DocumentStarted {
                arrival: DocumentArrival::Other,
                unverified: false,
            },
        );
        assert!(find(&app, card).is_none());
    }

    fn typing(app: &Cagents, card: CardId) -> Option<ChromeControl> {
        match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.typing,
            _ => panic!("the pane has a browser"),
        }
    }

    #[test]
    fn the_control_with_the_keyboard_or_the_page_takes_the_typing() {
        use super::super::tests::{app_showing_a_page, draw_focused};
        let (mut app, card) = app_showing_a_page();
        let address = card_control_id(card, "browser.address");
        draw_focused(&mut app, None);
        assert_eq!(typing(&app, card), None);

        // Known at once, before a frame shows the field with the keyboard.
        drop(app.update(Message::FocusBrowserAddress(card)));
        assert_eq!(typing(&app, card), Some(ChromeControl::Address));
        draw_focused(&mut app, Some(&address));
        assert_eq!(typing(&app, card), Some(ChromeControl::Address));
        drop(app.run_workspace_command(
            workspace_widget::GlobalShortcut::FindInPane,
            keyboard::Modifiers::empty(),
        ));
        assert_eq!(typing(&app, card), Some(ChromeControl::Find));
        draw_focused(&mut app, Some(&input_id(card)));
        assert_eq!(typing(&app, card), Some(ChromeControl::Find));

        // Tab on to a button: Space there presses it, and types nothing in
        // the page.
        let button = card_control_id(card, "browser.system");
        draw_focused(&mut app, Some(&button));
        assert_eq!(typing(&app, card), Some(ChromeControl::Other));

        // Moved out of the pane's own controls by anything at all.
        draw_focused(&mut app, None);
        assert_eq!(typing(&app, card), None);
        assert!(find(&app, card).is_some(), "the bar stays open");

        // The pane given the keyboard, as on coming back from another one.
        drop(app.update_browser_view(card, Action::OpenFind));
        drop(app.focus_pane_keyboard(card));
        assert_eq!(typing(&app, card), None);
        drop(app.update_browser_view(card, Action::OpenFind));
        drop(app.update(Message::PaneWidgetFocused(card)));
        assert_eq!(typing(&app, card), None);
    }

    /// The page stays open and saved while it waits, and nothing failed.
    #[test]
    fn a_page_that_waits_for_another_version_says_so_and_stays() {
        use super::super::tests::app_showing_a_page;
        use crate::browser::BrowserEvent;
        let (mut app, card) = app_showing_a_page();
        let saved = app.card_state(card).unwrap().kind.clone();
        let waits = |app: &Cagents| match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.waiting,
            _ => panic!("the pane has a browser"),
        };
        app.status = None;
        report(&mut app, card, BrowserEvent::Waiting(true));
        assert!(waits(&app));
        assert!(app.status.is_none());
        assert_eq!(app.card_state(card).unwrap().kind, saved);
        report(&mut app, card, BrowserEvent::Waiting(false));
        assert!(!waits(&app));
    }

    /// Only its own button brings the page here: a press where it would be
    /// neither does nor takes it from its agent, and nothing searches it.
    #[test]
    fn a_page_in_another_window_says_so_and_comes_when_asked() {
        use super::super::dialog_ui::tests::key_control;
        use super::super::tests::{KeyPress, app_showing_a_page};
        use crate::browser::BrowserEvent;
        let (mut app, card) = app_showing_a_page();
        drop(app.update_browser_view(card, Action::OpenFind));
        assert!(find(&app, card).is_some());
        report(&mut app, card, BrowserEvent::Elsewhere(true));
        assert!(find(&app, card).is_none());
        assert!(app.page_of(card).is_none());
        let show = card_control_id(card, "browser.show-here");
        let enter = KeyPress::named(keyboard::key::Named::Enter).event();
        let (pressed, _) = key_control(elsewhere_notice(card), show, enter);
        assert!(
            matches!(pressed[..], [Message::BrowserView(of, Action::ShowHere)] if of == card),
            "{pressed:?}"
        );
        report(&mut app, card, BrowserEvent::Elsewhere(false));
        assert!(app.page_of(card).is_some());
    }

    #[test]
    fn a_page_that_is_cut_off_says_so_and_keeps_the_keyboard() {
        use super::super::tests::{app_showing_a_page, draw_focused};
        use super::super::{dialog_ui::tests::key_control, tests::KeyPress};
        use crate::browser::{BrowserEvent, DocumentArrival};
        let (mut app, card) = app_showing_a_page();
        app.refresh_ui.focused = true;
        let reload = card_control_id(card, "browser.cut-off-reload");
        let typing_with = |app: &mut Cagents, control| {
            draw_focused(app, control);
            typing(app, card)
        };
        assert_eq!(typing_with(&mut app, Some(&reload)), None);
        report(&mut app, card, BrowserEvent::CutOff(true));
        assert!(app.page_of(card).is_some());
        assert_eq!(typing_with(&mut app, None), None);
        // Its buttons take the page's keys only while they have the keyboard.
        assert_eq!(
            typing_with(&mut app, Some(&reload)),
            Some(ChromeControl::Other)
        );
        let enter = KeyPress::named(keyboard::key::Named::Enter).event();
        let (pressed, _) = key_control(cut_off_notice(card), reload.clone(), enter);
        assert!(
            matches!(pressed[..], [Message::BrowserReload(of)] if of == card),
            "{pressed:?}"
        );

        // It goes with the page, or when it is put off.
        let another = BrowserEvent::DocumentStarted {
            arrival: DocumentArrival::Reload,
            unverified: true,
        };
        report(&mut app, card, another);
        assert_eq!(typing_with(&mut app, Some(&reload)), None);
        report(&mut app, card, BrowserEvent::CutOff(true));
        drop(app.update_browser_view(card, Action::LeaveCutOff));
        assert_eq!(typing_with(&mut app, Some(&reload)), None);
    }

    /// The toggle that keeps the keyboard in other panes is in the page's own
    /// toolbar, where it would keep the page from hearing it.
    #[test]
    fn closing_an_inspector_over_the_page_gives_the_page_the_keyboard() {
        use super::super::tests::{app_showing_a_page, draw_focused, focused};
        let toggle = |card| card_control_id(card, "inspector.toggle");
        let address = |card| card_control_id(card, "browser.address");
        // Who has the keyboard once the inspector has slid away, when
        // `holder` has it as it does.
        let closed = |deferred: bool, holder: fn(CardId) -> widget::Id| {
            let (mut app, card) = app_showing_a_page();
            // A page outside a workspace has no inspector.
            app.active_workspace = Some("/fixture".into());
            let resize = |app: &mut Cagents, width| {
                drop(app.update(Message::Viewport {
                    generation: app.workspace_view_generation,
                    event: WorkspaceViewportEvent::Resized(width),
                }));
            };
            if deferred {
                resize(&mut app, 1200.0);
                app.open_pane_inspector_now(card);
                resize(&mut app, 600.0);
                drop(app.update(Message::TogglePaneInspector(card)));
                app.settle_pane_inspectors();
                assert!(app.pane_inspectors.is_expanded(card));
            } else {
                resize(&mut app, 600.0);
                app.open_pane_inspector_now(card);
            }
            assert_eq!(
                app.pane_inspector_layout(card),
                Some(InspectorLayout::Overlay)
            );
            drop(app.update(Message::ClosePaneInspector(card)));
            let slid =
                app.advance_pane_inspector_transitions(Instant::now() + DIALOG_TRANSITION_DURATION);
            assert_eq!(app.pane_inspector_layout(card), None);
            let hold = iced::widget::operation::focus(holder(card)).map(cosmic::Action::App);
            let now = focused(&app, hold.chain(slid));
            draw_focused(&mut app, now.as_ref());
            (app, card, now)
        };
        for deferred in [false, true] {
            let (app, card, now) = closed(deferred, toggle);
            assert_eq!(now, Some(app.card_header_widget_id(card)));
            assert_eq!(typing(&app, card), None);
            // One chosen meanwhile keeps it.
            let (app, card, now) = closed(deferred, address);
            assert_eq!(now, Some(address(card)));
            assert_eq!(typing(&app, card), Some(ChromeControl::Address));
        }
    }

    /// The palette hands the keyboard back to the pane before the command it
    /// ran moves it to the find field.
    #[test]
    fn finding_from_the_palette_types_in_the_field_alone() {
        use super::super::tests::{app_showing_a_page, draw_focused, task_focuses};
        let (mut app, card) = app_showing_a_page();
        drop(app.update_palette(palette_ui::Action::Open));
        drop(app.update_palette(palette_ui::Action::Query("Find in pane".into())));
        let ran = app.update_palette(palette_ui::Action::Submit);
        assert!(!app.palette.is_open());
        assert!(find(&app, card).is_some());
        assert_eq!(task_focuses(ran, &input_id(card)), (true, false));
        draw_focused(&mut app, Some(&input_id(card)));
        assert_eq!(typing(&app, card), Some(ChromeControl::Find));
    }

    #[test]
    fn a_control_of_the_find_bar_leaves_the_keyboard_in_its_field() {
        use super::super::tests::{task_focuses, task_focuses_from};
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        drop(app.update_browser_view(card, Action::OpenFind));
        let has_keyboard = |app: &mut Cagents, control| {
            drop(app.update(Message::BrowserTyping { card, control }));
        };
        for action in [Action::Next { back: true }, Action::Case] {
            // Clicked: the field let the keyboard go at the press, which is
            // known by the release unless both came before a redraw.
            for control in [None, Some(ChromeControl::Find)] {
                has_keyboard(&mut app, control);
                let pressed = app.update_browser_view(card, action.clone());
                assert_eq!(task_focuses(pressed, &input_id(card)), (true, false));
                assert_eq!(typing(&app, card), Some(ChromeControl::Find));
            }
            // Reached with Tab: it keeps the keyboard, to press again.
            has_keyboard(&mut app, Some(ChromeControl::Other));
            let control = widget::Id::new("the control");
            let tabbed = app.update_browser_view(card, action);
            assert_eq!(
                task_focuses_from(tabbed, &input_id(card), &control),
                (false, true)
            );
        }
    }

    #[test]
    fn closing_the_find_bar_takes_the_keyboard_from_nothing_else() {
        use super::super::tests::task_focuses;
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        drop(app.update_browser_view(card, Action::OpenFind));
        // The page moved on by itself while the palette had the keyboard.
        drop(app.update_palette(palette_ui::Action::Open));
        let closed = app.update_browser_view(card, Action::CloseFind);
        assert_eq!(task_focuses(closed, &input_id(card)), (false, true));
        assert_eq!(typing(&app, card), None, "the page types again");
    }

    #[test]
    fn enter_goes_through_the_matches_and_escape_closes_the_bar() {
        use super::super::{dialog_ui::tests::key_control, tests::KeyPress};
        let card = CardId::new();
        let bar = Find {
            query: "owl".into(),
            ..Find::default()
        };
        let pressed = |key, shift| {
            let press = KeyPress::named(key).shift(shift).event();
            key_control(find_bar(card, &bar), input_id(card), press).0
        };
        use keyboard::key::Named;
        assert!(matches!(
            pressed(Named::Enter, false)[..],
            [Message::BrowserView(_, Action::Next { back: false })]
        ));
        assert!(matches!(
            pressed(Named::Enter, true)[..],
            [Message::BrowserView(_, Action::Next { back: true })]
        ));
        let escape = pressed(Named::Escape, false);
        assert!(
            escape
                .iter()
                .any(|message| matches!(message, Message::BrowserView(_, Action::CloseFind))),
            "{escape:?}"
        );
    }

    #[test]
    fn uncaptured_escape_closes_find_and_returns_typing_to_the_page() {
        use super::super::tests::KeyPress;
        use cagents_browser::protocol::{Dialog, DialogKind};
        use keyboard::key::Named;

        for control in [Some(ChromeControl::Other), None] {
            let (mut app, card) = super::super::browser_menu::tests::app_with_page();
            drop(app.update_browser_view(card, Action::OpenFind));
            drop(app.update(Message::BrowserTyping { card, control }));
            assert_eq!(typing(&app, card), control);
            assert!(find(&app, card).is_some());

            drop(app.update(KeyPress::named(Named::Escape).message(false)));
            assert!(find(&app, card).is_none(), "control: {control:?}");
            assert_eq!(typing(&app, card), None, "control: {control:?}");
        }

        // Closing directly from a find-bar button returns typing to the page,
        // while closing from the address bar leaves its focus intact.
        for (control, expected) in [
            (Some(ChromeControl::Other), None),
            (Some(ChromeControl::Address), Some(ChromeControl::Address)),
        ] {
            let (mut app, card) = super::super::browser_menu::tests::app_with_page();
            drop(app.update_browser_view(card, Action::OpenFind));
            drop(app.update(Message::BrowserTyping { card, control }));
            drop(app.update_browser_view(card, Action::CloseFind));
            assert!(find(&app, card).is_none(), "control: {control:?}");
            assert_eq!(typing(&app, card), expected, "control: {control:?}");
        }

        // While the page waits on a dialog, uncaptured Escape does not close
        // the find bar behind it.
        let (mut app, card) = super::super::browser_menu::tests::app_with_page();
        drop(app.update_browser_view(card, Action::OpenFind));
        drop(app.browser_dialog_changed(
            card,
            Some(Dialog {
                id: 1,
                kind: DialogKind::Confirm,
                origin: Some("https://example.test".into()),
                embedder: None,
                message: "Confirm?".into(),
                again: false,
            }),
        ));
        drop(app.update(Message::BrowserTyping {
            card,
            control: Some(ChromeControl::Other),
        }));
        drop(app.update(KeyPress::named(Named::Escape).message(false)));
        assert!(find(&app, card).is_some());
        assert_eq!(typing(&app, card), Some(ChromeControl::Other));
    }
}
