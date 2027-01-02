//! Editable font combobox for Settings rows, composed from the
//! shared `cagents-ui-kit` editable field, listbox, option rows, and scrolling
//! popover.

use std::collections::HashMap;

use cagents_ui_kit::{
    design::{self, space},
    interaction,
    settings_widgets::{Setting, field as setting_field},
    ui_controls::{self, Icon},
};
use cosmic::{
    Element,
    iced::{self, Length, keyboard},
    widget,
};

use super::{Action, SAME_AS_TERMINAL, TEXT_INPUT_WIDTH};
use crate::form::{SettingsDraft, SettingsField};

pub(super) const TERMINAL_FONT_UNSET: &str = "System monospace";
pub(super) const MISSING_FONT_WARNING: &str = "Not installed; using system monospace";
pub(super) const INTERFACE_FONT_UNSET: &str = "System default";
pub(super) const CHAT_FONT_UNSET: &str = "Same as the interface";
pub(super) const MISSING_TEXT_FONT_WARNING: &str = "Not installed; using another font";

const FONT_MENU_MAX_HEIGHT: f32 = 280.0;
const FONT_MENU_PAGE_ROWS: usize = 8;
const FONT_MENU_WIDTH: f32 = 280.0;

/// What a font field offers: nothing chosen, then each installed family. The
/// names stay the installed list's own.
#[derive(Debug, Clone, Copy)]
struct FontOptions<'a> {
    unset: &'static str,
    installed: &'a [String],
}

impl<'a> FontOptions<'a> {
    const fn len(self) -> usize {
        self.installed.len() + 1
    }

    /// The family option `index` sets, empty for none.
    fn value(self, index: usize) -> &'a str {
        index
            .checked_sub(1)
            .map_or("", |index| self.installed[index].as_str())
    }

    fn label(self, index: usize) -> &'a str {
        match index {
            0 => self.unset,
            _ => self.value(index),
        }
    }
}

/// Ephemeral dropdown state for the editable font comboboxes in
/// Settings. At most one font dropdown is open at a time.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontPicker {
    open: Option<OpenFontPicker>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenFontPicker {
    field: SettingsField,
    /// True once the user types into the field, filtering offered families
    /// without hijacking Enter until the user steps into the list.
    filtering: bool,
    /// Highlighted row index inside the current visible options list.
    highlighted: Option<usize>,
}

/// Interactions produced by a font combobox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontPickerAction {
    /// Toggle the dropdown open or closed from its trailing chevron button.
    Toggle(SettingsField),
    /// The text input gained focus; opens unfiltered when focused by pointer.
    Focused(SettingsField),
    /// The text input lost focus; closes when focus moved away by keyboard.
    Unfocused(SettingsField),
    /// Open the dropdown from the keyboard (`ArrowDown` / `ArrowUp`).
    Open(SettingsField),
    /// Move the active highlight within the open dropdown.
    Step {
        field: SettingsField,
        step: interaction::ListStep,
    },
    /// The pointer came over an option: the keys' row gives way to it, so
    /// one row is highlighted, and Enter takes what is typed again.
    Pointed(SettingsField),
    /// Commit the highlighted suggestion (if any) or the typed value on Enter.
    Submit { field: SettingsField, value: String },
    /// Pick a specific font family option by clicking it.
    Pick { field: SettingsField, value: String },
    /// Close the dropdown without moving focus (for example, outside click).
    Close,
    /// Dismiss the dropdown via Escape, returning focus to `opener`.
    Dismiss(widget::Id),
}

/// Where focus should go after a [`FontPicker`] transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontFocus {
    /// Focus the combobox text input directly.
    Input(widget::Id),
    /// Return keyboard focus to `opener` via [`ui_controls::return_focus`].
    Return(widget::Id),
}

/// Follow-up work for the host application after updating [`FontPicker`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontPickerEffect {
    /// A committed font family value to persist immediately.
    pub commit: Option<(SettingsField, String)>,
    /// Focus to set or restore.
    pub focus: Option<FontFocus>,
    /// Scroll the open dropdown so this visible row index is in view.
    pub reveal: Option<(SettingsField, usize)>,
}

impl FontPickerEffect {
    pub fn task<Message: Send + 'static>(&self) -> iced::Task<Message> {
        let mut tasks = Vec::new();
        if let Some(focus) = &self.focus {
            tasks.push(match focus {
                FontFocus::Input(id) => iced::widget::operation::focus(id.clone()),
                FontFocus::Return(id) => ui_controls::return_focus(id.clone()),
            });
        }
        if let Some((field, index)) = self.reveal {
            tasks.push(interaction::reveal_list_selection(
                scroll_id(field),
                index,
                design::DENSE_ROW_HEIGHT,
                design::POPOVER_ROW_GAP,
            ));
        }
        iced::Task::batch(tasks)
    }
}

