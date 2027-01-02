//! The Keyboard page: every shortcut, what its keys are, and pressing others
//! for it.

use std::{borrow::Cow, cell::RefCell, collections::HashMap, rc::Rc};

use cagents::settings::{self, KeyboardShortcuts};
use cagents_ui_kit::{
    design::{self, space},
    interaction::{self, KeyChord, RichTip},
    settings_widgets::{Group, Setting, field as setting_field, group as settings_group},
    ui_controls::{self, Icon, hover_reveal::Region, sentence},
    workspace_widget,
};
use cosmic::{
    Element,
    iced::{self, Alignment, Length, core::keyboard::LayoutKey, keyboard},
    widget,
};

use super::{Action, fixed_shortcut_matches_pressed_key, shortcut_group, toggle};
use crate::{
    ConflictLayout,
    form::{SettingsCategory, SettingsDraft, SettingsField},
    shortcut_conflicts::{self, DraftShortcut},
};

/// How narrow a shortcut's name may become beside its keys before the keys
/// move beneath it.
const LABEL_MIN_WIDTH: f32 = 150.0;
/// The room beside a shortcut's keys for what removes them. It is kept where
/// nothing does, so the keys of every row end in one line and none move as the
/// pointer comes and goes.
const REMOVE_ROOM: f32 = design::COMPACT_CONTROL_SIZE + space::XXS;

/// What the keys pressed next are read for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listening {
    /// To list the shortcuts they trigger.
    Filter,
    Shortcut(Recording),
}

/// The shortcut that the keys pressed next become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recording {
    pub field: SettingsField,
    /// The keys they take the place of, or `None` for one more shortcut.
    pub replaces: Option<String>,
}

impl Recording {
    /// One more shortcut for `field`.
    pub fn another(field: SettingsField) -> Self {
        Self {
            field,
            replaces: None,
        }
    }

    /// `chords` once `chord` is recorded, and where it is among them. Keys the
    /// action has already aren't listed twice.
    pub fn record(&self, mut chords: Vec<String>, chord: &str) -> (Vec<String>, usize) {
        let same = |other: &String| match (
            settings::parse_shortcut(other),
            settings::parse_shortcut(chord),
        ) {
            (Ok(other), Ok(chord)) => other == chord,
            _ => other == chord,
        };
        let replaced = self
            .replaces
            .as_ref()
            .and_then(|replaced| chords.iter().position(|other| other == replaced));
        match (chords.iter().position(same), replaced) {
            (Some(had), Some(replaced)) if had != replaced => {
                chords.remove(replaced);
                (chords, had - usize::from(replaced < had))
            }
            (Some(had), _) => (chords, had),
            (None, Some(replaced)) => {
                chord.clone_into(&mut chords[replaced]);
                (chords, replaced)
            }
            (None, None) => {
                chords.push(chord.to_owned());
                let last = chords.len() - 1;
                (chords, last)
            }
        }
    }
}

/// Whether the page reads keys, and how the last ones were answered.
#[derive(Debug, Clone, Default)]
pub struct KeyListener<'a> {
    pub listening: Option<Listening>,
    /// Why the keys just pressed can't be the shortcut.
    pub refused: Option<&'a str>,
    /// Whose shortcut they are, where they can be taken from it.
    pub owner: Option<SettingsField>,
}

/// The keys the page lists the shortcuts of.
#[derive(Debug, Clone, PartialEq)]
pub struct PressedKey {
    /// The event rather than one spelling: a shifted number key can trigger
    /// both digit and symbol chords.
    pub event: keyboard::Event,
    pub chord: String,
}

/// The button of the shortcut of `field` that is `index` among its own.
pub fn shortcut_button(field: SettingsField, index: usize) -> widget::Id {
    widget::Id::new(format!("settings.shortcut.keys.{field:?}.{index}"))
}

/// The button that gives `field` one more shortcut, which every row has.
pub fn add_shortcut_button(field: SettingsField) -> widget::Id {
    widget::Id::new(format!("settings.shortcut.add.{field:?}"))
}

/// The page's filter by pressed key, whether it is on or not.
pub fn key_filter_button() -> widget::Id {
    widget::Id::new("settings.shortcut.filter")
}

