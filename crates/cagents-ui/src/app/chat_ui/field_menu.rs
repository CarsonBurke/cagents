//! The right-click menu of the message field: what its keys do to the text,
//! for a hand on the pointer.
use super::*;

/// An entry of the menu, over the draft it acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Cut(Target),
    Copy(Target),
    Paste(Target),
    SelectAll { target: Target, read_only: bool },
}

impl Entry {
    fn label(self) -> &'static str {
        match self {
            Self::Cut(_) => "Cut",
            Self::Copy(_) => "Copy",
            Self::Paste(_) => "Paste",
            Self::SelectAll { .. } => "Select all",
        }
    }
}

impl widget::menu::Action for Entry {
    type Message = Message;

    fn message(&self) -> Message {
        action(match *self {
            Self::Cut(target) => Action::CopyFromComposer(target, true),
            Self::Copy(target) => Action::CopyFromComposer(target, false),
            Self::Paste(target) => Action::Paste(target),
            Self::SelectAll {
                target,
                read_only: false,
            } => Action::Composer(target, text_editor::Action::SelectAll),
            Self::SelectAll {
                target,
                read_only: true,
            } => Action::ReadComposer(target, text_editor::Action::SelectAll),
        })
    }
}

impl Runtime {
    /// What the menu offers for the draft as it is: what would do nothing is
    /// left out.
    pub(super) fn field_entries(&self, target: Target, read_only: bool) -> Vec<Entry> {
        let selected = self.composer.selection_span().selection.is_some();
        let mut entries = Vec::with_capacity(4);
        if selected && !read_only {
            entries.push(Entry::Cut(target));
        }
        if selected {
            entries.push(Entry::Copy(target));
        }
        if !read_only {
            entries.push(Entry::Paste(target));
        }
        // The text, without the quotes above it.
        if !(*self.composer).is_empty() {
            entries.push(Entry::SelectAll { target, read_only });
        }
        entries
    }

    /// The message field `editor` with its menu.
    pub(super) fn with_field_menu<'a>(
        &'a self,
        editor: Element<'a, Message>,
        target: Target,
        read_only: bool,
    ) -> Element<'a, Message> {
        crate::interaction::context_menu_beneath(target, editor, move || {
            widget::menu::items(
                &HashMap::new(),
                self.field_entries(target, read_only)
                    .into_iter()
                    .map(|entry| widget::menu::Item::Button(entry.label(), None, entry))
                    .collect(),
            )
        })
    }
}
