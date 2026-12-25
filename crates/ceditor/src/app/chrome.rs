//! The window's own chrome: the tab strip in the header and the title the
//! desktop shows for the window.

use super::*;
use cagents_ui_kit::interaction::hover_hold::{HeldWidth, Hold};
use cagents_ui_kit::tab_strip as strip;

/// The width a tab takes while the strip has room: enough for most file
/// names in full.
const NATURAL_TAB_WIDTH: f32 = 184.0;
/// Below this width a tab shows its close control only while it is active
/// or under the pointer, giving that room to its title the rest of the
/// time, as the cagents window's tabs do; a middle click closes any tab.
const CLOSABLE_TAB_WIDTH: f32 = 136.0;
/// The scrolling row of tabs.
const TABS_ID: &str = "ceditor.tabs";
/// The whole strip: the tabs and the new tab control pinned after them.
const TAB_STRIP_ID: &str = "ceditor.tab-strip";
const APPLICATION_NAME: &str = "ceditor";
/// Between the parts of the window title, as the cagents window has it.
const TITLE_SEPARATOR: &str = " — ";
/// Before a title another tab shares, the folders that tell them apart.
const SUFFIX_SEPARATOR: &str = " · ";

#[derive(Debug, Clone, Copy)]
pub enum TabStripEvent {
    /// The strip scrolled to this offset.
    Scrolled(f32),
    /// The header laid the strip out this wide.
    Measured(f32),
    /// The pointer came over the strip, or left it.
    Hover(bool),
    /// The pointer came over this tab.
    HoverTab(CardId),
    /// The pointer left this tab.
    UnhoverTab(CardId),
}

#[derive(Default)]
pub(super) struct WindowChrome {
    /// Where the strip is scrolled to. The scrollable only takes absolute
    /// offsets, so revealing a tab by the least movement needs to know it.
    offset: f32,
    /// How wide the header last laid the strip out, for revealing a tab and
    /// for holding the tabs' width under the pointer. The tabs themselves are
    /// sized as the strip is laid out, which this trails by a frame.
    strip_width: Option<f32>,
    /// The width the tabs shared when the pointer came over the strip: a
    /// close keeps it, so the next tab's close control comes to rest under
    /// the pointer, until the pointer leaves.
    hold: Hold<HeldWidth<CardId>>,
    /// The tab under the pointer, which shows its close control however
    /// narrow it is.
    hovered: Option<CardId>,
    /// The window title last applied.
    title: Option<String>,
}

/// What a tab shows and says about the file it holds.
struct TabLabel {
    /// The title, with the unsaved mark.
    name: String,
    /// The folders that tell the tab from another with the same title.
    suffix: Option<String>,
    /// The full path of what the tab holds, or its title for a note that
    /// has no file of the user's yet.
    tip: String,
}

/// The room the tabs share in a strip `strip` wide: all of it but the new
/// tab control after them.
fn tab_room_in(strip: f32) -> f32 {
    (strip - design::PRIMARY_CONTROL_SIZE).max(0.0)
}

impl Editor {
    pub(super) fn tab_strip_event(&mut self, event: TabStripEvent) -> Task<Message> {
        match event {
            TabStripEvent::Scrolled(offset) => self.chrome.offset = offset,
            TabStripEvent::Measured(width) => {
                let known = self.chrome.strip_width;
                if known.is_none_or(|known| (known - width).abs() >= 0.5) {
                    self.chrome.strip_width = Some(width);
                    self.renew_tab_hold();
                    // A narrower strip can leave the active tab out of view;
                    // a wider one leaves the strip where it was scrolled.
                    if known.is_none_or(|known| width < known) {
                        return self.reveal_active_tab();
                    }
                }
            }
            TabStripEvent::Hover(false) => {
                self.chrome.hold.release();
                self.chrome.hovered = None;
            }
            TabStripEvent::HoverTab(id) => self.chrome.hovered = Some(id),
            TabStripEvent::UnhoverTab(id) => {
                if self.chrome.hovered == Some(id) {
                    self.chrome.hovered = None;
                }
            }
            TabStripEvent::Hover(true) => {
                if !self.tabs_held() {
                    self.hold_tab_width();
                }
            }
        }
        Task::none()
    }