/// What has the keyboard while keys are read.
pub fn key_listener() -> widget::Id {
    widget::Id::new("settings.shortcut.listener")
}

/// The offer to take keys from the shortcut that has them.
pub fn reassign_button() -> widget::Id {
    widget::Id::new("settings.shortcut.reassign")
}

/// The Undo button of a shortcut row.
pub(super) fn reset_shortcut_button(field: SettingsField) -> widget::Id {
    widget::Id::new(format!("settings.shortcut.reset.{field:?}"))
}

/// What the page lists of its shortcuts.
#[derive(Clone, Copy, Default)]
pub(super) struct Shown<'a> {
    pub pressed_key: Option<&'a keyboard::Event>,
    pub conflicts_only: bool,
    pub layout: ConflictLayout,
    pub active_layout: Option<&'a [LayoutKey]>,
}

/// The page's two filters, which stand beside its name.
pub(super) fn filters<'a>(
    pressed_key: Option<&PressedKey>,
    keys: &KeyListener<'_>,
    conflicts_only: bool,
) -> Element<'a, Action> {
    let listening = keys.listening == Some(Listening::Filter);
    let by_key: Element<'a, Action> = if listening {
        listener("Press the keys to look for")
    } else if let Some(pressed) = pressed_key {
        let chord = KeyChord::new(pressed.chord.clone());
        let clear = ui_controls::icon_button(Icon::Close, "Show all shortcuts")
            .id(key_filter_button())
            .compact()
            .on_press(Action::SelectSettingsCategory(SettingsCategory::Keyboard));
        chip(
            [interaction::key_caps(&chord), clear.into()],
            ui_controls::selected_fill,
        )
    } else {
        ui_controls::icon_button(Icon::Keyboard, "Filter by pressed key")
            .id(key_filter_button())
            .on_press(Action::FilterByKey)
            .into()
    };
    let conflicts = ui_controls::icon_button(
        Icon::Filter,
        if conflicts_only {
            "Show all shortcuts"
        } else {
            "Show only conflicts"
        },
    )
    .name("Show only conflicts")
    .pressed(conflicts_only)
    .on_press(if conflicts_only {
        Action::SelectSettingsCategory(SettingsCategory::Keyboard)
    } else {
        Action::SelectConflictLayout(ConflictLayout::Active)
    });
    let by_key = interaction::press_beyond(
        by_key,
        listening.then_some(Action::LeaveKeys(Listening::Filter)),
    );
    widget::row::with_children([by_key, conflicts.into()])
        .spacing(space::XS)
        .align_y(Alignment::Center)
        .into()
}

/// Controls on one surface filled with `fill`.
fn chip<'a>(
    controls: impl IntoIterator<Item = Element<'a, Action>>,
    fill: fn(&cosmic::Theme) -> iced::Color,
) -> Element<'a, Action> {
    widget::container(
        widget::row::with_children(controls)
            .spacing(space::XS)
            .align_y(Alignment::Center),
    )
    .center_y(design::DENSE_ROW_HEIGHT)
    .padding([0.0, space::XXS, 0.0, space::S])
    .class(filled(fill))
    .into()
}

fn filled(fill: fn(&cosmic::Theme) -> iced::Color) -> cosmic::theme::Container<'static> {
    cosmic::theme::Container::custom(move |theme| widget::container::Style {
        background: Some(fill(theme).into()),
        border: iced::border::rounded(design::RADIUS_S),
        ..Default::default()
    })
}

/// Stands where the keys pressed next will, and holds the keyboard, so none of
/// them presses a control.
fn listener<'a>(name: impl Into<Cow<'a, str>>) -> Element<'a, Action> {
    let prompt = widget::button::custom(
        widget::container(
            design::caption("Press keys").class(cosmic::theme::Text::Custom(design::muted_text)),
        )
        .center_y(Length::Fill),
    )
    .id(key_listener())
    .name(name)
    .focus_stop(true)
    .class(cosmic::theme::Button::Transparent)
    .padding([0.0, space::XS, 0.0, space::S])
    .height(Length::Fill);
    let cancel = ui_controls::icon_button(Icon::Close, "Cancel")
        .chord(Some("Escape"))
        .compact()
        .tab_stop(false)
        .on_press(Action::CancelKeys);
    widget::container(
        widget::row::with_children([prompt.into(), cancel.into()]).align_y(Alignment::Center),
    )
    .height(design::DENSE_ROW_HEIGHT)
    .padding([0.0, space::XXS, 0.0, 0.0])
    .class(cosmic::theme::Container::custom(|theme| {
        widget::container::Style {
            background: Some(design::sunken(theme).into()),
            border: iced::Border {
                color: design::field_edge_focused(theme),
                width: design::BORDER_WIDTH,
                radius: design::RADIUS_S.into(),
            },
            ..Default::default()
        }
    }))
    .into()
}