impl FontPicker {
    pub const fn new() -> Self {
        Self { open: None }
    }

    /// Closes any open font dropdown.
    pub fn close(&mut self) {
        self.open = None;
    }

    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    fn is_open_for(&self, field: SettingsField) -> bool {
        self.open.as_ref().is_some_and(|open| open.field == field)
    }

    /// Opens or updates filtered suggestions when a font draft changes.
    pub fn on_draft_changed(&mut self, field: SettingsField, value: &str) {
        self.on_draft_changed_with_families(field, value, installed_fonts(field));
    }

    fn on_draft_changed_with_families(
        &mut self,
        field: SettingsField,
        value: &str,
        installed: &[String],
    ) {
        let Some(unset) = unset_label(field) else {
            return;
        };
        let options = FontOptions { unset, installed };
        let visible = visible_indices(options, value, true);
        if visible.is_empty() {
            if self.is_open_for(field) {
                self.open = None;
            }
        } else {
            self.open = Some(OpenFontPicker {
                field,
                filtering: true,
                highlighted: None,
            });
        }
    }

    /// Applies `action` against the current settings `draft`.
    pub fn update(&mut self, action: FontPickerAction, draft: &SettingsDraft) -> FontPickerEffect {
        let field = match &action {
            FontPickerAction::Toggle(field)
            | FontPickerAction::Focused(field)
            | FontPickerAction::Unfocused(field)
            | FontPickerAction::Open(field)
            | FontPickerAction::Step { field, .. }
            | FontPickerAction::Pointed(field)
            | FontPickerAction::Submit { field, .. }
            | FontPickerAction::Pick { field, .. } => Some(*field),
            FontPickerAction::Close | FontPickerAction::Dismiss(_) => None,
        };
        let (current, installed) = field.map_or(("", &[][..]), |field| {
            (draft_value(draft, field), installed_fonts(field))
        });
        self.update_with_families(action, current, installed)
    }

    fn open_all(
        &mut self,
        field: SettingsField,
        current_value: &str,
        installed: &[String],
    ) -> Option<usize> {
        let unset = unset_label(field)?;
        let options = FontOptions { unset, installed };
        let highlighted = selected_index(options, current_value);
        self.open = Some(OpenFontPicker {
            field,
            filtering: false,
            highlighted,
        });
        Some(highlighted.unwrap_or(0))
    }

    pub(super) fn update_with_families(
        &mut self,
        action: FontPickerAction,
        current_value: &str,
        installed: &[String],
    ) -> FontPickerEffect {
        match action {
            FontPickerAction::Toggle(field) => {
                if self.is_open_for(field) {
                    self.open = None;
                    return FontPickerEffect::default();
                }
                let Some(reveal) = self.open_all(field, current_value, installed) else {
                    return FontPickerEffect::default();
                };
                FontPickerEffect {
                    commit: None,
                    focus: Some(FontFocus::Input(input_id(field))),
                    reveal: Some((field, reveal)),
                }
            }
            FontPickerAction::Focused(field) => {
                if !self.is_open_for(field)
                    && interaction::pointer_pressed_last()
                    && unset_label(field).is_some()
                {
                    self.open = Some(OpenFontPicker {
                        field,
                        filtering: false,
                        highlighted: None,
                    });
                }
                FontPickerEffect::default()
            }
            FontPickerAction::Unfocused(field) => {
                if self.is_open_for(field) && !interaction::pointer_pressed_last() {
                    self.open = None;
                }
                FontPickerEffect::default()
            }
            FontPickerAction::Open(field) => FontPickerEffect {
                commit: None,
                focus: None,
                reveal: self
                    .open_all(field, current_value, installed)
                    .map(|index| (field, index)),
            },
            FontPickerAction::Step { field, step } => {
                if !self.is_open_for(field) {
                    return FontPickerEffect {
                        commit: None,
                        focus: None,
                        reveal: self
                            .open_all(field, current_value, installed)
                            .map(|index| (field, index)),
                    };
                }
                let Some(unset) = unset_label(field) else {
                    return FontPickerEffect::default();
                };
                let options = FontOptions { unset, installed };
                let open = self.open.as_mut().expect("checked open for field");
                let visible = visible_indices(options, current_value, open.filtering);
                if visible.is_empty() {
                    self.open = None;
                    return FontPickerEffect::default();
                }
                let current = open
                    .highlighted
                    .filter(|&idx| idx < visible.len())
                    .or_else(|| {
                        if open.filtering {
                            None
                        } else {
                            selected_index(options, current_value)
                                .and_then(|opt| visible.iter().position(|&idx| idx == opt))
                        }
                    });
                let next = step.target(
                    current,
                    visible.len(),
                    interaction::Ends::Stop,
                    |_| true,
                    |from, to| to.saturating_sub(from) < FONT_MENU_PAGE_ROWS,
                );
                open.highlighted = next;
                FontPickerEffect {
                    commit: None,
                    focus: None,
                    reveal: next.map(|index| (field, index)),
                }
            }
            FontPickerAction::Pointed(field) => {
                if let Some(open) = self.open.as_mut().filter(|open| open.field == field) {
                    open.highlighted = None;
                }
                FontPickerEffect::default()
            }
            FontPickerAction::Submit { field, value } => {
                let chosen = if let Some(open) =
                    self.open.as_ref().filter(|open| open.field == field)
                    && let Some(row_idx) = open.highlighted
                    && let Some(unset) = unset_label(field)
                {
                    let options = FontOptions { unset, installed };
                    let visible = visible_indices(options, &value, open.filtering);
                    visible
                        .get(row_idx)
                        .map(|&opt_idx| options.value(opt_idx).to_owned())
                } else {
                    None
                };
                self.open = None;
                FontPickerEffect {
                    commit: Some((field, chosen.unwrap_or(value))),
                    focus: None,
                    reveal: None,
                }
            }
            FontPickerAction::Pick { field, value } => {
                self.open = None;
                FontPickerEffect {
                    commit: Some((field, value)),
                    focus: None,
                    reveal: None,
                }
            }
            FontPickerAction::Close => {
                self.open = None;
                FontPickerEffect::default()
            }
            FontPickerAction::Dismiss(opener) => {
                self.open = None;
                FontPickerEffect {
                    commit: None,
                    focus: Some(FontFocus::Return(opener)),
                    reveal: None,
                }
            }
        }
    }
}

