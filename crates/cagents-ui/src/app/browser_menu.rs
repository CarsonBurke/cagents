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
use cosmic::cctk::sctk::reexports::protocols::xdg::shell::client::xdg_positioner::{
    Anchor, Gravity,
};
use cosmic::iced::runtime::platform_specific::wayland::popup::{SctkPopupSettings, SctkPositioner};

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
    if menu.link.is_some() {
        groups.push(vec![
            Row::Entry(Entry::OpenLink, true),
            Row::Entry(Entry::OpenLinkInSystem, true),
            Row::Entry(Entry::CopyLink, true),
        ]);
    }
    if menu.image.is_some() {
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

/// The row the keyboard moves to from `from` by `step` rows, skipping
/// dividers and rows that can't be chosen, wrapping at either end; the
/// first or last such row when nothing is highlighted yet.
pub(super) fn step(rows: &[Row], from: Option<usize>, step: isize) -> Option<usize> {
    let choosable: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| matches!(row, Row::Entry(_, true)).then_some(index))
        .collect();
    let last = choosable.len().checked_sub(1)?;
    let at = from.and_then(|from| choosable.iter().position(|index| *index == from));
    let next = match at {
        None if step < 0 => last,
        None => 0,
        Some(at) => (at as isize + step).rem_euclid(choosable.len() as isize) as usize,
    };
    Some(choosable[next])
}

/// A menu open over a page.
pub(super) struct Open {
    card: CardId,
    popup: window::Id,
    menu: ContextMenu,
    rows: Vec<Row>,
    highlight: Option<usize>,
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
    /// The menu closed with nothing chosen.
    Dismiss,
}

impl Cagents {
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
        let size = crate::ui_controls::menu_frame_size(&self.browser_menu_items(&rows, None));
        let popup = window::Id::unique();
        let (x, y) = menu.at;
        self.browser_menu.open = Some(Open {
            card,
            popup,
            menu,
            rows,
            highlight: None,
        });
        // The popup is sized in the window's surface pixels, which the
        // interface scale enlarges the menu's own pixels to.
        let scale = self.settings.ui_scale;
        let width = (size.width * scale).ceil() as u32;
        let height = (size.height * scale).ceil() as u32;
        let action = cosmic::surface::action::app_popup::<Cagents>(
            |_| Default::default(),
            move |_| SctkPopupSettings {
                parent,
                id: popup,
                positioner: SctkPositioner {
                    size: Some((width, height)),
                    size_limits: cosmic::iced::Limits::NONE
                        .min_width(1.0)
                        .min_height(1.0)
                        .max_width(width as f32)
                        .max_height(height as f32),
                    anchor_rect: iced::Rectangle {
                        x: x.round() as i32,
                        y: y.round() as i32,
                        width: 1,
                        height: 1,
                    },
                    anchor: Anchor::TopLeft,
                    gravity: Gravity::BottomRight,
                    // Slide, then flip, to stay on the output, as a native
                    // menu opened near its edge does.
                    constraint_adjustment: 15,
                    offset: (0, 0),
                    reactive: true,
                },
                parent_size: None,
                grab: false,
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

    fn browser_menu_items(
        &self,
        rows: &[Row],
        highlight: Option<usize>,
    ) -> Vec<crate::ui_controls::MenuItem<'static, Message>> {
        rows.iter()
            .enumerate()
            .map(|(index, row)| match *row {
                Row::Divider => crate::ui_controls::menu_divider(),
                Row::Entry(entry, enabled) => crate::ui_controls::menu_choice(
                    entry.label(),
                    entry.hint(),
                    enabled.then_some(Message::BrowserMenu(Action::Choose(index))),
                    highlight == Some(index),
                    enabled.then_some(Message::BrowserMenu(Action::Highlight(index))),
                ),
            })
            .collect()
    }

    /// The menu drawn in popup `popup`, while it is the open one's.
    fn browser_menu_view(&self, popup: window::Id) -> Element<'_, Message> {
        match self
            .browser_menu
            .open
            .as_ref()
            .filter(|open| open.popup == popup)
        {
            Some(open) => {
                crate::ui_controls::menu_frame(self.browser_menu_items(&open.rows, open.highlight))
            }
            None => iced::widget::Space::new().into(),
        }
    }

