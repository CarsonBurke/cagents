//! A browser page's context menu.
//!
//! The page is a native surface that draws over everything the window draws,
//! so the menu is a surface of its own: an xdg popup the compositor places
//! above the window and its page. It takes no keyboard grab, which would take
//! the keyboard from the window and with it the page's focus and the
//! selection the menu was opened on. The window keeps the keyboard and steers
//! the menu instead, and the pane it was opened on keeps the keys from the
//! page meanwhile: see [`crate::ui_controls::menu_anchor`].
//!
//! Its copies, cuts and pastes go back to the page, which does them through
//! the system clipboard as its keys do. The rest the window does alone.

use super::*;
use crate::browser::{ContextMenu, ContextMenuCommand};
use crate::interaction::{Ends, ListStep};
use cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::{
    Anchor, Gravity,
};
use cosmic::iced::runtime::platform_specific::{
    self,
    wayland::{
        self as wayland_platform,
        popup::{self as wayland_popup, SctkPopupSettings, SctkPositioner},
    },
};

/// What the person can choose from a page's context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Back,
    Forward,
    Reload,
    OpenLink,
    OpenLinkInSystem,
    CopyLink,
    OpenImage,
    CopyImage,
    Cut,
    Copy,
    Paste,
    SelectAll,
    OpenPageInSystem,
}

impl Entry {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Back => "Back",
            Self::Forward => "Forward",
            Self::Reload => "Reload",
            Self::OpenLink => "Open link in new pane",
            Self::OpenLinkInSystem => "Open link in system browser",
            Self::CopyLink => "Copy link address",
            Self::OpenImage => "Open image in new pane",
            Self::CopyImage => "Copy image address",
            Self::Cut => "Cut",
            Self::Copy => "Copy",
            Self::Paste => "Paste",
            Self::SelectAll => "Select all",
            Self::OpenPageInSystem => "Open page in system browser",
        }
    }

    /// The chord that does the same in the page.
    fn hint(self) -> Option<&'static str> {
        match self {
            Self::Cut => Some("Ctrl+X"),
            Self::Copy => Some("Ctrl+C"),
            Self::Paste => Some("Ctrl+V"),
            Self::SelectAll => Some("Ctrl+A"),
            _ => None,
        }
    }
}

/// A row of the menu: an entry, and whether it can be chosen now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Row {
    Entry(Entry, bool),
    Divider,
}

/// The menu for what the person right-clicked, as a browser lays it out:
/// what to do with a link or an image under the pointer, then the field's
/// or selection's editing, and going back, forward or reloading only over
/// the page itself. Opening the page in the system browser ends every menu.
pub(super) fn rows(menu: &ContextMenu, can_go_back: bool, can_go_forward: bool) -> Vec<Row> {
    let mut groups: Vec<Vec<Row>> = Vec::new();
    if openable(menu.link.as_ref()).is_some() {
        groups.push(vec![
            Row::Entry(Entry::OpenLink, true),
            Row::Entry(Entry::OpenLinkInSystem, true),
            Row::Entry(Entry::CopyLink, true),
        ]);
    }
    if openable(menu.image.as_ref()).is_some() {
        groups.push(vec![
            Row::Entry(Entry::OpenImage, true),
            Row::Entry(Entry::CopyImage, true),
        ]);
    }
    if menu.editable {
        // Chromium judges Paste by its own clipboard, which is never the
        // system's, so a field always offers it.
        groups.push(vec![
            Row::Entry(Entry::Cut, menu.can_cut),
            Row::Entry(Entry::Copy, menu.can_copy),
            Row::Entry(Entry::Paste, true),
            Row::Entry(Entry::SelectAll, menu.can_select_all),
        ]);
    } else if menu.selection {
        groups.push(vec![
            Row::Entry(Entry::Copy, true),
            Row::Entry(Entry::SelectAll, menu.can_select_all),
        ]);
    }
    if groups.is_empty() {
        groups.push(vec![
            Row::Entry(Entry::Back, can_go_back),
            Row::Entry(Entry::Forward, can_go_forward),
            Row::Entry(Entry::Reload, true),
        ]);
    }
    groups.push(vec![Row::Entry(Entry::OpenPageInSystem, true)]);
    let mut rows = Vec::new();
    for group in groups {
        if !rows.is_empty() {
            rows.push(Row::Divider);
        }
        rows.extend(group);
    }
    rows
}

/// `url`, if it is an address a pane or the system browser opens as a page:
/// a web or file address, and not a script, a blob only its page can read,
/// or an address for another application, such as a mail link. Only a page
/// that is itself a file is given file addresses.
fn openable(url: Option<&Url>) -> Option<&Url> {
    url.filter(|url| matches!(url.scheme(), "http" | "https" | "file"))
}

/// The row the keyboard moves to from `from` by `step`, skipping dividers and
/// rows that can't be chosen, an arrow wrapping at either end. The menu shows
/// whole, so a page goes to an end of it.
pub(super) fn step(rows: &[Row], from: Option<usize>, step: ListStep) -> Option<usize> {
    step.target(
        from,
        rows.len(),
        Ends::Wrap,
        |index| matches!(rows[index], Row::Entry(_, true)),
        |_, _| true,
    )
}