fn field_key(field: SettingsField) -> &'static str {
    match field {
        SettingsField::TerminalFontFamily => "terminal",
        SettingsField::EditorFontFamily => "editor",
        SettingsField::InterfaceFontFamily => "interface",
        SettingsField::ChatFontFamily => "chat",
        _ => "font",
    }
}

fn unset_label(field: SettingsField) -> Option<&'static str> {
    match field {
        SettingsField::TerminalFontFamily => Some(TERMINAL_FONT_UNSET),
        SettingsField::EditorFontFamily => Some(SAME_AS_TERMINAL),
        SettingsField::InterfaceFontFamily => Some(INTERFACE_FONT_UNSET),
        SettingsField::ChatFontFamily => Some(CHAT_FONT_UNSET),
        _ => None,
    }
}

fn draft_value(draft: &SettingsDraft, field: SettingsField) -> &str {
    match field {
        SettingsField::TerminalFontFamily => &draft.terminal_font_family,
        SettingsField::EditorFontFamily => &draft.editor_font_family,
        SettingsField::InterfaceFontFamily => &draft.interface_font_family,
        SettingsField::ChatFontFamily => &draft.chat_font_family,
        _ => "",
    }
}

fn input_id(field: SettingsField) -> widget::Id {
    ui_controls::listbox::option_id(format!("settings.font.{}.input", field_key(field)))
}

fn toggle_id(field: SettingsField) -> widget::Id {
    ui_controls::listbox::option_id(format!("settings.font.{}.toggle", field_key(field)))
}

fn listbox_id(field: SettingsField) -> widget::Id {
    ui_controls::listbox::option_id(format!("settings.font.{}.list", field_key(field)))
}

fn scroll_id(field: SettingsField) -> widget::Id {
    ui_controls::listbox::option_id(format!("settings.font.{}.scroll", field_key(field)))
}

fn option_id(field: SettingsField, index: usize) -> widget::Id {
    ui_controls::listbox::option_id(format!("settings.font.{}.option.{index}", field_key(field)))
}

/// Whether `field` names a font for text rather than for code and terminals.
fn sets_text(field: SettingsField) -> bool {
    matches!(
        field,
        SettingsField::InterfaceFontFamily | SettingsField::ChatFontFamily
    )
}

/// The installed families `field` offers.
fn installed_fonts(field: SettingsField) -> &'static [String] {
    if sets_text(field) {
        installed_text_fonts()
    } else {
        installed_monospace_fonts()
    }
}

fn installed_text_fonts() -> &'static [String] {
    static FAMILIES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        let fonts = cosmic::iced::advanced::graphics::text::font_system()
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let mut names: Vec<_> = fonts
            .db()
            .faces()
            .flat_map(|face| face.families.iter().map(|(name, _)| name.clone()))
            .filter(|name| !name.trim().is_empty() && name != "Iced-Icons")
            .collect();
        names.sort_by_cached_key(|name| name.to_lowercase());
        names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        names
    });
    FAMILIES.as_slice()
}