    /// The message that closes the menu open over `card`, if one is: for
    /// the pane's [`crate::ui_controls::menu_anchor`].
    pub(super) fn browser_menu_close(&self, card: CardId) -> Option<Message> {
        self.browser_menu
            .open
            .as_ref()
            .is_some_and(|open| open.card == card)
            .then_some(Message::BrowserMenu(Action::Dismiss))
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
    /// covered it, a document replaced it or its agent took it back.
    pub(super) fn reconcile_browser_menu(&mut self, task: Task<Message>) -> Task<Message> {
        let Some(card) = self.browser_menu.open.as_ref().map(|open| open.card) else {
            return task;
        };
        let stands = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Browser(browser)) if !browser.driven && browser.document.is_none()
        ) && !self.pane_content_inputs_blocked(card);
        if stands {
            task
        } else {
            Task::batch([task, self.close_browser_menu(ContextMenuCommand::Dismiss)])
        }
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

    /// Steers the open menu with `event`: the arrows, Home and End move the
    /// highlight, Enter or Space chooses it, and Escape closes the menu.
    /// `None` when no menu is open; every other key does nothing while one
    /// is, as in a native menu.
    pub(super) fn browser_menu_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        use keyboard::key::Named;
        let open = self.browser_menu.open.as_mut()?;
        let keyboard::Event::KeyPressed { key, .. } = event else {
            return matches!(event, keyboard::Event::KeyReleased { .. }).then(Task::none);
        };
        let moved = match key {
            keyboard::Key::Named(Named::ArrowDown) => step(&open.rows, open.highlight, 1),
            keyboard::Key::Named(Named::ArrowUp) => step(&open.rows, open.highlight, -1),
            keyboard::Key::Named(Named::Home) => step(&open.rows, None, 1),
            keyboard::Key::Named(Named::End) => step(&open.rows, None, -1),
            keyboard::Key::Named(Named::Escape) => {
                return Some(self.close_browser_menu(ContextMenuCommand::Dismiss));
            }
            keyboard::Key::Named(Named::Enter) => {
                return Some(match open.highlight {
                    Some(index) => self.update_browser_menu(Action::Choose(index)),
                    None => Task::none(),
                });
            }
            keyboard::Key::Character(text) if text.as_str() == " " => {
                return Some(match open.highlight {
                    Some(index) => self.update_browser_menu(Action::Choose(index)),
                    None => Task::none(),
                });
            }
            _ => return Some(Task::none()),
        };
        if moved.is_some() {
            open.highlight = moved;
        }
        Some(Task::none())
    }

    pub(super) fn update_browser_menu(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Highlight(index) => {
                if let Some(open) = &mut self.browser_menu.open {
                    open.highlight = Some(index);
                }
                Task::none()
            }
            Action::Dismiss => self.close_browser_menu(ContextMenuCommand::Dismiss),
            Action::Choose(index) => {
                let Some(open) = &self.browser_menu.open else {
                    return Task::none();
                };
                let Some(Row::Entry(entry, true)) = open.rows.get(index).copied() else {
                    return Task::none();
                };
                let card = open.card;
                let (link, image) = (open.menu.link.clone(), open.menu.image.clone());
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
                                    cosmic::task::message(Message::OpenBrowser(url))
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
mod tests {
    use super::*;

    fn menu() -> ContextMenu {
        ContextMenu {
            id: 1,
            at: (10.0, 20.0),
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
        assert_eq!(step(&rows, None, 1), Some(1));
        assert_eq!(step(&rows, Some(1), 1), Some(2));
        assert_eq!(step(&rows, Some(2), 1), Some(4), "over the divider");
        assert_eq!(step(&rows, Some(4), 1), Some(1), "wraps past dimmed Back");
        assert_eq!(step(&rows, None, -1), Some(4));
        assert_eq!(step(&rows, Some(1), -1), Some(4));
    }
}
