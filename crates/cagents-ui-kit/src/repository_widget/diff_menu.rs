//! The menu of a comparison's selected lines, for a repository pane's diffs and
//! those a chat shows.
use super::DiffTextCommand;
use crate::text_selection::document::{Document, selected_text_where};
use cosmic::iced::Length;
use cosmic::iced::keyboard::{Key, key::Named};
use cosmic::widget::menu::{self, Item, KeyBind, key_bind::Modifier};
use cosmic::{Element, widget};
use std::{borrow::Cow, collections::HashMap};

/// An entry's name, what it does, and why it can't be used, if it can't.
pub type Entry = (Cow<'static, str>, DiffTextCommand, Option<&'static str>);

/// The entries that copy, with why each of the copies that name lines can't
/// be used. `mixed` is whether removed lines are selected beside others.
#[must_use]
pub fn copy_entries(
    mixed: bool,
    copy: Option<&'static str>,
    patch: Option<&'static str>,
    reference: Option<&'static str>,
) -> Vec<Entry> {
    let mut entries = vec![("Copy".into(), DiffTextCommand::Copy, copy)];
    if mixed {
        entries.push((
            "Copy without removed lines".into(),
            DiffTextCommand::CopyWithoutRemoved,
            None,
        ));
    }
    entries.extend([
        ("Copy as patch".into(), DiffTextCommand::CopyPatch, patch),
        (
            "Copy line reference".into(),
            DiffTextCommand::CopyReference,
            reference,
        ),
    ]);
    entries
}

/// The menu of `groups` of entries, each choice sent as `on_command` has it.
/// Space and Delete are shown only while there is a `selection` for them to
/// stage or revert.
pub fn text_menu<M: Clone + 'static>(
    groups: Vec<Vec<Entry>>,
    selection: bool,
    on_command: &dyn Fn(DiffTextCommand) -> M,
) -> Vec<menu::Tree<M>> {
    let mut items = Vec::new();
    let mut refused = Vec::new();
    for group in groups {
        if !items.is_empty() {
            items.push(Item::Divider);
        }
        for (label, command, refusal) in group {
            let choice = Choice(command, on_command);
            items.push(match refusal {
                None => Item::Button(label, None, choice),
                Some(refusal) => {
                    refused.push((items.len(), label.clone(), refusal));
                    Item::ButtonDisabled(label, None, choice)
                }
            });
        }
    }
    let chord = |key: &str, command| {
        let chord = KeyBind {
            modifiers: vec![Modifier::Ctrl],
            key: Key::Character(key.into()),
        };
        (chord, Choice(command, on_command))
    };
    let alone = |key, command| {
        let modifiers = Vec::new();
        (KeyBind { modifiers, key }, Choice(command, on_command))
    };
    let mut keys = HashMap::from([
        chord("c", DiffTextCommand::Copy),
        chord("a", DiffTextCommand::SelectAll),
        chord("f", DiffTextCommand::Find),
    ]);
    if selection {
        keys.extend([
            alone(Key::Character(" ".into()), DiffTextCommand::StageLines),
            alone(Key::Named(Named::Delete), DiffTextCommand::RevertLines),
        ]);
    }
    let mut trees = menu::items(&keys, items);
    for (index, label, refusal) in refused {
        trees[index] = refused_entry(label, refusal, None);
    }
    trees
}

/// The selected text of `document` without its removed lines, when it has
/// both kinds.
pub fn text_without_removed<D: Document + ?Sized>(
    document: &D,
    removed: impl Fn(usize) -> bool,
) -> Option<String> {
    let selection = document.selection()?;
    let (start, end) = selection.ends();
    let mut lines =
        (start.row..=end.row).filter(|row| document.line(selection.side, *row).is_some());
    let first = removed(lines.next()?);
    lines
        .any(|row| removed(row) != first)
        .then(|| selected_text_where(document, |row| !removed(row)))
        .flatten()
}

/// A greyed menu entry with the reason it can't be used beneath its name.
pub(crate) fn refused_entry<M: Clone + 'static>(
    label: impl Into<Cow<'static, str>>,
    refusal: impl Into<Cow<'static, str>>,
    icon: Option<widget::icon::Handle>,
) -> menu::Tree<M> {
    let (label, refusal) = (label.into(), refusal.into());
    let name = format!("{label}. {refusal}");
    menu::Tree::from(Element::from(
        menu::menu_button(vec![
            // An icon takes the room the menu's own entries leave for one.
            match icon {
                Some(icon) => widget::icon(icon).size(14).into(),
                None => widget::space::horizontal().width(14).into(),
            },
            widget::space::horizontal()
                .width(cosmic::theme::spacing().space_xxs)
                .into(),
            widget::column::with_children([
                widget::text(label).into(),
                crate::design::caption(refusal).into(),
            ])
            .into(),
        ])
        // As tall as its words, since a long reason wraps.
        .height(Length::Shrink)
        .padding([6, 16]),
    ))
    .named(name)
}

/// A command as the native menu takes one.
struct Choice<'a, M>(DiffTextCommand, &'a dyn Fn(DiffTextCommand) -> M);

impl<M> Clone for Choice<'_, M> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M> Copy for Choice<'_, M> {}

impl<M> PartialEq for Choice<'_, M> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<M> Eq for Choice<'_, M> {}

impl<M> menu::Action for Choice<'_, M> {
    type Message = M;

    fn message(&self) -> M {
        self.1(self.0)
    }
}