    /// While the pointer holds the strip, a hold the tabs outgrew, by a
    /// tab added or the strip narrowing, is taken again at the width they
    /// share now, so later closes still leave the tabs where they are.
    pub(super) fn renew_tab_hold(&mut self) {
        if self.chrome.hold.is_held() && !self.tabs_held() {
            self.hold_tab_width();
        }
    }

    fn hold_tab_width(&mut self) {
        let hold = HeldWidth::new(
            self.live_tab_width(),
            self.tab_room(),
            self.tabs.iter().map(|tab| tab.id),
        );
        self.chrome.hold.take(hold);
    }

    /// After the tab `id` at `index` closed: while the pointer holds the
    /// strip, the tab that slid into its place is the one under the pointer,
    /// though the pointer has not moved to say so.
    pub(super) fn tab_removed(&mut self, id: CardId, index: usize) {
        if self.chrome.hovered == Some(id) {
            self.chrome.hovered = self
                .chrome
                .hold
                .is_held()
                .then(|| self.tabs.get(index).map(|tab| tab.id))
                .flatten();
        }
    }

    #[cfg(test)]
    pub(super) fn tab_hovered(&self, id: CardId) -> bool {
        self.chrome.hovered == Some(id)
    }

    fn tabs_held(&self) -> bool {
        self.chrome
            .hold
            .get()
            .is_some_and(|hold| hold.holds(self.tab_room(), self.tabs.iter().map(|tab| &tab.id)))
    }

    /// How wide the strip was last laid out. Until the header has laid it
    /// out, that is reckoned from the window and the header's other controls.
    fn last_strip_width(&self) -> f32 {
        self.chrome
            .strip_width
            .unwrap_or(self.window_size.width - 10.0 * design::PRIMARY_CONTROL_SIZE)
    }

    /// The room the tabs share as the strip was last laid out.
    fn tab_room(&self) -> f32 {
        tab_room_in(self.last_strip_width())
    }

    /// The width every tab would take now: the natural width while they
    /// all fit, shrinking evenly as tabs are added until a legible floor,
    /// past which the strip scrolls.
    fn live_tab_width(&self) -> f32 {
        strip::shared_tab_width(self.tabs.len(), NATURAL_TAB_WIDTH, self.tab_room())
    }

    /// The width the tabs are drawn at: [`Self::live_tab_width`], unless the
    /// pointer holds the width they had.
    pub(super) fn tab_width(&self) -> f32 {
        self.tab_width_in(self.last_strip_width())
    }

    /// [`Self::tab_width`] in a strip `strip` wide.
    fn tab_width_in(&self, strip: f32) -> f32 {
        let room = tab_room_in(strip);
        let shown: Vec<CardId> = self.tabs.iter().map(|tab| tab.id).collect();
        strip::tab_width(
            self.chrome.hold.get(),
            strip::shared_tab_width(shown.len(), NATURAL_TAB_WIDTH, room),
            &shown,
            room,
        )
    }

    /// Scrolls the strip by the least amount that shows the active tab
    /// whole, and not at all when it already does.
    pub(super) fn reveal_active_tab(&self) -> Task<Message> {
        let Some(index) = self.tabs.iter().position(|tab| Some(tab.id) == self.active) else {
            return Task::none();
        };
        if self.tab_room() <= 0.0 {
            return Task::none();
        }
        let Some(offset) = strip::reveal_offset(
            index,
            self.tabs.len(),
            self.tab_width(),
            self.last_strip_width(),
            self.chrome.offset,
        ) else {
            return Task::none();
        };
        iced::widget::scrollable::scroll_to(
            widget::Id::new(TABS_ID),
            iced::widget::scrollable::AbsoluteOffset {
                x: Some(offset),
                y: None,
            },
        )
        .map(cosmic::Action::App)
    }