struct CachedShortcutAnalysis {
    values: Vec<(workspace_widget::GlobalShortcut, String)>,
    pressed_key: Option<keyboard::Event>,
    preview: ConflictLayout,
    active_layout: Option<Vec<LayoutKey>>,
    parsed: Rc<Vec<DraftShortcut>>,
    warnings: Rc<HashMap<workspace_widget::GlobalShortcut, String>>,
    errors: Rc<HashMap<workspace_widget::GlobalShortcut, String>>,
}

impl CachedShortcutAnalysis {
    fn matches(
        &self,
        values: &[(workspace_widget::GlobalShortcut, &str)],
        pressed_key: Option<&keyboard::Event>,
        preview: ConflictLayout,
        active_layout: Option<&[LayoutKey]>,
    ) -> bool {
        self.preview == preview
            && self.pressed_key.as_ref() == pressed_key
            && (preview != ConflictLayout::Active
                || pressed_key.is_some()
                || self.active_layout.as_deref() == active_layout)
            && self.values.len() == values.len()
            && self.values.iter().zip(values).all(
                |((cached_action, cached_value), (action, value))| {
                    cached_action == action && cached_value.as_str() == *value
                },
            )
    }
}

struct ShortcutAnalysis {
    parsed: Rc<Vec<DraftShortcut>>,
    warnings: Rc<HashMap<workspace_widget::GlobalShortcut, String>>,
    errors: Rc<HashMap<workspace_widget::GlobalShortcut, String>>,
}

thread_local! {
    static SHORTCUT_ANALYSIS_CACHE: RefCell<Option<CachedShortcutAnalysis>> =
        const { RefCell::new(None) };
}

#[cfg(test)]
fn clear_shortcut_analysis_cache() {
    SHORTCUT_ANALYSIS_CACHE.with(|cell| *cell.borrow_mut() = None);
}

fn analyze_shortcuts(
    values: &[(workspace_widget::GlobalShortcut, &str)],
    pressed_key: Option<&keyboard::Event>,
    preview: ConflictLayout,
    active_layout: Option<&[LayoutKey]>,
) -> ShortcutAnalysis {
    SHORTCUT_ANALYSIS_CACHE.with(|cell| {
        if let Some(cached) = cell.borrow().as_ref()
            && cached.matches(values, pressed_key, preview, active_layout)
        {
            return ShortcutAnalysis {
                parsed: Rc::clone(&cached.parsed),
                warnings: Rc::clone(&cached.warnings),
                errors: Rc::clone(&cached.errors),
            };
        }
        let parsed: Vec<_> = values
            .iter()
            .flat_map(|&(action, value)| {
                settings::parse_chords(value)
                    .into_iter()
                    .filter_map(move |chord| {
                        let binding = settings::parse_shortcut(&chord).ok()?;
                        Some(DraftShortcut {
                            action,
                            binding,
                            matches_pressed_key: pressed_key.is_some_and(|event| {
                                workspace_widget::shortcut_event_matches(binding, event)
                            }),
                        })
                    })
            })
            .collect();
        let warnings = shortcut_conflicts::warnings(&parsed, pressed_key, preview, active_layout);
        let mut errors = HashMap::new();
        for &(action, value) in values {
            if let Some(error) =
                settings::parse_chords(value).iter().find_map(
                    |chord| match settings::parse_shortcut(chord) {
                        Err(reason) => Some(sentence(reason)),
                        Ok(binding) => settings::shortcut_chord_refusal(binding)
                            .map(sentence)
                            .or_else(|| {
                                let other = parsed.iter().find(|other| {
                                    other.action != action && other.binding == binding
                                })?;
                                Some(format!(
                                    "Also used by {}",
                                    workspace_widget::shortcut_descriptor(other.action).label
                                ))
                            }),
                    },
                )
            {
                errors.insert(action, error);
            }
        }
        let parsed = Rc::new(parsed);
        let warnings = Rc::new(warnings);
        let errors = Rc::new(errors);
        *cell.borrow_mut() = Some(CachedShortcutAnalysis {
            values: values
                .iter()
                .map(|&(action, value)| (action, value.to_owned()))
                .collect(),
            pressed_key: pressed_key.cloned(),
            preview,
            active_layout: if preview == ConflictLayout::Active && pressed_key.is_none() {
                active_layout.map(<[LayoutKey]>::to_vec)
            } else {
                None
            },
            parsed: Rc::clone(&parsed),
            warnings: Rc::clone(&warnings),
            errors: Rc::clone(&errors),
        });
        ShortcutAnalysis {
            parsed,
            warnings,
            errors,
        }
    })
}

