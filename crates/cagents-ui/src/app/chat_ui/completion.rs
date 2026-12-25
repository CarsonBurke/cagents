//! Which commands the application offers alongside the provider's own.

use crate::{chat::Snapshot, editor_history::TextChange};
use cagents_ui_composer::completion;
use cosmic::widget::text_editor::Position;
use std::sync::Arc;

use super::{
    COMPACT_COMMAND, PERMISSIONS_COMMAND, RESUME_COMMAND, Runtime, permissions_available,
    side_question,
};

pub(super) use crate::chat::compose::{COMMAND_SIGIL, from_leading_skill, invocations, unloaded};
#[cfg(test)]
pub(super) use cagents_ui_composer::completion::FILE_MATCHES;
pub(super) use cagents_ui_composer::completion::{
    Candidate, Kind, State, Token, apply, file_candidates, file_matches,
};

/// The draft revision and replacement range that produced a list of rows.
#[derive(Debug)]
pub struct Source {
    pub(super) revision: u64,
    pub(super) token: Token,
}

#[derive(Clone, Debug)]
pub struct Choice {
    pub(super) source: Arc<Source>,
    pub(super) insertion: String,
}

pub(super) enum ChoiceResult {
    Applied,
    AlreadySpelled,
    Stale,
}

/// A run of consecutive, single-character insertions witnessed by the editor.
/// This lets a pending Enter recognize its word being finished in place.
#[derive(Clone, Copy, Debug)]
pub(super) struct Typing {
    since: u64,
    revision: u64,
    end: Position,
}

impl Typing {
    pub(super) fn extend(
        previous: Option<Self>,
        before: u64,
        revision: u64,
        change: &TextChange,
    ) -> Option<Self> {
        if revision != before.wrapping_add(1)
            || !change.removed.is_empty()
            || !change.inserted_breaks.is_empty()
            || change.inserted.chars().count() != 1
        {
            return None;
        }
        let since = previous
            .filter(|run| run.revision == before && run.end == change.start)
            .map_or(before, |run| run.since);
        Some(Self {
            since,
            revision,
            end: change.inserted_end(),
        })
    }

    fn finishes(self, source: &Source, token: &Token, revision: u64) -> bool {
        let typed = revision.wrapping_sub(source.revision);
        self.revision == revision
            && typed <= revision.wrapping_sub(self.since)
            && source.token.tail.is_empty()
            && self.end == (Position { line: token.line, column: token.end })
            // Each intervening revision inserted exactly one character in
            // the same run. All of them must be the suffix just spelled.
            && token.query.strip_prefix(&source.token.query).is_some_and(|suffix| {
                suffix.chars().count() as u64 == typed
            })
    }
}

impl Runtime {
    pub(super) fn complete(&mut self, choice: &Choice, by_enter: bool) -> ChoiceResult {
        let source = &choice.source;
        let Some((token, rows)) = self.completion() else {
            return ChoiceResult::Stale;
        };
        if (token.line, token.start, token.sigil)
            != (source.token.line, source.token.start, source.token.sigil)
        {
            return ChoiceResult::Stale;
        }
        let Some(row) = rows.iter().find(|row| row.insertion == choice.insertion) else {
            return ChoiceResult::Stale;
        };
        let same_revision = source.revision == self.revision;
        // Characters typed onto the end of the same word since the row was
        // drawn, as when a key lands in the frame after a keystroke. The row
        // is still offered for the longer word, so it is the word the person
        // is completing, not another one the caret has moved to.
        let extended = !same_revision
            && self
                .completion_typing
                .is_some_and(|typing| typing.finishes(source, &token, self.revision));
        if ((same_revision && token == source.token) || extended)
            && (!by_enter
                || self
                    .completion
                    .enter_chooses(&token, row, &self.snapshot.skills))
        {
            self.apply_completion(&token, &choice.insertion);
            ChoiceResult::Applied
        } else if by_enter
            && (if same_revision {
                token.end == source.token.end
            } else {
                extended
            })
            && token.spells(row, &self.snapshot.skills)
        {
            ChoiceResult::AlreadySpelled
        } else {
            ChoiceResult::Stale
        }
    }
}

pub(super) fn sigils(snapshot: &Snapshot) -> Vec<char> {
    completion::sigils(&snapshot.skills)
}

pub(super) fn candidates<'a>(snapshot: &'a Snapshot, token: &Token) -> Vec<Candidate<'a>> {
    completion::candidates(
        &snapshot.skills,
        token,
        |name| other_names(snapshot, name),
        || commands(snapshot),
    )
}

/// What else a command is found by: `/permissions`, which chooses a chat's
/// mode, by the name of the mode Claude Code calls Don't ask, and by that.
fn other_names(snapshot: &Snapshot, name: &str) -> &'static [&'static str] {
    if name == PERMISSIONS_COMMAND && offers_allowed_only(snapshot) {
        &["Allowed actions only", "Don't ask"]
    } else {
        &[]
    }
}