/// Where a menu opened at `at`, in the window's surface pixels, goes: below
/// and after the point, slid and then flipped to stay on the output, as a
/// native menu opened near its edge is. `size`, when given, is the size it
/// opens at; repositioned, it keeps the size it took.
fn positioner(at: (f32, f32), size: Option<(u32, u32)>) -> SctkPositioner {
    SctkPositioner {
        size,
        anchor_rect: iced::Rectangle {
            x: at.0.round() as i32,
            y: at.1.round() as i32,
            width: 1,
            height: 1,
        },
        anchor: Anchor::TopLeft,
        gravity: Gravity::BottomRight,
        // Slide, then flip.
        constraint_adjustment: 15,
        offset: (0, 0),
        reactive: true,
        ..Default::default()
    }
}

/// A menu open over a page.
pub(super) struct Open {
    card: CardId,
    popup: window::Id,
    menu: ContextMenu,
    rows: Vec<Row>,
    highlight: Option<usize>,
    /// The interface scale the menu was placed at, and where it was last
    /// placed: the strip scrolling the page moves the menu with it.
    ui_scale: f32,
    placed_at: (f32, f32),
}

/// What the strip scrolling does to an open menu.
#[derive(Debug, PartialEq)]
enum Follow {
    Stays,
    Moves((f32, f32)),
    /// The compositor can't move a popup it shows, so the menu closes
    /// rather than stay where its page no longer is.
    Closes,
}

impl Open {
    fn items(&self) -> Vec<crate::ui_controls::MenuItem<'static, Message>> {
        let message = |action| Message::BrowserMenu {
            popup: self.popup,
            action,
        };
        self.rows
            .iter()
            .enumerate()
            .map(|(index, row)| match *row {
                Row::Divider => crate::ui_controls::menu_divider(),
                Row::Entry(entry, enabled) => crate::ui_controls::menu_choice(
                    entry.label(),
                    entry.hint(),
                    enabled.then_some(message(Action::Choose(index))),
                    enabled.then(|| crate::ui_controls::Steer {
                        // A row is known by its place, which no other row
                        // of the menu shares.
                        id: crate::ui_controls::listbox::option_id(format!(
                            "browser-menu.row.{index}"
                        )),
                        highlighted: self.highlight == Some(index),
                        on_enter: message(Action::Highlight(index)),
                        on_exit: message(Action::Unhighlight(index)),
                    }),
                ),
            })
            .collect()
    }

    /// Where the menu goes with the strip scrolled to `camera`, on a
    /// compositor that `repositions` popups or not.
    fn follow(&mut self, camera: f32, repositions: bool) -> Follow {
        let at = self.anchor(camera);
        if at == self.placed_at {
            Follow::Stays
        } else if repositions {
            self.placed_at = at;
            Follow::Moves(at)
        } else {
            Follow::Closes
        }
    }

    /// Where the menu belongs with the strip scrolled to `camera`: the
    /// point the page was opened at, moved by the scroll since the page was
    /// shown where it was opened, which a reveal may still be animating.
    fn anchor(&self, camera: f32) -> (f32, f32) {
        (
            self.menu.at.0 + self.menu.scrolled_by - camera * self.ui_scale,
            self.menu.at.1,
        )
    }
}

#[derive(Default)]
pub(super) struct State {
    open: Option<Open>,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// The row at this index was pressed, or chosen by the keyboard.
    Choose(usize),
    /// The pointer came over the row at this index.
    Highlight(usize),
    /// The pointer left the row at this index.
    Unhighlight(usize),
    /// The menu closed with nothing chosen.
    Dismiss,
}

impl Cagents {
    /// Whether a page's menu is open, on a surface of its own.
    pub(super) fn browser_menu_open(&self) -> bool {
        self.browser_menu.open.is_some()
    }