pub(super) fn keyboard_groups<'a>(
    draft: &'a SettingsDraft,
    invalid: &'a HashMap<SettingsField, String>,
    shown: Shown<'_>,
    keys: &KeyListener<'a>,
) -> Vec<Group<'a, Action>> {
    let Shown {
        pressed_key,
        conflicts_only,
        layout,
        active_layout,
    } = shown;
    // A shortcut the window does not offer is neither listed nor counted
    // in a conflict.
    let hidden: Vec<_> = SettingsField::SHORTCUTS
        .into_iter()
        .filter(|field| !draft.offers_shortcut(*field))
        .filter_map(SettingsField::shortcut_action)
        .collect();
    let values: Vec<_> = draft
        .shortcut_values()
        .into_iter()
        .filter(|(action, _)| !hidden.contains(action))
        .collect();
    let preview = if pressed_key.is_some() || !conflicts_only {
        ConflictLayout::Active
    } else {
        layout
    };
    let ShortcutAnalysis {
        parsed,
        warnings,
        errors,
    } = analyze_shortcuts(&values, pressed_key, preview, active_layout);
    let mut groups = Vec::new();
    // The main page and the pressed-key filter always check the active layout
    // or the pressed key, so the picker belongs to the conflicts alone.
    if pressed_key.is_none() {
        let leading = if conflicts_only {
            let layouts = ConflictLayout::ALL;
            let selection = layouts.iter().position(|layout| *layout == preview);
            setting_field(
                "Conflict layout",
                "",
                ui_controls::field::select(
                    layouts.map(ConflictLayout::label).to_vec(),
                    selection,
                    move |index| Action::SelectConflictLayout(layouts[index]),
                )
                .name("Conflict layout")
                .into(),
            )
        } else {
            toggle(
                SettingsField::TerminalKeepsShellKeys,
                "Shortcuts you changed still go to cagents.",
                draft.terminal_keeps_shell_keys,
            )
            .keywords("shell readline vim terminal_keeps_shell_keys")
        };
        groups.push(settings_group("", "", vec![leading]));
    }
    for group in ["Panes", "Navigation", "Chat", "Review", "Editor"] {
        let mut rows: Vec<_> = SettingsField::shortcuts_in_display_order()
            .filter(|field| shortcut_group(*field) == group && draft.offers_shortcut(*field))
            .filter_map(|field| {
                let action = field.shortcut_action().expect("shortcut field");
                if pressed_key.is_some()
                    && !parsed
                        .iter()
                        .any(|shortcut| shortcut.action == action && shortcut.matches_pressed_key)
                {
                    return None;
                }
                let value = values
                    .iter()
                    .find(|(candidate, _)| *candidate == action)
                    .expect("registered draft")
                    .1;
                let trouble = trouble(
                    field,
                    invalid,
                    errors.get(&action).map(String::as_str),
                    warnings.get(&action).map(String::as_str),
                );
                // A row keeps its place while its keys are changed, though
                // that may be what settles its conflict.
                let recording = matches!(
                    &keys.listening,
                    Some(Listening::Shortcut(recording)) if recording.field == field
                );
                (!conflicts_only || trouble.is_some() || recording)
                    .then(|| shortcut_row(value, field, trouble, keys))
            })
            .collect();
        if !conflicts_only {
            rows.extend(
                settings::FIXED_SHORTCUTS
                    .iter()
                    .filter(|fixed| {
                        fixed.scope == group
                            && fixed_shortcut_matches_pressed_key(fixed, pressed_key)
                    })
                    .map(fixed_row),
            );
        }
        if !rows.is_empty() {
            groups.push(settings_group(group, "", rows));
        }
    }
    groups
}

