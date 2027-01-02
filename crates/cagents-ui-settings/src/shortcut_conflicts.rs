use std::{collections::HashMap, sync::LazyLock};

use cagents::settings::{ShortcutBinding, ShortcutKey};
use cagents_ui_kit::{interaction::KeyChord, workspace_widget as workspace};
use cosmic::iced::{
    core::keyboard::LayoutKey,
    keyboard::{self, key::Code},
};

#[cfg(test)]
std::thread_local! {
    pub(crate) static WARNINGS_COMPUTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ConflictLayout {
    #[default]
    Active,
    Us,
    French,
}

impl ConflictLayout {
    pub(crate) const ALL: [Self; 3] = [Self::Active, Self::Us, Self::French];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Active => "Active layout",
            Self::Us => "US",
            Self::French => "French AZERTY",
        }
    }

    fn preview_keys(self) -> &'static [LayoutKey] {
        static US: LazyLock<Vec<LayoutKey>> = LazyLock::new(|| ConflictLayout::Us.build_preview());
        static FRENCH: LazyLock<Vec<LayoutKey>> =
            LazyLock::new(|| ConflictLayout::French.build_preview());
        match self {
            Self::Active => &[],
            Self::Us => US.as_slice(),
            Self::French => FRENCH.as_slice(),
        }
    }

    fn build_preview(self) -> Vec<LayoutKey> {
        let (digits, symbols) = match self {
            Self::Active => return Vec::new(),
            Self::Us => ("1234567890", "!@#$%^&*()"),
            Self::French => ("&é\"'(-è_çà", "1234567890"),
        };
        let punctuation = match self {
            Self::Active => unreachable!(),
            Self::Us => ("`-=[]\\;',./", "~_+{}|:\"<>?"),
            Self::French => ("²)=ù$*!,;:<", "~°+%£µ§?./>"),
        };
        let number_row = [
            Code::Digit1,
            Code::Digit2,
            Code::Digit3,
            Code::Digit4,
            Code::Digit5,
            Code::Digit6,
            Code::Digit7,
            Code::Digit8,
            Code::Digit9,
            Code::Digit0,
        ];
        number_row
            .into_iter()
            .zip(digits.chars().zip(symbols.chars()))
            .map(|(code, (base, shifted))| LayoutKey {
                physical: keyboard::key::Physical::Code(code),
                base: Some(base),
                shifted: Some(shifted),
            })
            .chain(
                punctuation
                    .0
                    .chars()
                    .zip(punctuation.1.chars())
                    .map(|(base, shifted)| LayoutKey {
                        physical: keyboard::key::Physical::Unidentified(
                            keyboard::key::NativeCode::Unidentified,
                        ),
                        base: Some(base),
                        shifted: Some(shifted),
                    }),
            )
            .collect()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DraftShortcut {
    pub action: workspace::GlobalShortcut,
    pub binding: ShortcutBinding,
    pub matches_pressed_key: bool,
}

pub(crate) fn warnings(
    shortcuts: &[DraftShortcut],
    pressed: Option<&keyboard::Event>,
    preview: ConflictLayout,
    active: Option<&[LayoutKey]>,
) -> HashMap<workspace::GlobalShortcut, String> {
    #[cfg(test)]
    WARNINGS_COMPUTED.with(|count| count.set(count.get() + 1));

    let mut warnings = HashMap::new();
    if let Some(event) = pressed {
        collisions(shortcuts.iter(), event, preview, &mut warnings);
        return warnings;
    }

    let keys = match preview {
        ConflictLayout::Active => active.unwrap_or_default(),
        _ => preview.preview_keys(),
    };
    if keys.is_empty() {
        return warnings;
    }
    let mut by_modifiers: [Vec<&DraftShortcut>; 16] = std::array::from_fn(|_| Vec::new());
    for shortcut in shortcuts {
        let binding = shortcut.binding;
        if matches!(binding.key, ShortcutKey::Character(_)) {
            let index = usize::from(binding.shift)
                | (usize::from(binding.control) << 1)
                | (usize::from(binding.alt) << 2)
                | (usize::from(binding.logo) << 3);
            by_modifiers[index].push(shortcut);
        }
    }
    for candidates in by_modifiers
        .iter()
        .filter(|candidates| candidates.len() > 1)
    {
        let binding = candidates[0].binding;
        if cfg!(target_os = "macos") && binding.alt && !(binding.control || binding.logo) {
            // Option can select a different symbol level than Shift.
            continue;
        }
        let mut modifiers = keyboard::Modifiers::empty();
        modifiers.set(keyboard::Modifiers::SHIFT, binding.shift);
        modifiers.set(keyboard::Modifiers::CTRL, binding.control);
        modifiers.set(keyboard::Modifiers::ALT, binding.alt);
        modifiers.set(keyboard::Modifiers::LOGO, binding.logo);
        for &LayoutKey {
            physical,
            base,
            shifted,
        } in keys
        {
            let shifted = if binding.shift { shifted } else { base };
            if shifted == base && !workspace::is_shortcut_number_row(physical) {
                continue;
            }
            let key = |character: Option<char>| {
                character.map_or(keyboard::Key::Unidentified, |character| {
                    let mut buffer = [0; 4];
                    let encoded: &str = character.encode_utf8(&mut buffer);
                    keyboard::Key::Character(encoded.into())
                })
            };
            let event = keyboard::Event::KeyPressed {
                key: key(base),
                modified_key: key(shifted),
                physical_key: physical,
                location: keyboard::Location::Standard,
                modifiers,
                text: None,
                repeat: false,
            };
            collisions(candidates.iter().copied(), &event, preview, &mut warnings);
        }
    }
    warnings
}

fn collisions<'a>(
    shortcuts: impl Iterator<Item = &'a DraftShortcut>,
    event: &keyboard::Event,
    preview: ConflictLayout,
    warnings: &mut HashMap<workspace::GlobalShortcut, String>,
) {
    let mut matching = shortcuts.filter_map(|shortcut| {
        if workspace::shortcut_event_matches_unmodified(shortcut.binding, event) {
            Some((false, shortcut))
        } else if workspace::shortcut_event_matches(shortcut.binding, event) {
            Some((true, shortcut))
        } else {
            None
        }
    });
    let (Some(first), Some(second)) = (matching.next(), matching.next()) else {
        return;
    };
    let mut matches: Vec<_> = [first, second].into_iter().chain(matching).collect();
    matches.sort_by_key(|(fallback, shortcut)| {
        let order = workspace::GLOBAL_SHORTCUT_DESCRIPTORS
            .iter()
            .position(|descriptor| descriptor.action == shortcut.action)
            .expect("shortcut descriptor");
        (*fallback, order)
    });
    for (index, &(_, loser)) in matches.iter().enumerate().skip(1) {
        let losing = workspace::shortcut_descriptor(loser.action);
        if matches[..index]
            .iter()
            .any(|(_, earlier)| earlier.action == loser.action)
        {
            continue;
        }
        let Some((_, winner)) = matches[..index].iter().find(|(_, winner)| {
            winner.binding != loser.binding
                && workspace::shortcut_descriptor(winner.action)
                    .scope
                    .overlaps(losing.scope)
        }) else {
            continue;
        };
        let winning = workspace::shortcut_descriptor(winner.action);
        // Where the winner takes the key from the loser: the panes both act in.
        use workspace::ShortcutScope::{
            Chat, Editor, Inspector, OutsideTerminal, Review, Workspace,
        };
        let scope = match (winning.scope, losing.scope) {
            (Chat, _) | (_, Chat) => Some("in chat"),
            (Review, _) | (_, Review) => Some("in pull request reviews"),
            (Editor, _) | (_, Editor) => Some("in file editors"),
            (Inspector, OutsideTerminal) | (OutsideTerminal, Inspector) => {
                Some("in panes with an inspector, except terminals")
            }
            (Inspector, _) | (_, Inspector) => Some("in panes with an inspector"),
            (OutsideTerminal, _) | (_, OutsideTerminal) => Some("outside terminals"),
            (Workspace, Workspace) => None,
        };
        let layout = match preview {
            ConflictLayout::Active => None,
            ConflictLayout::Us => Some("on US keyboards"),
            ConflictLayout::French => Some("on French AZERTY keyboards"),
        };
        let context = [layout, scope]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ");
        let context = match context.chars().next() {
            Some(first) => format!("{}{}, ", first.to_uppercase(), &context[first.len_utf8()..]),
            None => String::new(),
        };
        let warning = format!(
            "{context}{} runs {}, so {} can’t run {}. Change one of these shortcuts.",
            KeyChord::from(winner.binding),
            winning.label,
            KeyChord::from(loser.binding),
            losing.label,
        );
        warnings
            .entry(winner.action)
            .or_insert_with(|| warning.clone());
        warnings.entry(loser.action).or_insert(warning);
    }
}
