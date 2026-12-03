//! Which commands the application offers alongside the provider's own.

use crate::chat::Snapshot;
use cagents_ui_composer::completion;

use super::{
    COMPACT_COMMAND, PERMISSIONS_COMMAND, RESUME_COMMAND, permissions_available, side_question,
};

#[cfg(test)]
pub(super) use cagents_ui_composer::completion::FILE_MATCHES;
pub(super) use cagents_ui_composer::completion::{
    COMMAND_SIGIL, Candidate, Kind, State, Token, apply, file_candidates, file_matches,
    from_leading_skill, invocations, unloaded,
};

pub(super) fn sigils(snapshot: &Snapshot) -> Vec<char> {
    completion::sigils(&snapshot.skills)
}

pub(super) fn candidates<'a>(snapshot: &'a Snapshot, token: &Token) -> Vec<Candidate<'a>> {
    completion::candidates(&snapshot.skills, token, || {
        commands(snapshot, super::super::resume_ui::available())
    })
}

fn commands(snapshot: &Snapshot, can_resume: bool) -> impl Iterator<Item = (&str, &str)> {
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
        .chain(can_resume.then_some((RESUME_COMMAND, "Return to a saved conversation")))
        .chain(compact)
        .chain(permissions.then_some((
            PERMISSIONS_COMMAND,
            "Resolve blocked tools and manage permissions",
        )))
        .chain(
            (snapshot.capabilities.side_questions && !snapshot.exited)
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
            commands(&snapshot, true).collect::<Vec<_>>(),
            [
                ("review", "Review the diff"),
                ("resume", "Return to a saved conversation"),
                ("compact", "Summarize earlier turns to free context"),
                (
                    "permissions",
                    "Resolve blocked tools and manage permissions"
                ),
                (
                    "btw",
                    "Ask a quick question that stays out of the conversation"
                ),
            ]
        );
    }

    #[test]
    fn a_device_window_reserves_resume_and_unavailable_permissions_stay_with_provider() {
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
            commands(&snapshot, false).collect::<Vec<_>>(),
            [
                ("permissions", "Provider's permissions"),
                ("compact", "Provider's compaction"),
            ]
        );
    }
}