fn installed_monospace_fonts() -> &'static [String] {
    static FAMILIES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        let fonts = cosmic::iced::advanced::graphics::text::font_system()
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let mut names: Vec<_> = fonts
            .db()
            .faces()
            .flat_map(|face| {
                face.families
                    .iter()
                    .filter(|(name, _)| face.monospaced || named_monospace(name))
                    .map(|(name, _)| name.clone())
            })
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    });
    FAMILIES.as_slice()
}

/// Whether a family that does not declare itself fixed-pitch is named as one.
/// Fonts patched with extra glyphs often lose the declaration.
fn named_monospace(name: &str) -> bool {
    name.split_whitespace()
        .any(|word| ["Mono", "Monospace", "Nerd"].contains(&word))
}

fn is_installed(family: &str, installed: &[String]) -> bool {
    let family = family.trim();
    family.is_empty()
        || installed
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(family))
}

fn selected_index(options: FontOptions<'_>, family: &str) -> Option<usize> {
    let family = family.trim();
    if family.is_empty() {
        return Some(0);
    }
    (1..options.len()).find(|&index| options.value(index).eq_ignore_ascii_case(family))
}

fn visible_indices(options: FontOptions<'_>, family: &str, filtering: bool) -> Vec<usize> {
    let query = family.trim();
    if !filtering || query.is_empty() {
        return (0..options.len()).collect();
    }
    let needle = query.to_lowercase();
    (0..options.len())
        .filter(|&index| options.label(index).to_lowercase().contains(&needle))
        .collect()
}

/// An editable font combobox backed by the families installed here that suit
/// `field`.
/// `unset` is what an empty value means. Any non-empty family not present in
/// the installed list still saves, with an inline fallback warning.
pub(super) fn font_setting<'a>(
    family: &'a str,
    unset: &'static str,
    field: SettingsField,
    invalid: &'a HashMap<SettingsField, String>,
    picker: &FontPicker,
) -> Setting<'a, Action> {
    font_setting_with_families(
        family,
        unset,
        field,
        invalid,
        picker,
        installed_fonts(field),
    )
}