    /// Opens the menu a page asked for, in place of any open one.
    pub(super) fn open_browser_menu(&mut self, card: CardId, menu: ContextMenu) -> Task<Message> {
        let closed = self.close_browser_menu(ContextMenuCommand::Dismiss);
        let Some(CardRuntime::Browser(browser)) = self.cards.get(&card) else {
            return closed;
        };
        // A page hidden under a dialog, an inspector or a document it
        // couldn't show isn't the person's to act on, nor is an agent's.
        let parent = self.core.main_window_id();
        let (Some(parent), false) = (
            parent,
            browser.driven || browser.document.is_some() || self.pane_content_inputs_blocked(card),
        ) else {
            let _ = browser
                .handle
                .context_menu(menu.id, ContextMenuCommand::Dismiss);
            return closed;
        };
        let (can_go_back, can_go_forward) = self.browser_menu_history(card);
        let rows = rows(&menu, can_go_back, can_go_forward);
        // The popup takes the size its rows lay out at; it opens at this
        // estimate of it, in the window's surface pixels, which the
        // interface scale enlarges the menu's own pixels to.
        let scale = self.settings.ui_scale;
        let popup = window::Id::unique();
        let mut open = Open {
            card,
            popup,
            menu,
            rows,
            highlight: None,
            ui_scale: scale,
            placed_at: (0.0, 0.0),
        };
        let size = crate::ui_controls::menu_frame_size(&open.items(), scale);
        let at = open.anchor(self.workspace.camera().offset());
        open.placed_at = at;
        self.browser_menu.open = Some(open);
        let action = cosmic::surface::action::app_popup::<Cagents>(
            |_| Default::default(),
            move |_| SctkPopupSettings {
                parent,
                id: popup,
                positioner: positioner(at, Some(size)),
                parent_size: None,
                grab: false,
                takes_keyboard: false,
                close_with_children: true,
                input_zone: None,
            },
            Some(Box::new(move |app: &Cagents| {
                app.browser_menu_view(popup).map(cosmic::Action::App)
            })),
        );
        closed.chain(cosmic::surface::surface_task(action))
    }

    /// Whether the page under `card` has history to go back or forward in.
    fn browser_menu_history(&self, card: CardId) -> (bool, bool) {
        let session = self
            .browser_stand_in(card)
            .or_else(|| match &self.card_state(card)?.kind {
                CardKind::Browser(session) => Some(session),
                _ => None,
            });
        session.map_or((false, false), |session| {
            (
                session.history_index > 0,
                session.history_index.saturating_add(1) < session.history.len(),
            )
        })
    }