    /// The file or folder a tab holds, or `None` for a note not yet saved
    /// to a file of the user's.
    fn tab_path(&self, tab: &Tab) -> Option<PathBuf> {
        if self.tab_is_untitled(tab) {
            return None;
        }
        let worktree = &tab.runtime.descriptor.worktree;
        Some(
            tab.pending_file
                .as_ref()
                .map(|pending| {
                    pending
                        .canonical
                        .clone()
                        .unwrap_or_else(|| worktree.join(&pending.path))
                })
                .or_else(|| tab.owned_file.clone())
                .unwrap_or_else(|| worktree.clone()),
        )
    }

    fn tab_labels(&self) -> Vec<TabLabel> {
        let paths: Vec<Option<PathBuf>> = self.tabs.iter().map(|tab| self.tab_path(tab)).collect();
        let suffixes = title_suffixes(
            &self
                .tabs
                .iter()
                .zip(&paths)
                .map(|(tab, path)| (tab.title.as_str(), path.as_deref()))
                .collect::<Vec<_>>(),
        );
        self.tabs
            .iter()
            .zip(paths)
            .zip(suffixes)
            .map(|((tab, path), suffix)| {
                let mut name = String::new();
                if tab.runtime.is_dirty() {
                    name.push_str("• ");
                }
                name.push_str(&tab.title);
                TabLabel {
                    tip: path.map_or_else(
                        || tab.title.clone(),
                        |path| ui_controls::display_path(&path).into_owned(),
                    ),
                    name,
                    suffix,
                }
            })
            .collect()
    }

    /// What the desktop calls the window: the active file, marked while it
    /// has unsaved changes and told apart as its tab is, the folder it is
    /// in, and the application.
    pub(super) fn window_title(&self) -> String {
        let Some(index) = self.tabs.iter().position(|tab| Some(tab.id) == self.active) else {
            return APPLICATION_NAME.to_owned();
        };
        let tab = &self.tabs[index];
        let label = self.tab_labels().swap_remove(index);
        let mut title = label.name;
        if let Some(suffix) = label.suffix {
            title.push_str(SUFFIX_SEPARATOR);
            title.push_str(&suffix);
        }
        // A folder tab is already named for its folder, and a note's folder
        // is not one the user chose.
        let file = tab.owned_file.is_some() || tab.pending_file.is_some();
        if file
            && !self.tab_is_untitled(tab)
            && let Some(folder) = tab.runtime.descriptor.worktree.file_name()
        {
            title.push_str(TITLE_SEPARATOR);
            title.push_str(&folder.to_string_lossy());
        }
        title.push_str(TITLE_SEPARATOR);
        title.push_str(APPLICATION_NAME);
        title
    }

    /// Applies [`Self::window_title`] when it has changed.
    pub(super) fn sync_window_title(&mut self) -> Task<Message> {
        let title = self.window_title();
        if self.chrome.title.as_ref() == Some(&title) {
            return Task::none();
        }
        let Some(window) = self.core.main_window_id() else {
            return Task::none();
        };
        self.chrome.title = Some(title.clone());
        self.set_window_title(title, window)
    }