pub(super) fn font_setting_with_families<'a>(
    family: &'a str,
    unset: &'static str,
    field: SettingsField,
    invalid: &'a HashMap<SettingsField, String>,
    picker: &FontPicker,
    installed: &'a [String],
) -> Setting<'a, Action> {
    let options = FontOptions { unset, installed };
    let open = picker.open.as_ref().filter(|open| open.field == field);
    let visible = open
        .map(|open| visible_indices(options, family, open.filtering))
        .unwrap_or_default();
    let shown = open.is_some() && !visible.is_empty();
    let highlighted = open
        .and_then(|open| open.highlighted)
        .filter(|&idx| idx < visible.len());

    let field_input_id = input_id(field);
    let list_id = listbox_id(field);
    let active_id = if shown {
        highlighted
            .and_then(|idx| visible.get(idx))
            .map(|&opt_idx| option_id(field, opt_idx))
    } else {
        None
    };

    let error = invalid.get(&field).map(String::as_str);
    let warning = (!is_installed(family, installed)).then_some(if sets_text(field) {
        MISSING_TEXT_FONT_WARNING
    } else {
        MISSING_FONT_WARNING
    });

    let inset_y = ((design::DENSE_ROW_HEIGHT - design::line_body()) / 2.0).max(2.0);
    let mut input = ui_controls::field::text(unset, family)
        .name(field.label())
        .id(field_input_id.clone())
        .padding(iced::Padding {
            top: inset_y,
            right: design::COMPACT_CONTROL_SIZE + space::XS,
            bottom: inset_y,
            left: space::S,
        })
        .combobox_expanded(list_id.clone(), active_id, shown)
        .on_input(move |value| Action::SettingsDraftChanged { field, value })
        .on_submit(move |value| Action::FontPicker(FontPickerAction::Submit { field, value }))
        .submit_on_fresh_enter()
        .on_focus(Action::FontPicker(FontPickerAction::Focused(field)))
        .on_unfocus(Action::FontPicker(FontPickerAction::Unfocused(field)))
        .width(Length::Fixed(TEXT_INPUT_WIDTH));
    if let Some(error) = error {
        input = input.error(error);
    }

    let field_empty = family.is_empty();
    let has_highlight = highlighted.is_some();
    let field_control = interaction::focused_key(input, move |event| {
        if shown {
            if let Some(step) =
                interaction::ListStep::pressed_in_field(event, field_empty || has_highlight)
            {
                return Some(Action::FontPicker(FontPickerAction::Step { field, step }));
            }
            if matches!(
                event,
                keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }
            ) {
                return Some(Action::FontPicker(FontPickerAction::Dismiss(input_id(
                    field,
                ))));
            }
            return None;
        }
        if matches!(
            event,
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(
                    keyboard::key::Named::ArrowDown | keyboard::key::Named::ArrowUp
                ),
                modifiers,
                repeat: false,
                ..
            } if modifiers.is_empty()
        ) {
            return Some(Action::FontPicker(FontPickerAction::Open(field)));
        }
        None
    });

    let toggle = interaction::expanded(
        ui_controls::icon_button(Icon::ChevronDown, format!("Choose {}", field.label()))
            .compact()
            .tab_stop(false)
            .selected(shown)
            .id(toggle_id(field))
            .on_press(Action::FontPicker(FontPickerAction::Toggle(field))),
        shown,
    );

    let embedded_toggle = widget::container(toggle)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Right)
        .align_y(iced::alignment::Vertical::Center)
        .padding(iced::Padding::ZERO.right(2.0))
        .class(design::transparent());

    let anchor: Element<'a, Action> = iced::widget::stack([field_control, embedded_toggle.into()])
        .width(Length::Fixed(TEXT_INPUT_WIDTH))
        .into();

    let popup = shown.then(|| {
        let selected = selected_index(options, family);
        let count = visible.len();
        // An open menu can offer every font installed here: only the rows
        // near its view are built, and the one the keyboard is on, which the
        // field names as active.
        let active = highlighted.map(|row| visible[row] as u64);
        let keys = visible.iter().map(|&option| option as u64).collect();
        let rows = ui_controls::culled_column(keys, move |row| {
            let option = visible[row];
            let is_selected = selected == Some(option);
            let mut offered = ui_controls::option_row(options.label(option))
                .id(option_id(field, option))
                .selected(is_selected)
                .on_press(Action::FontPicker(FontPickerAction::Pick {
                    field,
                    value: options.value(option).to_owned(),
                }));
            if let Some(highlighted) = highlighted {
                offered = offered.highlighted(highlighted == row);
            }
            let mut pointed = widget::mouse_area(offered);
            if highlighted.is_some() {
                pointed = pointed.on_enter(Action::FontPicker(FontPickerAction::Pointed(field)));
            }
            ui_controls::listbox::option_of(pointed, is_selected, row, count)
        })
        .spacing(design::POPOVER_ROW_GAP)
        .estimate(design::DENSE_ROW_HEIGHT)
        .keep_built(active);
        let list = ui_controls::listbox::passed_by_tab(ui_controls::listbox::listbox(
            rows,
            list_id,
            field.label(),
        ));
        widget::container(ui_controls::keep_in_place(ui_controls::popover_scroll(
            list,
            scroll_id(field),
            FONT_MENU_MAX_HEIGHT,
            ui_controls::SCROLLING_FRAME,
        )))
        .width(Length::Fixed(ui_controls::scrolling_width(FONT_MENU_WIDTH)))
        .into()
    });

    let control = ui_controls::scrolling_popover(
        anchor,
        popup,
        widget::popover::Position::Bottom,
        ui_controls::Close::new(
            Action::FontPicker(FontPickerAction::Close),
            field_input_id,
            |opener| Action::FontPicker(FontPickerAction::Dismiss(opener)),
        ),
    );

    let mut setting = setting_field(field.label(), "", control)
        .about(field)
        .error(error)
        .warning(warning)
        .keywords(match field {
            SettingsField::InterfaceFontFamily => {
                "interface font family ui sans interface_font_family"
            }
            SettingsField::ChatFontFamily => {
                "chat markdown prose font family reading chat_font_family"
            }
            _ => "font family monospace fixed-pitch installed monospace fonts nerd font",
        })
        .keywords(unset);
    // Every installed family would answer any search with these two settings.
    if !sets_text(field) {
        setting = setting.choices(installed);
    }
    setting
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents_ui_kit::{
        settings_widgets::group as settings_group,
        ui_controls::accessibility_probe::iced_accessibility::{
            A11yId,
            accesskit::{NodeId, Role},
        },
    };
    use cosmic::iced::{
        Event, Point, Rectangle, Size, Vector,
        advanced::{
            Layout, clipboard, layout, mouse,
            widget::{Id, Operation, Tree, operation},
        },
        keyboard::{Key, Location, Modifiers, key},
        runtime::{UserInterface, user_interface::Cache},
    };

    fn installed() -> Vec<String> {
        vec![
            "DejaVu Sans Mono".to_owned(),
            "Fira Code".to_owned(),
            "JetBrains Mono".to_owned(),
        ]
    }

    fn named_key(named: key::Named) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: None,
            repeat: false,
        })
    }

    fn char_key(ch: &str) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character(ch.into()),
            modified_key: Key::Character(ch.into()),
            physical_key: key::Physical::Unidentified(key::NativeCode::Unidentified),
            location: Location::Standard,
            modifiers: Modifiers::empty(),
            text: Some(ch.into()),
            repeat: false,
        })
    }

    fn build_row<'a>(
        value: &'a str,
        field: SettingsField,
        unset: &'static str,
        invalid: &'a HashMap<SettingsField, String>,
        picker: &FontPicker,
        families: &'a [String],
    ) -> Element<'a, Action> {
        settings_group(
            "Text",
            "",
            vec![font_setting_with_families(
                value, unset, field, invalid, picker, families,
            )],
        )
        .view("Terminal", "")
        .unwrap()
    }

    #[test]
    fn typing_filters_suggestions_and_keyboard_navigation_picks_or_dismisses() {
        let families = installed();
        let invalid = HashMap::new();
        let field = SettingsField::TerminalFontFamily;
        let mut picker = FontPicker::default();
        let mut value = String::new();
        let mut committed = None;
        let size = Size::new(900.0, 600.0);
        let mut renderer = ui_controls::accessibility_probe::headless_renderer();

        let drive = |value: &mut String,
                     picker: &mut FontPicker,
                     committed: &mut Option<String>,
                     cache: Cache,
                     events: &[Event],
                     cursor: mouse::Cursor,
                     renderer: &mut cosmic::Renderer|
         -> Cache {
            let mut ui = UserInterface::build(
                build_row(
                    value.as_str(),
                    field,
                    TERMINAL_FONT_UNSET,
                    &invalid,
                    picker,
                    &families,
                ),
                size,
                cache,
                renderer,
            );
            let mut messages = Vec::new();
            let _ = ui.update(
                events,
                cursor,
                renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            let cache = ui.into_cache();
            for action in messages {
                match action {
                    Action::SettingsDraftChanged {
                        field: f,
                        value: next,
                    } if f == field => {
                        *value = next;
                        picker.on_draft_changed_with_families(field, value, &families);
                    }
                    Action::FontPicker(picker_action) => {
                        let effect = picker.update_with_families(picker_action, value, &families);
                        if let Some((f, next)) = effect.commit {
                            assert_eq!(f, field);
                            *value = next.clone();
                            *committed = Some(next);
                        }
                    }
                    other => panic!("unexpected action: {other:?}"),
                }
            }
            cache
        };

        // Focus the input, then type "fi" -> filters to ["Fira Code"].
        let mut ui = UserInterface::build(
            build_row(
                value.as_str(),
                field,
                TERMINAL_FONT_UNSET,
                &invalid,
                &picker,
                &families,
            ),
            size,
            Cache::new(),
            &mut renderer,
        );
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(input_id(field)),
        );
        let mut cache = ui.into_cache();

        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[char_key("f")],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[char_key("i")],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert_eq!(value, "fi");
        assert!(picker.is_open(), "matching typed text opens filtered list");
        assert_eq!(committed, None);

        // ArrowDown highlights "Fira Code", Enter commits it and closes the dropdown.
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::ArrowDown)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert!(picker.is_open());
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::Enter)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert_eq!(committed.as_deref(), Some("Fira Code"));
        assert_eq!(value, "Fira Code");
        assert!(!picker.is_open(), "Enter closes the dropdown");

        // ArrowDown from closed opens the full list; End jumps to JetBrains Mono;
        // Home jumps back to System monospace; Escape dismisses without changing value.
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::ArrowDown)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert!(picker.is_open());
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::End)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert_eq!(picker.open.as_ref().and_then(|o| o.highlighted), Some(3));
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::Home)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert_eq!(picker.open.as_ref().and_then(|o| o.highlighted), Some(0));

        // Escape closes without committing.
        committed = None;
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::Escape)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert!(!picker.is_open(), "Escape closes the dropdown");
        assert_eq!(committed, None, "Escape does not commit highlighted option");
        assert_eq!(value, "Fira Code");

        // Open again and click outside the anchor & popup -> closes via outside click.
        cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[named_key(key::Named::ArrowDown)],
            mouse::Cursor::Unavailable,
            &mut renderer,
        );
        assert!(picker.is_open());
        let _cache = drive(
            &mut value,
            &mut picker,
            &mut committed,
            cache,
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            mouse::Cursor::Available(Point::new(10.0, 580.0)),
            &mut renderer,
        );
        assert!(!picker.is_open(), "outside click closes the dropdown");
    }

    #[test]
    fn text_fonts_suggest_as_you_type() {
        let families = vec!["Inter".to_owned(), "Source Serif 4".to_owned()];
        for field in [
            SettingsField::InterfaceFontFamily,
            SettingsField::ChatFontFamily,
        ] {
            let mut picker = FontPicker::default();
            picker.on_draft_changed_with_families(field, "serif", &families);
            assert!(picker.is_open_for(field), "{field:?}");
        }
    }

    #[test]
    fn aria_exposes_expanded_controls_and_active_descendant_only_when_open() {
        let families = installed();
        let invalid = HashMap::new();
        let field = SettingsField::TerminalFontFamily;
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(900.0, 600.0));
        let expected_list: NodeId = A11yId::from(listbox_id(field)).into();

        // 1. Closed: EditableComboBox announces expanded = false, no controls,
        //    no active_descendant, and no ListBox / ListBoxOption nodes.
        let closed_picker = FontPicker::default();
        let mut closed_row = build_row(
            "Fira Code",
            field,
            TERMINAL_FONT_UNSET,
            &invalid,
            &closed_picker,
            &families,
        );
        let mut tree = Tree::new(closed_row.as_widget());
        let node = closed_row.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let a11y = closed_row.as_widget().a11y_nodes(
            Layout::new(&node),
            &tree,
            mouse::Cursor::Unavailable,
        );
        let all_nodes: Vec<_> = a11y.root().iter().chain(a11y.children()).collect();
        let combo = all_nodes
            .iter()
            .find(|entry| entry.node().role() == Role::EditableComboBox)
            .expect("closed editable combobox")
            .node();
        assert_eq!(combo.is_expanded(), Some(false));
        assert!(combo.controls().is_empty());
        assert_eq!(combo.active_descendant(), None);
        assert!(
            !all_nodes
                .iter()
                .any(|entry| entry.node().role() == Role::ListBox),
            "closed combobox must not emit a ListBox"
        );
        let toggle = all_nodes
            .iter()
            .find(|entry| entry.node().label() == Some("Choose Font"))
            .expect("choose font toggle")
            .node();
        assert_eq!(toggle.is_expanded(), Some(false));

        // 2. Open with "Fira Code" (option index 2) selected and highlighted:
        //    EditableComboBox announces expanded = true, controls = [listbox_id],
        //    active_descendant = option_id(field, 2), and popup exposes ListBox
        //    + ListBoxOption nodes.
        let mut open_picker = FontPicker::default();
        let _ =
            open_picker.update_with_families(FontPickerAction::Open(field), "Fira Code", &families);
        let mut open_row = build_row(
            "Fira Code",
            field,
            TERMINAL_FONT_UNSET,
            &invalid,
            &open_picker,
            &families,
        );
        let mut open_tree = Tree::new(open_row.as_widget());
        let open_node = open_row.as_widget_mut().layout(
            &mut open_tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        {
            let mut overlay = open_row
                .as_widget_mut()
                .overlay(
                    &mut open_tree,
                    Layout::new(&open_node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("open font popover overlay");
            let _ = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        }
        let open_a11y = open_row.as_widget().a11y_nodes(
            Layout::new(&open_node),
            &open_tree,
            mouse::Cursor::Unavailable,
        );
        let open_nodes: Vec<_> = open_a11y
            .root()
            .iter()
            .chain(open_a11y.children())
            .collect();
        let open_combo = open_nodes
            .iter()
            .find(|entry| entry.node().role() == Role::EditableComboBox)
            .expect("open editable combobox")
            .node();
        let expected_active: NodeId = A11yId::from(option_id(field, 2)).into();
        assert_eq!(open_combo.is_expanded(), Some(true));
        assert_eq!(open_combo.controls(), [expected_list].as_slice());
        assert_eq!(open_combo.active_descendant(), Some(expected_active));

        let listbox = open_nodes
            .iter()
            .find(|entry| entry.node().role() == Role::ListBox)
            .expect("open listbox");
        assert_eq!(NodeId::from(listbox.id().clone()), expected_list);

        let options: Vec<_> = open_nodes
            .iter()
            .filter(|entry| entry.node().role() == Role::ListBoxOption)
            .collect();
        assert_eq!(options.len(), 4);
        assert_eq!(options[0].node().label(), Some(TERMINAL_FONT_UNSET));
        assert_eq!(options[0].node().is_selected(), Some(false));
        assert_eq!(options[2].node().label(), Some("Fira Code"));
        assert_eq!(options[2].node().is_selected(), Some(true));
        assert_eq!(NodeId::from(options[2].id().clone()), expected_active);
    }

    /// A menu of every font installed here builds the rows near its view, and
    /// the one the keyboard is on wherever that is.
    #[test]
    fn an_open_menu_builds_only_the_rows_near_its_view() {
        let families: Vec<_> = (0..2_000).map(|n| format!("Family {n:04}")).collect();
        let invalid = HashMap::new();
        let field = SettingsField::InterfaceFontFamily;
        let mut picker = FontPicker::default();
        let current = "Family 1500";
        let _ = picker.update_with_families(FontPickerAction::Open(field), current, &families);
        let mut row = build_row(
            current,
            field,
            INTERFACE_FONT_UNSET,
            &invalid,
            &picker,
            &families,
        );
        let renderer = ui_controls::accessibility_probe::headless_renderer();
        let viewport = Rectangle::new(Point::ORIGIN, Size::new(900.0, 600.0));
        let mut tree = Tree::new(row.as_widget());
        let node = row.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        {
            let mut overlay = row
                .as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    Vector::ZERO,
                )
                .expect("the open menu");
            let _ = overlay.as_overlay_mut().layout(&renderer, viewport.size());
        }
        let nodes =
            row.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let options: Vec<_> = nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter(|entry| entry.node().role() == Role::ListBoxOption)
            .filter_map(|entry| entry.node().label())
            .collect();
        assert!(options.contains(&INTERFACE_FONT_UNSET));
        assert!(options.contains(&current));
        assert!(options.len() < 100, "{} rows were built", options.len());
    }

    #[test]
    fn tab_does_not_trap_focus_inside_open_font_dropdown() {
        let families = installed();
        let invalid = HashMap::new();
        let field = SettingsField::TerminalFontFamily;
        let mut picker = FontPicker::default();
        let _ = picker.update_with_families(FontPickerAction::Open(field), "", &families);

        let mut renderer = ui_controls::accessibility_probe::headless_renderer();
        let size = Size::new(900.0, 600.0);
        let after = Id::new("after.font.setting");
        let element: Element<'_, Action> = widget::column::with_children(vec![
            build_row("", field, TERMINAL_FONT_UNSET, &invalid, &picker, &families),
            widget::button::text("After")
                .id(after.clone())
                .on_press(Action::FontPicker(FontPickerAction::Close))
                .into(),
        ])
        .into();

        let mut ui = UserInterface::build(element, size, Cache::new(), &mut renderer);
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(input_id(field)),
        );

        let mut next: Box<dyn Operation> = Box::new(operation::focusable::focus_next::<()>());
        loop {
            ui.operate(&renderer, next.as_mut());
            match next.finish() {
                operation::Outcome::Chain(chained) => next = chained,
                _ => break,
            }
        }

        #[derive(Default)]
        struct Focused(Vec<Id>);
        impl Operation for Focused {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&Id>,
                _bounds: Rectangle,
                state: &mut dyn operation::Focusable,
            ) {
                if state.is_focused() {
                    self.0.extend(id.cloned());
                }
            }
        }
        let mut focused = Focused::default();
        ui.operate(&renderer, &mut focused);
        assert_eq!(
            focused.0,
            vec![after],
            "Tab moves directly past the toggle and dropdown options to the next control"
        );
    }

    #[test]
    fn toggle_on_custom_font_preserves_typed_value_on_enter() {
        let families = installed();
        let field = SettingsField::TerminalFontFamily;
        let mut picker = FontPicker::default();

        // Opening the dropdown on a custom (non-installed) font scrolls to the
        // top without falsely highlighting "System monospace".
        let effect = picker.update_with_families(
            FontPickerAction::Toggle(field),
            "Operator Mono",
            &families,
        );
        assert!(picker.is_open());
        assert_eq!(effect.focus, Some(FontFocus::Input(input_id(field))));
        assert_eq!(effect.reveal, Some((field, 0)));
        assert_eq!(picker.open.as_ref().and_then(|open| open.highlighted), None);

        // Pressing Enter commits the typed custom font instead of clearing it.
        let submit = picker.update_with_families(
            FontPickerAction::Submit {
                field,
                value: "Operator Mono".to_owned(),
            },
            "Operator Mono",
            &families,
        );
        assert!(!picker.is_open());
        assert_eq!(submit.commit, Some((field, "Operator Mono".to_owned())));

        // Stepping into the list with ArrowDown highlights row 0, and Enter
        // then commits that explicit choice.
        let _ =
            picker.update_with_families(FontPickerAction::Open(field), "Operator Mono", &families);
        assert_eq!(picker.open.as_ref().and_then(|open| open.highlighted), None);
        let stepped = picker.update_with_families(
            FontPickerAction::Step {
                field,
                step: interaction::ListStep::Next,
            },
            "Operator Mono",
            &families,
        );
        assert_eq!(stepped.reveal, Some((field, 0)));
        assert_eq!(
            picker.open.as_ref().and_then(|open| open.highlighted),
            Some(0)
        );
        let picked = picker.update_with_families(
            FontPickerAction::Submit {
                field,
                value: "Operator Mono".to_owned(),
            },
            "Operator Mono",
            &families,
        );
        assert_eq!(picked.commit, Some((field, String::new())));

        // An installed font still highlights and reveals its matching row.
        let matched =
            picker.update_with_families(FontPickerAction::Toggle(field), "Fira Code", &families);
        assert_eq!(matched.reveal, Some((field, 2)));
        assert_eq!(
            picker.open.as_ref().and_then(|open| open.highlighted),
            Some(2)
        );
    }
}