    /// The menu drawn in popup `popup`, while it is the open one's.
    fn browser_menu_view(&self, popup: window::Id) -> Element<'_, Message> {
        match self
            .browser_menu
            .open
            .as_ref()
            .filter(|open| open.popup == popup)
        {
            Some(open) => crate::ui_controls::menu_frame(open.items(), open.ui_scale),
            None => iced::widget::Space::new().into(),
        }
    }

    /// The message that closes the menu open over `card`, if one is: for
    /// the pane's [`crate::ui_controls::menu_anchor`].
    pub(super) fn browser_menu_close(&self, card: CardId) -> Option<Message> {
        self.browser_menu
            .open
            .as_ref()
            .filter(|open| open.card == card)
            .map(|open| Message::BrowserMenu {
                popup: open.popup,
                action: Action::Dismiss,
            })
    }

    /// Closes the open menu, if any, telling its page `command`, and takes
    /// its popup down.
    fn close_browser_menu(&mut self, command: ContextMenuCommand) -> Task<Message> {
        let Some(open) = self.browser_menu.open.take() else {
            return Task::none();
        };
        self.tell_browser_menu(&open, command);
        cosmic::surface::surface_task(cosmic::surface::action::destroy_popup(open.popup))
    }

    fn tell_browser_menu(&mut self, open: &Open, command: ContextMenuCommand) {
        if let Some(CardRuntime::Browser(browser)) = self.cards.get(&open.card)
            && let Err(error) = browser.handle.context_menu(open.menu.id, command)
        {
            tracing::debug!(%error, "could not answer a page's context menu");
        }
    }

    /// The compositor closed popup `window`: if it was the menu's, the menu
    /// is gone with nothing chosen.
    pub(super) fn browser_menu_surface_closed(&mut self, window: window::Id) -> bool {
        if self
            .browser_menu
            .open
            .as_ref()
            .is_none_or(|open| open.popup != window)
        {
            return false;
        }
        if let Some(open) = self.browser_menu.open.take() {
            self.tell_browser_menu(&open, ContextMenuCommand::Dismiss);
        }
        true
    }

    /// After an update's `task`, closes the menu once its page is no longer
    /// the person's to act on: its pane closed, a dialog or inspector
    /// covered it, a document replaced it or its agent took it back; or once
    /// the interface scale changed what the menu was placed in. The strip
    /// scrolling moves the menu with its page, or closes it where the
    /// compositor can't move a popup.
    pub(super) fn reconcile_browser_menu(&mut self, task: Task<Message>) -> Task<Message> {
        let Some(open) = self.browser_menu.open.as_ref() else {
            return task;
        };
        let card = open.card;
        let stands = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Browser(browser)) if !browser.driven && browser.document.is_none()
        ) && !self.pane_content_inputs_blocked(card)
            && open.ui_scale == self.settings.ui_scale;
        if !stands {
            return Task::batch([task, self.close_browser_menu(ContextMenuCommand::Dismiss)]);
        }
        let camera = self.workspace.camera().offset();
        let Some(open) = self.browser_menu.open.as_mut() else {
            return task;
        };
        let at = match open.follow(camera, crate::window_system::popups_reposition()) {
            Follow::Stays => return task,
            Follow::Closes => {
                return Task::batch([task, self.close_browser_menu(ContextMenuCommand::Dismiss)]);
            }
            Follow::Moves(at) => at,
        };
        let reposition = wayland_popup::Action::Reposition {
            id: open.popup,
            positioner: positioner(at, None),
        };
        Task::batch([
            task,
            cosmic::iced::runtime::task::effect(cosmic::iced::runtime::Action::PlatformSpecific(
                platform_specific::Action::Wayland(wayland_platform::Action::Popup(reposition)),
            )),
        ])
    }

    /// A new document came to `card`'s page, so its menu no longer stands
    /// for what is under it.
    pub(super) fn browser_menu_document_started(&mut self, card: CardId) -> Task<Message> {
        if self.browser_menu_close(card).is_some() {
            self.close_browser_menu(ContextMenuCommand::Dismiss)
        } else {
            Task::none()
        }
    }

    /// What menu `id` of `card`'s page was opened over is gone, as when the
    /// frame it was in loads another document. A newer menu stays.
    pub(super) fn browser_menu_gone(&mut self, card: CardId, id: u64) -> Task<Message> {
        let gone = |open: &Open| open.card == card && open.menu.id == id;
        if self.browser_menu.open.as_ref().is_some_and(gone) {
            self.close_browser_menu(ContextMenuCommand::Dismiss)
        } else {
            Task::none()
        }
    }

    /// Steers the open menu with a key press `event`: the arrows, Home,
    /// End and the page keys move the highlight, Enter or Space chooses it,
    /// and Escape closes the menu. Every other press does nothing while it is
    /// open, as in a native menu. `None` when no menu is open, and for anything
    /// but a press: a key let go of, such as a modifier held as the menu
    /// opened, is let go of for the window as ever.
    pub(super) fn browser_menu_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        use keyboard::key::Named;
        let open = self.browser_menu.open.as_mut()?;
        let keyboard::Event::KeyPressed { key, .. } = event else {
            return None;
        };
        match key {
            keyboard::Key::Named(Named::Escape) => {
                return Some(self.close_browser_menu(ContextMenuCommand::Dismiss));
            }
            // A key held from before the menu opened chooses nothing in it.
            keyboard::Key::Named(Named::Enter) => {
                return Some(self.choose_browser_menu_highlight(event));
            }
            keyboard::Key::Character(text) if text.as_str() == " " => {
                return Some(self.choose_browser_menu_highlight(event));
            }
            keyboard::Key::Named(key) => {
                if let Some(moved) = ListStep::named(*key)
                    .and_then(|pressed| step(&open.rows, open.highlight, pressed))
                {
                    open.highlight = Some(moved);
                }
            }
            _ => {}
        }
        Some(Task::none())
    }

    /// Chooses the open menu's highlighted entry with the key `event`,
    /// pressed on this menu rather than held from before it opened.
    fn choose_browser_menu_highlight(&mut self, event: &keyboard::Event) -> Task<Message> {
        let Some(open) = &self.browser_menu.open else {
            return Task::none();
        };
        let (popup, highlight) = (open.popup, open.highlight);
        let surface = held_key::Surface::BrowserMenu(popup);
        match highlight {
            Some(index) if self.input_focus.held_key.admits(event, surface) => {
                self.update_browser_menu(popup, Action::Choose(index))
            }
            _ => Task::none(),
        }
    }

    pub(super) fn update_browser_menu(
        &mut self,
        popup: window::Id,
        action: Action,
    ) -> Task<Message> {
        // Row indices and dismissals belong to the surface that emitted them.
        let Some(open) = self
            .browser_menu
            .open
            .as_mut()
            .filter(|open| open.popup == popup)
        else {
            return Task::none();
        };
        match action {
            Action::Highlight(index) => {
                open.highlight = Some(index);
                Task::none()
            }
            Action::Unhighlight(index) => {
                if open.highlight == Some(index) {
                    open.highlight = None;
                }
                Task::none()
            }
            Action::Dismiss => self.close_browser_menu(ContextMenuCommand::Dismiss),
            Action::Choose(index) => {
                let Some(Row::Entry(entry, true)) = open.rows.get(index).copied() else {
                    return Task::none();
                };
                let card = open.card;
                let (link, image) = (
                    openable(open.menu.link.as_ref()).cloned(),
                    openable(open.menu.image.as_ref()).cloned(),
                );
                let page_command = match entry {
                    Entry::Cut => ContextMenuCommand::Cut,
                    Entry::Copy => ContextMenuCommand::Copy,
                    Entry::Paste => ContextMenuCommand::Paste,
                    Entry::SelectAll => ContextMenuCommand::SelectAll,
                    _ => ContextMenuCommand::Dismiss,
                };
                let closed = self.close_browser_menu(page_command);
                let then = match entry {
                    Entry::Back => cosmic::task::message(Message::BrowserBack(card)),
                    Entry::Forward => cosmic::task::message(Message::BrowserForward(card)),
                    Entry::Reload => cosmic::task::message(Message::BrowserReload(card)),
                    Entry::OpenPageInSystem => {
                        cosmic::task::message(Message::OpenBrowserInSystem(card))
                    }
                    Entry::OpenLink | Entry::OpenImage => {
                        match if entry == Entry::OpenLink {
                            link
                        } else {
                            image
                        } {
                            // As the page's own new windows open: an agent's
                            // page opens another of its agent's.
                            Some(url) => self
                                .browser_agent_popup(card, url.clone())
                                .unwrap_or_else(|| {
                                    cosmic::task::message(Message::OpenBrowserFromPage(url))
                                }),
                            None => Task::none(),
                        }
                    }
                    Entry::OpenLinkInSystem => {
                        link.map_or_else(Task::none, |url| self.open_external_url(url))
                    }
                    Entry::CopyLink | Entry::CopyImage => {
                        match if entry == Entry::CopyLink {
                            link
                        } else {
                            image
                        } {
                            Some(url) => {
                                chat_ui::invalidate_copy_intent();
                                iced::clipboard::write(url.to_string()).map(cosmic::Action::App)
                            }
                            None => Task::none(),
                        }
                    }
                    Entry::Cut | Entry::Copy | Entry::Paste | Entry::SelectAll => Task::none(),
                };
                closed.chain(then)
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::app) fn menu() -> ContextMenu {
        ContextMenu {
            id: 1,
            at: (10.0, 20.0),
            scrolled_by: 0.0,
            link: None,
            image: None,
            selection: false,
            editable: false,
            can_copy: false,
            can_cut: false,
            can_select_all: false,
        }
    }

    fn labels(rows: &[Row]) -> Vec<(&'static str, bool)> {
        rows.iter()
            .map(|row| match row {
                Row::Entry(entry, enabled) => (entry.label(), *enabled),
                Row::Divider => ("—", false),
            })
            .collect()
    }

    #[test]
    fn the_page_itself_offers_its_history_and_the_system_browser() {
        assert_eq!(
            labels(&rows(&menu(), false, true)),
            [
                ("Back", false),
                ("Forward", true),
                ("Reload", true),
                ("—", false),
                ("Open page in system browser", true),
            ]
        );
    }

    #[test]
    fn a_link_or_image_offers_its_address_and_not_the_history() {
        let link = Url::parse("https://example.test/next").unwrap();
        let image = Url::parse("https://example.test/a.png").unwrap();
        let rows = rows(
            &ContextMenu {
                link: Some(link),
                image: Some(image),
                ..menu()
            },
            true,
            true,
        );
        assert_eq!(
            labels(&rows),
            [
                ("Open link in new pane", true),
                ("Open link in system browser", true),
                ("Copy link address", true),
                ("—", false),
                ("Open image in new pane", true),
                ("Copy image address", true),
                ("—", false),
                ("Open page in system browser", true),
            ]
        );
    }

    #[test]
    fn a_field_offers_its_editing_as_chromium_allows_it_and_always_paste() {
        let field = rows(
            &ContextMenu {
                editable: true,
                can_select_all: true,
                ..menu()
            },
            true,
            false,
        );
        assert_eq!(
            labels(&field)[..4],
            [
                ("Cut", false),
                ("Copy", false),
                ("Paste", true),
                ("Select all", true),
            ]
        );
        let selection = rows(
            &ContextMenu {
                selection: true,
                can_copy: true,
                can_select_all: true,
                ..menu()
            },
            true,
            false,
        );
        assert_eq!(
            labels(&selection),
            [
                ("Copy", true),
                ("Select all", true),
                ("—", false),
                ("Open page in system browser", true),
            ]
        );
    }

    #[test]
    fn the_keyboard_skips_dividers_and_dimmed_rows_and_wraps() {
        // Back is dimmed: Forward, Reload, then the system browser.
        let rows = rows(&menu(), false, true);
        assert_eq!(step(&rows, None, ListStep::Next), Some(1));
        assert_eq!(step(&rows, Some(1), ListStep::Next), Some(2));
        assert_eq!(
            step(&rows, Some(2), ListStep::Next),
            Some(4),
            "over the divider"
        );
        assert_eq!(
            step(&rows, Some(4), ListStep::Next),
            Some(1),
            "wraps past dimmed Back"
        );
        assert_eq!(step(&rows, None, ListStep::Previous), Some(4));
        assert_eq!(step(&rows, Some(1), ListStep::Previous), Some(4));
        assert_eq!(step(&rows, Some(2), ListStep::PageDown), Some(4));
        assert_eq!(step(&rows, Some(4), ListStep::PageDown), Some(4));
        assert_eq!(step(&rows, Some(2), ListStep::PageUp), Some(1));
        assert_eq!(step(&rows, Some(4), ListStep::First), Some(1));
        assert_eq!(step(&rows, Some(1), ListStep::Last), Some(4));
    }

    /// The test application with its focused pane a page, and the window
    /// a menu opens over.
    /// The surface of the page's menu open in `app`.
    pub(in crate::app) fn menu_surface(app: &Cagents) -> window::Id {
        app.browser_menu
            .open
            .as_ref()
            .expect("a page's menu is open")
            .popup
    }

    pub(in crate::app) fn app_with_page() -> (Cagents, CardId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        app.core.set_main_window_id(Some(window::Id::unique()));
        let card = app.workspace.focused().unwrap();
        let page = Url::parse("https://example.test/").unwrap();
        app.cards.insert(
            card,
            CardRuntime::Browser(Box::new(BrowserRuntime {
                handle: crate::browser::BrowserHandle::fixture(),
                ime: None,
                lifecycle: BrowserLifecycle::Visible,
                address: BrowserAddress::location(&page),
                typing: None,
                address_error: false,
                unverified: false,
                cut_off: false,
                cursor: None,
                load_state: None,
                title: None,
                document: None,
                find: None,
                zoom: cagents_browser::zoom::FULL,
                dialog: None,
                profile: None,
                driven: false,
                agent_connected: false,
                opener: None,
            })),
        );
        (app, card)
    }

    fn answers(app: &Cagents, card: CardId) -> Vec<(u64, ContextMenuCommand)> {
        match app.cards.get(&card) {
            Some(CardRuntime::Browser(browser)) => browser.handle.sent_context_menu_answers(),
            _ => Vec::new(),
        }
    }

    fn open_id(app: &Cagents) -> Option<u64> {
        app.browser_menu.open.as_ref().map(|open| open.menu.id)
    }

    fn press(key: keyboard::Key) -> keyboard::Event {
        keyboard::Event::KeyPressed {
            modified_key: key.clone(),
            key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }
    }

    fn named(named: keyboard::key::Named) -> keyboard::Event {
        press(keyboard::Key::Named(named))
    }

    #[test]
    fn a_new_menu_takes_the_place_of_the_open_one_which_its_page_hears_dismissed() {
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, menu()));
        assert_eq!(open_id(&app), Some(1));
        drop(app.open_browser_menu(card, ContextMenu { id: 2, ..menu() }));
        assert_eq!(open_id(&app), Some(2));
        assert_eq!(answers(&app, card), [(1, ContextMenuCommand::Dismiss)]);
    }

    #[test]
    fn queued_pointer_actions_cannot_act_on_a_replacement_menu() {
        use iced::advanced::clipboard;
        use iced::futures::{StreamExt, executor::block_on};
        use iced::runtime::user_interface::{Cache, UserInterface};
        use iced::{Event, Point, Size, mouse};
        use keyboard::key::Named;

        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(
            card,
            ContextMenu {
                link: Some(Url::parse("https://example.test/first").unwrap()),
                ..menu()
            },
        ));
        let first = menu_surface(&app);
        let mut renderer = super::super::tests::headless_renderer();
        let mut ui = UserInterface::build(
            app.browser_menu_view(first),
            Size::new(500.0, 300.0),
            Cache::default(),
            &mut renderer,
        );
        let mut queued = Vec::new();
        let pointer = Point::new(60.0, 18.0);
        ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: pointer }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(pointer),
            &mut renderer,
            &mut clipboard::Null,
            &mut queued,
        );
        ui.update(
            &[Event::Mouse(mouse::Event::CursorLeft)],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut queued,
        );
        drop(ui);
        let unhighlight = queued.pop().expect("leaving the row publishes an action");
        let choose = queued.pop().expect("clicking the row publishes an action");
        assert!(matches!(
            choose,
            Message::BrowserMenu {
                action: Action::Choose(0),
                ..
            }
        ));
        assert!(matches!(
            unhighlight,
            Message::BrowserMenu {
                action: Action::Unhighlight(0),
                ..
            }
        ));
        assert!(!queued.is_empty(), "hovering the row publishes an action");
        assert!(queued.iter().all(|message| matches!(
            message,
            Message::BrowserMenu {
                action: Action::Highlight(0),
                ..
            }
        )));
        let dismiss = app
            .browser_menu_close(card)
            .expect("the first pane's anchor can dismiss it");

        let second_link = Url::parse("https://example.test/second").unwrap();
        drop(app.open_browser_menu(
            card,
            ContextMenu {
                id: 2,
                link: Some(second_link.clone()),
                ..menu()
            },
        ));
        for highlight in queued {
            drop(app.update(highlight));
        }
        assert_eq!(app.browser_menu.open.as_ref().unwrap().highlight, None);
        drop(app.update(choose));
        drop(app.update(dismiss));
        assert_eq!(open_id(&app), Some(2));
        assert_eq!(answers(&app, card), [(1, ContextMenuCommand::Dismiss)]);

        drop(app.browser_menu_key(&named(Named::ArrowDown)));
        drop(app.update(unhighlight));
        assert_eq!(app.browser_menu.open.as_ref().unwrap().highlight, Some(0));
        let space = press(keyboard::Key::Character(" ".into()));
        let task = app
            .browser_menu_key(&space)
            .expect("the replacement handles Space");
        assert_eq!(open_id(&app), None);
        assert_eq!(answers(&app, card), [(2, ContextMenuCommand::Dismiss)]);
        let mut effects = iced::runtime::task::into_stream(task).unwrap();
        let opened = block_on(async {
            let mut urls = Vec::new();
            while let Some(effect) = effects.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    Message::OpenBrowserFromPage(url),
                )) = effect
                {
                    urls.push(url);
                }
            }
            urls
        });
        assert_eq!(opened, [second_link]);
    }

    #[test]
    fn a_page_no_longer_the_persons_closes_its_menu() {
        let changes: [(&str, fn(&mut Cagents, CardId)); 3] = [
            ("its agent took it back", |app, card| {
                if let Some(CardRuntime::Browser(browser)) = app.cards.get_mut(&card) {
                    browser.driven = true;
                }
            }),
            ("the interface scale changed", |app, _| {
                app.settings.ui_scale += 0.25;
            }),
            ("nothing", |_, _| {}),
        ];
        for (change, apply) in changes {
            let (mut app, card) = app_with_page();
            drop(app.open_browser_menu(card, menu()));
            apply(&mut app, card);
            drop(app.reconcile_browser_menu(Task::none()));
            let closed = change != "nothing";
            assert_eq!(open_id(&app).is_none(), closed, "{change}");
            assert_eq!(
                answers(&app, card),
                if closed {
                    vec![(1, ContextMenuCommand::Dismiss)]
                } else {
                    Vec::new()
                },
                "{change}"
            );
        }
        // Its pane closing takes the menu with it.
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, menu()));
        app.cards.remove(&card);
        drop(app.reconcile_browser_menu(Task::none()));
        assert_eq!(open_id(&app), None);
    }

    #[test]
    fn a_menu_follows_its_page_from_the_scroll_it_was_shown_at() {
        let (_, card) = app_with_page();
        // Opened where the page was shown with the strip scrolled 40 points,
        // at an interface scale of 1.25, before a reveal took it to 48.
        let open = Open {
            card,
            popup: window::Id::unique(),
            menu: ContextMenu {
                at: (300.0, 20.0),
                scrolled_by: 50.0,
                ..menu()
            },
            rows: Vec::new(),
            highlight: None,
            ui_scale: 1.25,
            placed_at: (0.0, 0.0),
        };
        assert_eq!(open.anchor(40.0), (300.0, 20.0));
        assert_eq!(open.anchor(48.0), (290.0, 20.0));
        assert_eq!(open.anchor(0.0), (350.0, 20.0));
    }

    #[test]
    fn a_menu_the_compositor_cant_move_closes_when_its_page_scrolls() {
        let (_, card) = app_with_page();
        let mut open = Open {
            card,
            popup: window::Id::unique(),
            menu: ContextMenu {
                at: (300.0, 20.0),
                ..menu()
            },
            rows: Vec::new(),
            highlight: None,
            ui_scale: 1.0,
            placed_at: (300.0, 20.0),
        };
        // Unscrolled, it stays either way.
        assert_eq!(open.follow(0.0, false), Follow::Stays);
        assert_eq!(open.follow(0.0, true), Follow::Stays);
        // Scrolled, it moves where popups can move, and closes elsewhere.
        assert_eq!(open.follow(10.0, false), Follow::Closes);
        assert_eq!(open.placed_at, (300.0, 20.0));
        assert_eq!(open.follow(10.0, true), Follow::Moves((290.0, 20.0)));
        assert_eq!(open.follow(10.0, true), Follow::Stays);
    }

    #[test]
    fn a_menu_whose_document_is_gone_closes_and_a_newer_one_stays() {
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, ContextMenu { id: 2, ..menu() }));
        drop(app.browser_menu_gone(card, 1));
        assert_eq!(open_id(&app), Some(2));
        drop(app.browser_menu_gone(card, 2));
        assert_eq!(open_id(&app), None);
    }

    #[test]
    fn only_the_open_menus_surface_closing_closes_it() {
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, menu()));
        assert!(!app.browser_menu_surface_closed(window::Id::unique()));
        assert_eq!(open_id(&app), Some(1));
        let popup = app.browser_menu.open.as_ref().unwrap().popup;
        assert!(app.browser_menu_surface_closed(popup));
        assert_eq!(open_id(&app), None);
        assert_eq!(answers(&app, card), [(1, ContextMenuCommand::Dismiss)]);
    }

    #[test]
    fn the_keyboard_chooses_from_the_menu_and_lets_go_of_keys_as_ever() {
        use keyboard::key::Named;
        let field = ContextMenu {
            editable: true,
            ..menu()
        };
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, menu()));
        drop(app.open_browser_menu(
            card,
            ContextMenu {
                id: 2,
                ..field.clone()
            },
        ));
        // Cut and Copy are dimmed: Down comes to Paste.
        assert!(app.browser_menu_key(&named(Named::ArrowDown)).is_some());
        assert!(
            app.browser_menu_key(&press(keyboard::Key::Character("a".into())))
                .is_some(),
            "another key does nothing while the menu is open"
        );
        let release = keyboard::Event::KeyReleased {
            key: keyboard::Key::Named(Named::Shift),
            modified_key: keyboard::Key::Named(Named::Shift),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::ShiftLeft),
            location: keyboard::Location::Left,
            modifiers: keyboard::Modifiers::empty(),
        };
        assert!(
            app.browser_menu_key(&release).is_none(),
            "a key let go of is the window's"
        );
        drop(app.browser_menu_key(&named(Named::Enter)));
        assert_eq!(open_id(&app), None);
        assert_eq!(
            answers(&app, card),
            [
                (1, ContextMenuCommand::Dismiss),
                (2, ContextMenuCommand::Paste)
            ],
        );
        assert!(app.browser_menu_key(&named(Named::Escape)).is_none());

        drop(app.open_browser_menu(card, ContextMenu { id: 3, ..field }));
        drop(app.browser_menu_key(&named(Named::Escape)));
        assert_eq!(open_id(&app), None);
        assert_eq!(answers(&app, card), [(3, ContextMenuCommand::Dismiss)]);
    }

    /// The window keeps the keyboard and steers the menu, so the menu holds
    /// a screen reader's focus as a modal and names the row the keys
    /// highlighted; its rows are menu items, each the same node when the
    /// menu is drawn again.
    #[test]
    fn the_menu_names_the_highlighted_row_to_assistive_technologies() {
        use iced_accessibility::accesskit::{NodeId, Role};
        use keyboard::key::Named;
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, menu()));
        let popup = menu_surface(&app);
        let read = |app: &Cagents| {
            super::super::tests::accessible_nodes(
                &mut app.browser_menu_view(popup),
                &crate::ui_controls::accessibility_probe::headless_renderer(),
                iced::Size::new(600.0, 600.0),
            )
        };
        let menu_node = |nodes: &[iced_accessibility::A11yNode]| {
            let menus = nodes
                .iter()
                .filter(|node| node.node().role() == Role::Menu)
                .map(|node| node.node().clone())
                .collect::<Vec<_>>();
            assert_eq!(menus.len(), 1);
            menus.into_iter().next().unwrap()
        };
        let labelled = |nodes: &[iced_accessibility::A11yNode], label: &str| {
            nodes
                .iter()
                .find(|node| {
                    node.node().role() == Role::MenuItem && node.node().label() == Some(label)
                })
                .map(|node| NodeId::from(node.id().clone()))
                .expect("the row is a menu item")
        };
        // Nothing is highlighted until a key or the pointer moves there.
        let nodes = read(&app);
        let shown = menu_node(&nodes);
        assert!(shown.is_modal());
        assert_eq!(shown.active_descendant(), None);
        assert!(
            nodes
                .iter()
                .filter(|node| node.node().role() == Role::Button)
                .count()
                == 0,
            "every row is a menu item"
        );

        // The page has no history, so Down skips the dimmed Back and
        // Forward and comes to Reload.
        drop(app.browser_menu_key(&named(Named::ArrowDown)));
        let nodes = read(&app);
        let reload = labelled(&nodes, "Reload");
        assert_eq!(menu_node(&nodes).active_descendant(), Some(reload));
        // Drawn again, the row is the same node.
        assert_eq!(labelled(&read(&app), "Reload"), reload);
        drop(app.browser_menu_key(&named(Named::End)));
        let nodes = read(&app);
        assert_eq!(
            menu_node(&nodes).active_descendant(),
            Some(labelled(&nodes, "Open page in system browser"))
        );
    }

    #[test]
    fn the_pointer_leaving_a_row_takes_its_highlight_and_no_other() {
        let (mut app, card) = app_with_page();
        drop(app.open_browser_menu(card, menu()));
        let popup = menu_surface(&app);
        let highlight = |app: &Cagents| app.browser_menu.open.as_ref().unwrap().highlight;
        drop(app.update_browser_menu(popup, Action::Highlight(2)));
        drop(app.update_browser_menu(popup, Action::Unhighlight(1)));
        assert_eq!(highlight(&app), Some(2));
        drop(app.update_browser_menu(popup, Action::Unhighlight(2)));
        assert_eq!(highlight(&app), None);
    }

    #[test]
    fn only_a_web_or_file_address_is_offered_to_open_or_copy() {
        for (address, offered) in [
            ("https://example.test/", true),
            ("http://example.test/", true),
            ("file:///tmp/page.html", true),
            ("javascript:alert(1)", false),
            ("mailto:someone@example.test", false),
            ("blob:https://example.test/0b1d", false),
        ] {
            let url = Url::parse(address).unwrap();
            let rows = rows(
                &ContextMenu {
                    link: Some(url.clone()),
                    image: Some(url),
                    ..menu()
                },
                false,
                false,
            );
            for entry in [
                Entry::OpenLink,
                Entry::CopyLink,
                Entry::OpenImage,
                Entry::CopyImage,
            ] {
                assert_eq!(
                    rows.contains(&Row::Entry(entry, true)),
                    offered,
                    "{address} {entry:?}"
                );
            }
        }
    }
}