    pub(super) fn tab_strip(&self) -> Element<'_, Message> {
        strip::laid_out(
            widget::Id::new(TAB_STRIP_ID),
            strip::Hover {
                held: self.chrome.hold.is_held(),
                on_hover: Box::new(|over| Message::TabStrip(TabStripEvent::Hover(over))),
            },
            |width| Message::TabStrip(TabStripEvent::Measured(width)),
            |width| self.tabs_in(width),
        )
    }

    /// The tabs, and the new tab control after them, of a strip `strip` wide.
    fn tabs_in(&self, strip: f32) -> Element<'_, Message> {
        let tab_width = self.tab_width_in(strip);
        let tab_row: Vec<Element<'_, Message>> = self
            .tabs
            .iter()
            .zip(self.tab_labels())
            .map(|(tab, label)| self.tab_view(tab, label, tab_width))
            .collect();
        strip::reorderable(
            widget::Id::new(TABS_ID),
            tab_row,
            design::PRIMARY_CONTROL_SIZE,
            design::HEADER_HEIGHT,
            Some(Box::new(|viewport| {
                Message::TabStrip(TabStripEvent::Scrolled(viewport.absolute_offset().x))
            })),
            strip::Reordering {
                order: self.tabs.iter().map(|tab| tab.id).collect(),
                tab_width,
                enabled: !self.modal_open(),
                select: Box::new(Message::Select),
                dropped: Box::new(|card, before| Message::ReorderTab { card, before }),
            },
            icon_button(Icon::Plus, "New note")
                .chord(self.shortcuts.chord(EditorShortcut::NewTab))
                .on_press_maybe((!self.modal_open()).then_some(Message::NewTab))
                .id(widget::Id::new("ceditor.tabs.new"))
                .into(),
        )
    }

    fn tab_view<'a>(&'a self, tab: &'a Tab, label: TabLabel, width: f32) -> Element<'a, Message> {
        let selected = self.active == Some(tab.id);
        let icon = tab
            .pending_file
            .as_ref()
            .map(|pending| pending.canonical.as_ref().unwrap_or(&pending.path))
            .or(tab.owned_file.as_ref())
            .map_or_else(
                || cagents_ui_kit::file_icon::folder(true),
                |path| cagents_ui_kit::file_icon::icon(path),
            );
        // The suffix is what tells the tab from its namesake, so a narrow
        // tab shortens the title's middle before it cuts the suffix.
        let (text, name): (Element<'_, Message>, String) = match label.suffix {
            Some(suffix) => {
                let suffix = format!("{SUFFIX_SEPARATOR}{suffix}");
                let name = format!("{}{suffix}", label.name);
                let line = ui_controls::split_line(
                    ui_controls::fade_text(label.name).edge(ui_controls::FadeEdge::Middle),
                    ui_controls::fade_text(suffix)
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                );
                (line.into(), name)
            }
            None => (
                ui_controls::fade_text(label.name.clone())
                    .width(Length::Fill)
                    .into(),
                label.name,
            ),
        };
        let title_id = widget::Id::new(format!("ceditor.tab.{}.title", tab.id));
        let title = cagents_ui_kit::interaction::tooltip(
            cagents_ui_kit::reorder::handle(
                widget::button::custom(
                    widget::row::with_children(vec![
                        widget::container(icon).center_y(Length::Fill).into(),
                        text,
                    ])
                    .spacing(6)
                    .align_y(iced::Alignment::Center)
                    .height(Length::Fill)
                    .width(Length::Fill),
                )
                .id(title_id.clone())
                .name(name)
                .class(strip::title_style())
                .padding([0, 8])
                .width(Length::Fill)
                .height(Length::Fill)
                .on_press(Message::Select(tab.id)),
                tab.id,
            ),
            label.tip,
        );
        let mut row = vec![title];
        let hovered = self.chrome.hovered == Some(tab.id);
        if selected || hovered || width >= CLOSABLE_TAB_WIDTH {
            row.push(
                icon_button(Icon::Close, "Close tab")
                    // The shortcut closes the active tab.
                    .chord(
                        selected
                            .then(|| self.shortcuts.chord(EditorShortcut::CloseTab))
                            .flatten(),
                    )
                    .on_press_maybe((!self.modal_open()).then_some(Message::CloseTab(tab.id)))
                    .id(widget::Id::new(format!("ceditor.tab.{}.close", tab.id)))
                    .into(),
            );
        }
        let tab_view = strip::middle_click_close(
            widget::container(
                widget::row::with_children(row)
                    .align_y(iced::Alignment::Center)
                    .spacing(2)
                    .height(Length::Fill),
            )
            .width(width)
            .height(design::PRIMARY_CONTROL_SIZE)
            .class(cosmic::theme::Container::custom(move |theme| {
                strip::tab_style(theme, selected, hovered)
            })),
            Message::CloseTab(tab.id),
        );
        widget::mouse_area(strip::focus_outline(tab_view, title_id))
            .on_enter(Message::TabStrip(TabStripEvent::HoverTab(tab.id)))
            .on_exit(Message::TabStrip(TabStripEvent::UnhoverTab(tab.id)))
            .into()
    }
}