/// Whether the chat can be put in the mode Claude Code calls Don't ask.
pub(super) fn offers_allowed_only(snapshot: &Snapshot) -> bool {
    snapshot
        .capabilities
        .permission_modes
        .iter()
        .any(|mode| mode == "dontAsk")
}

fn commands(snapshot: &Snapshot) -> impl Iterator<Item = (&str, &str)> {
    let permissions = permissions_available(snapshot);
    let provider_commands = snapshot
        .commands
        .iter()
        .map(|command| {
            (
                command.name.trim_start_matches(COMMAND_SIGIL),
                command.description.as_str(),
            )
        })
        // Reserve names that the application interprets itself. Permissions
        // still goes to the provider when the native panel is unavailable.
        .filter(move |(name, _)| {
            !name.eq_ignore_ascii_case(RESUME_COMMAND)
                && !name.eq_ignore_ascii_case(side_question::COMMAND)
                && !(permissions && name.eq_ignore_ascii_case(PERMISSIONS_COMMAND))
        });
    let compact = (snapshot.capabilities.compact
        && !snapshot
            .commands
            .iter()
            .any(|command| command.name.trim_start_matches(COMMAND_SIGIL) == COMPACT_COMMAND))
    .then_some((COMPACT_COMMAND, "Summarize earlier turns to free context"));

    provider_commands
        .chain([(RESUME_COMMAND, "Return to a saved chat")])
        .chain(compact)
        .chain(permissions.then_some((
            PERMISSIONS_COMMAND,
            "Resolve blocked tools and manage permissions",
        )))
        .chain(
            (snapshot.capabilities.side_questions
                && snapshot.read_only_reason.is_none()
                && (!snapshot.exited || snapshot.provider_parked))
                .then_some((side_question::COMMAND, side_question::DESCRIPTION)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{Capabilities, SlashCommand};

    #[test]
    fn local_commands_replace_provider_rows_in_composer_order() {
        let snapshot = Snapshot {
            commands: [
                ("/Resume", "Provider's picker"),
                ("/PERMISSIONS", "Provider's permissions"),
                ("/BTW", "Provider's side question"),
                ("/review", "Review the diff"),
            ]
            .map(|(name, description)| SlashCommand {
                name: name.into(),
                description: description.into(),
            })
            .to_vec(),
            capabilities: Capabilities {
                compact: true,
                permission_modes: vec!["auto".into()],
                side_questions: true,
                ..Capabilities::default()
            },
            ..Snapshot::default()
        };

        assert_eq!(
            commands(&snapshot).collect::<Vec<_>>(),
            [
                ("review", "Review the diff"),
                ("resume", "Return to a saved chat"),
                ("compact", "Summarize earlier turns to free context"),
                (
                    "permissions",
                    "Resolve blocked tools and manage permissions"
                ),
                ("btw", "Ask a quick question that stays out of the chat"),
            ]
        );
    }

    /// `/permissions` is where a mode is chosen, so the names of the mode
    /// Claude Code calls Don't ask lead to it: in a draft, and in the `+`
    /// menu's search, which takes spaces and apostrophes too.
    #[test]
    fn a_permission_mode_s_names_find_the_permissions_command() {
        let found = |modes: &[&str], query: &str| {
            let snapshot = Snapshot {
                capabilities: Capabilities {
                    permission_modes: modes.iter().map(|mode| (*mode).into()).collect(),
                    ..Capabilities::default()
                },
                ..Snapshot::default()
            };
            let token = Token {
                line: 0,
                start: 0,
                end: 1 + query.len(),
                sigil: COMMAND_SIGIL,
                query: query.into(),
                tail: String::new(),
                leading: true,
            };
            candidates(&snapshot, &token)
                .into_iter()
                .map(|row| row.insertion.into_owned())
                .collect::<Vec<_>>()
        };
        let label = crate::chat::permission_mode::label(crate::agent::Provider::Claude, "dontAsk");
        for query in [
            label,
            "allowed",
            "dontAsk",
            "dontask",
            "dont-ask",
            "don't ask",
            "don’t ask",
        ] {
            assert_eq!(found(&["manual", "dontAsk"], query), ["/permissions"]);
            // A chat without the mode has nowhere to lead.
            assert!(found(&["readOnly", "yolo"], query).is_empty(), "{query}");
        }
    }

    #[test]
    fn resume_is_reserved_and_unavailable_permissions_stay_with_provider() {
        let snapshot = Snapshot {
            commands: [
                ("/resume", "Provider's picker"),
                ("/permissions", "Provider's permissions"),
                ("/compact", "Provider's compaction"),
            ]
            .map(|(name, description)| SlashCommand {
                name: name.into(),
                description: description.into(),
            })
            .to_vec(),
            capabilities: Capabilities {
                compact: true,
                ..Capabilities::default()
            },
            ..Snapshot::default()
        };

        assert_eq!(
            commands(&snapshot).collect::<Vec<_>>(),
            [
                ("permissions", "Provider's permissions"),
                ("compact", "Provider's compaction"),
                ("resume", "Return to a saved chat"),
            ]
        );
    }
}