/// A shortcut that can't be changed, its keys in line with the others'.
fn fixed_row<'a>(fixed: &'static settings::FixedShortcut) -> Setting<'a, Action> {
    let chords = fixed.chords.iter().map(|chord| {
        interaction::tooltip(
            widget::container(interaction::key_caps(&KeyChord::new(*chord)))
                .center_y(design::DENSE_ROW_HEIGHT)
                .padding([0.0, REMOVE_ROOM + space::XS, 0.0, space::S]),
            "Can’t be changed",
        )
    });
    let row = ui_controls::labeled_controls(ui_controls::fade_text(fixed.label), chords)
        .min_label(LABEL_MIN_WIDTH)
        .label_gap(space::S);
    setting_field(fixed.label, "", row.into())
        .label_in_control()
        .dense()
        .keywords(fixed.chords.join(", "))
        .keywords("fixed")
}

/// Other words that find a shortcut's row: what it was known by, and names of
/// what it leads to.
fn former_shortcut_words(field: SettingsField) -> &'static str {
    match field {
        SettingsField::ShortcutNewThread => "thread conversation",
        SettingsField::ShortcutChatPermissions => {
            "permission mode conversation allowed actions only don't ask dontask"
        }
        SettingsField::ShortcutToggleCheckouts => "checkouts",
        SettingsField::ShortcutOpenProject => "new project add project",
        SettingsField::ShortcutPreviousWorkspace => "previous workspace",
        SettingsField::ShortcutNextWorkspace => "next workspace",
        SettingsField::ShortcutOpenCandidates => "open candidates",
        SettingsField::ShortcutOpenWorktrees => "open worktrees",
        _ => "",
    }
}

/// What is wrong with an action's shortcuts.
pub(super) enum Trouble {
    /// One of them can't be saved, or doesn't work.
    Error(String),
    /// Another action answers one of them on some keyboards.
    Warning(String),
}

fn trouble(
    field: SettingsField,
    invalid: &HashMap<SettingsField, String>,
    error: Option<&str>,
    warning: Option<&str>,
) -> Option<Trouble> {
    if let Some(reason) = invalid.get(&field) {
        return Some(Trouble::Error(reason.clone()));
    }
    error
        .map(|reason| Trouble::Error(reason.to_owned()))
        .or_else(|| warning.map(|warning| Trouble::Warning(warning.to_owned())))
}