/// For each tab, given its title and the path it holds, the nearest folders
/// that tell it apart from the other tabs with the same title, such as
/// `docs` for one of two `README.md` tabs; `None` for a title no other tab
/// shares, or a tab with no path.
fn title_suffixes(tabs: &[(&str, Option<&Path>)]) -> Vec<Option<String>> {
    let mut suffixes = vec![None; tabs.len()];
    let mut groups: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, (title, path)) in tabs.iter().enumerate() {
        if path.is_some() {
            groups.entry(title).or_default().push(index);
        }
    }
    for group in groups.into_values().filter(|group| group.len() > 1) {
        // Each tab's folders, nearest first.
        let folders: Vec<Vec<String>> = group
            .iter()
            .map(|&index| {
                tabs[index]
                    .1
                    .and_then(Path::parent)
                    .map(|parent| {
                        parent
                            .components()
                            .rev()
                            .filter_map(|component| match component {
                                std::path::Component::Normal(name) => {
                                    Some(name.to_string_lossy().into_owned())
                                }
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            })
            .collect();
        let label = |folders: &[String], depth: usize| {
            let mut nearest: Vec<&str> = folders.iter().take(depth).map(String::as_str).collect();
            nearest.reverse();
            nearest.join("/")
        };
        let deepest = folders.iter().map(Vec::len).max().unwrap_or(0);
        // The fewest folders that tell every tab in the group apart; the
        // nearest alone when none do, as for one folder open twice.
        // A path open in two tabs is one place to tell apart from the rest.
        let places = folders.iter().collect::<BTreeSet<_>>().len();
        let depth = (1..=deepest)
            .find(|&depth| {
                let labels: BTreeSet<String> = folders
                    .iter()
                    .map(|folders| label(folders, depth))
                    .collect();
                labels.len() == places
            })
            .unwrap_or(1);
        for (&index, folders) in group.iter().zip(&folders) {
            let suffix = label(folders, depth);
            suffixes[index] = (!suffix.is_empty()).then_some(suffix);
        }
    }
    suffixes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suffixes(tabs: &[(&str, Option<&str>)]) -> Vec<Option<String>> {
        title_suffixes(
            &tabs
                .iter()
                .map(|(title, path)| (*title, path.map(Path::new)))
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn shared_titles_are_told_apart_by_their_nearest_distinct_folders() {
        assert_eq!(
            suffixes(&[
                ("README.md", Some("/p/README.md")),
                ("main.rs", Some("/p/src/main.rs")),
                ("README.md", Some("/p/docs/README.md")),
                ("Untitled", None),
                ("Untitled", None),
            ]),
            vec![Some("p".into()), None, Some("docs".into()), None, None],
        );
        // The parent alone is the same, so the folder above it is added.
        assert_eq!(
            suffixes(&[
                ("mod.rs", Some("/w/a/ui/mod.rs")),
                ("mod.rs", Some("/w/b/ui/mod.rs")),
                ("mod.rs", Some("/w/c/net/mod.rs")),
            ]),
            vec![
                Some("a/ui".into()),
                Some("b/ui".into()),
                Some("c/net".into()),
            ],
        );
        // Nothing tells one folder open twice apart: the nearest folder.
        assert_eq!(
            suffixes(&[("proj", Some("/w/proj")), ("proj", Some("/w/proj"))]),
            vec![Some("w".into()), Some("w".into())],
        );
        // Nor does it keep the others from being told apart.
        assert_eq!(
            suffixes(&[
                ("README.md", Some("/w/p/README.md")),
                ("README.md", Some("/w/p/README.md")),
                ("README.md", Some("/x/p/README.md")),
            ]),
            vec![Some("w/p".into()), Some("w/p".into()), Some("x/p".into())],
        );
    }
}