pub(super) fn shortcut_row<'a>(
    value: &'a str,
    field: SettingsField,
    trouble: Option<Trouble>,
    keys: &KeyListener<'a>,
) -> Setting<'a, Action> {
    let label = field.label();
    let action = field
        .shortcut_action()
        .expect("shortcut setting has command");
    let index = SettingsField::SHORTCUTS
        .iter()
        .position(|candidate| *candidate == field)
        .expect("shortcut index");
    let chords = settings::parse_chords(value);
    let default = workspace_widget::shortcut_chords(action, &KeyboardShortcuts::default());
    let changed = value != default;
    let recording = match &keys.listening {
        Some(Listening::Shortcut(recording)) if recording.field == field => Some(recording),
        _ => None,
    };
    let adding = recording.is_some_and(|recording| recording.replaces.is_none());
    let region = Region::following_focus();

    let add: Element<'a, Action> = if adding {
        listener(format!("Press the keys for {label}"))
    } else {
        let add = ui_controls::icon_button(
            Icon::Plus,
            if chords.is_empty() {
                "Add shortcut"
            } else {
                "Add another shortcut"
            },
        )
        .name(format!("Add shortcut for {label}"))
        .id(add_shortcut_button(field))
        .dense()
        .on_press(Action::RecordShortcut(Recording::another(field)));
        if chords.is_empty() {
            add.into()
        } else {
            ui_controls::hover_reveal::reveal(add, &region)
        }
    };
    let undo: Option<Element<'a, Action>> = changed.then(|| {
        ui_controls::icon_button(Icon::Undo, "Undo changes")
            .name(format!("Reset {label} shortcut"))
            .id(reset_shortcut_button(field))
            .dense()
            .on_press(Action::SettingsDraftChanged {
                field,
                value: default,
            })
            .into()
    });
    let reassign: Option<Element<'a, Action>> = recording.and(keys.owner).map(|owner| {
        ui_controls::button::secondary("Reassign")
            .name(format!("Reassign from {}", owner.label()))
            .id(reassign_button())
            .compact()
            .on_press(Action::ReassignShortcut)
            .into()
    });
    // What shows only under the pointer leads, so nothing that stays leaves a
    // gap where it would be. With no keys, it is what the row offers.
    let mut controls: Vec<Element<'a, Action>> = reassign.into_iter().collect();
    if chords.is_empty() {
        controls.extend(undo);
        controls.push(add);
    } else {
        controls.push(add);
        controls.extend(undo);
    }
    let required = settings::shortcut_required(index) && chords.len() == 1;
    controls.extend(chords.iter().enumerate().map(|(index, chord)| {
        if recording.is_some_and(|recording| recording.replaces.as_ref() == Some(chord)) {
            return listener(format!("Press the keys for {label}"));
        }
        let mut remaining = chords.clone();
        remaining.remove(index);
        let remove = (!required).then(|| Action::SettingsDraftChanged {
            field,
            value: settings::format_chords(&remaining),
        });
        shortcut(field, index, chord, remove, &region)
    }));

    let refused = recording.and(keys.refused);
    let mut keywords = "";
    let feedback = if let Some(reason) = refused {
        Some(
            design::announced(design::caption(reason))
                .class(cosmic::theme::Text::Custom(design::destructive_text)),
        )
    } else {
        match trouble {
            Some(Trouble::Error(reason)) => {
                keywords = "conflicts unsaved";
                Some(
                    design::announced(design::caption(reason))
                        .class(cosmic::theme::Text::Custom(design::destructive_text)),
                )
            }
            Some(Trouble::Warning(warning)) => {
                keywords = "conflicts";
                Some(
                    design::caption(warning)
                        .class(cosmic::theme::Text::Custom(design::warning_text)),
                )
            }
            None => None,
        }
    };
    let name: Element<'a, Action> = match feedback {
        Some(feedback) => widget::column::with_children([
            ui_controls::fade_text(label).into(),
            feedback.wrapping(iced::widget::text::Wrapping::Word).into(),
        ])
        .into(),
        None => ui_controls::fade_text(label).into(),
    };
    let row = ui_controls::labeled_controls(name, controls)
        .min_label(LABEL_MIN_WIDTH)
        .spacing(space::XXS)
        .label_gap(space::S);
    // The keys that go, or Undo once there is nothing to undo, hand the
    // keyboard to what the row still has.
    let row = interaction::region_focus_fallback(
        row,
        interaction::Watch::Leaving,
        if recording.is_some() {
            key_listener()
        } else {
            add_shortcut_button(field)
        },
    );
    let row = interaction::press_beyond(
        row,
        recording.map(|recording| Action::LeaveKeys(Listening::Shortcut(recording.clone()))),
    );
    setting_field(label, "", row)
        .label_in_control()
        .reveals(region)
        .keywords(value)
        .keywords(settings::shortcut_search_keywords(value))
        .keywords(format!(
            "keyboard_shortcuts {keywords} {}",
            if changed { "changed user" } else { "default" }
        ))
        .keywords(former_shortcut_words(field))
}

/// One shortcut's keys, which others are pressed for, and what removes them.
/// The two share a fill while the row is pointed at or has the keyboard.
fn shortcut<'a>(
    field: SettingsField,
    index: usize,
    chord: &str,
    remove: Option<Action>,
    region: &Region,
) -> Element<'a, Action> {
    let label = field.label();
    let keys = KeyChord::new(chord.to_owned());
    let spoken = keys.spoken().into_owned();
    let change = widget::button::custom(
        widget::container(interaction::key_caps(&keys)).center_y(Length::Fill),
    )
    .id(shortcut_button(field, index))
    .name(format!("Change {spoken} shortcut for {label}"))
    .class(ui_controls::button::bare_class())
    .padding([0.0, space::XS, 0.0, space::S])
    .height(design::DENSE_ROW_HEIGHT)
    .on_press(Action::RecordShortcut(Recording {
        field,
        replaces: Some(chord.to_owned()),
    }));
    let change: Element<'a, Action> = match &remove {
        Some(_) => interaction::tooltip_described(change, "Change shortcut", ""),
        None => interaction::tooltip_described(
            change,
            RichTip::new("Change shortcut").note("This action always needs one."),
            "This action always needs one.",
        ),
    };
    let (change, remove): (_, Element<'a, Action>) = match remove {
        Some(remove) => {
            let pressed = remove.clone();
            (
                interaction::focused_key(change, move |event| {
                    removes(event).then(|| pressed.clone())
                }),
                // Delete on the keys does the same, so Tab goes on to the
                // next shortcut.
                ui_controls::hover_reveal::reveal(
                    ui_controls::icon_button(Icon::Close, "Remove shortcut")
                        .name(format!("Remove {spoken} shortcut for {label}"))
                        .compact()
                        .tab_stop(false)
                        .on_press(remove),
                    region,
                ),
            )
        }
        None => (change, iced::widget::Space::new().into()),
    };
    let controls = widget::row::with_children([
        change,
        widget::container(remove)
            .width(REMOVE_ROOM)
            .center_y(design::DENSE_ROW_HEIGHT)
            .into(),
    ])
    .align_y(Alignment::Center);
    let fill = ui_controls::hover_reveal::reveal(
        widget::container(iced::widget::Space::new())
            .width(Length::Fill)
            .height(Length::Fill)
            .class(filled(design::lift_hovered)),
        region,
    );
    interaction::hover(iced::widget::Stack::with_children([controls.into()]).push_under(fill))
}

/// Whether `event` presses Delete or Backspace alone.
fn removes(event: &keyboard::Event) -> bool {
    use keyboard::{Key, key::Named};
    matches!(
        event,
        keyboard::Event::KeyPressed {
            key: Key::Named(Named::Delete | Named::Backspace),
            modifiers,
            ..
        } if modifiers.is_empty()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_conflict_analysis_is_memoized_until_inputs_change() {
        clear_shortcut_analysis_cache();
        let mut draft = SettingsDraft::from_settings(&settings::AppSettings::default());
        let invalid = HashMap::new();
        let keys = KeyListener::default();
        let shown = Shown {
            conflicts_only: true,
            layout: ConflictLayout::French,
            ..Shown::default()
        };

        let before = shortcut_conflicts::WARNINGS_COMPUTED.get();
        let _ = keyboard_groups(&draft, &invalid, shown, &keys);
        assert_eq!(
            shortcut_conflicts::WARNINGS_COMPUTED.get() - before,
            1,
            "first call computes conflict warnings"
        );
        let _ = keyboard_groups(&draft, &invalid, shown, &keys);
        assert_eq!(
            shortcut_conflicts::WARNINGS_COMPUTED.get() - before,
            1,
            "unchanged inputs reuse memoized analysis"
        );

        // Switching conflict layout invalidates the cache.
        let us = Shown {
            layout: ConflictLayout::Us,
            ..shown
        };
        let _ = keyboard_groups(&draft, &invalid, us, &keys);
        assert_eq!(shortcut_conflicts::WARNINGS_COMPUTED.get() - before, 2);
        let _ = keyboard_groups(&draft, &invalid, us, &keys);
        assert_eq!(shortcut_conflicts::WARNINGS_COMPUTED.get() - before, 2);

        // Editing a shortcut invalidates the cache.
        let changed = draft
            .shortcut_values()
            .first()
            .map(|(action, _)| *action)
            .expect("at least one shortcut");
        let field = SettingsField::SHORTCUTS
            .into_iter()
            .find(|field| field.shortcut_action() == Some(changed))
            .expect("matching field");
        draft.set(field, "Ctrl+Alt+Shift+Q".into());
        let _ = keyboard_groups(&draft, &invalid, us, &keys);
        assert_eq!(shortcut_conflicts::WARNINGS_COMPUTED.get() - before, 3);
        let _ = keyboard_groups(&draft, &invalid, us, &keys);
        assert_eq!(shortcut_conflicts::WARNINGS_COMPUTED.get() - before, 3);
    }
}
