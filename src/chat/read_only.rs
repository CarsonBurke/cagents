//! Why a conversation can be read but not continued.
//!
//! A snapshot carries this as the words a reader sees, since what it can say
//! on the wire is fixed. Each kind that needs its own way on is written in
//! one sentence of its own here and read back from it here, so nothing else
//! has to look at the words.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Why a conversation shows its saved history with no agent to continue it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum ReadOnlyReason {
    /// The folder it ran in no longer exists. It can continue once the
    /// folder is back.
    FolderMissing(PathBuf),
    /// Anything else, in words for the reader.
    Other(String),
}

impl ReadOnlyReason {
    /// What a saved conversation says when nothing keeps it from continuing
    /// but that no agent runs it.
    pub const NOT_STARTED: &str =
        "Saved conversation history is read-only; no provider was started.";
}

/// How the folder is named between the words around it, newest first. A
/// daemon still running from before an update writes the older one.
const FOLDER_MISSING: [(&str, &str); 2] = [
    (
        "This conversation ran in ",
        ", which no longer exists. Restore that folder to continue it.",
    ),
    (
        "The saved working directory ",
        " is unavailable. Conversation history is read-only.",
    ),
];

impl std::fmt::Display for ReadOnlyReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FolderMissing(folder) => {
                let (before, after) = FOLDER_MISSING[0];
                write!(formatter, "{before}{}{after}", folder.display())
            }
            Self::Other(words) => formatter.write_str(words),
        }
    }
}

impl From<ReadOnlyReason> for String {
    fn from(reason: ReadOnlyReason) -> Self {
        match reason {
            ReadOnlyReason::Other(words) => words,
            missing => missing.to_string(),
        }
    }
}

impl From<String> for ReadOnlyReason {
    fn from(words: String) -> Self {
        FOLDER_MISSING
            .iter()
            .find_map(|(before, after)| words.strip_prefix(before)?.strip_suffix(after))
            .filter(|folder| !folder.is_empty())
            .map(|folder| Self::FolderMissing(folder.into()))
            .unwrap_or(Self::Other(words))
    }
}

impl From<&str> for ReadOnlyReason {
    fn from(words: &str) -> Self {
        words.to_owned().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_folder_is_read_back_from_what_a_snapshot_carries() {
        for folder in ["/work/shed", "/work/a, which no longer exists. b", "/"] {
            let reason = ReadOnlyReason::FolderMissing(folder.into());
            let words = String::from(reason.clone());
            assert!(words.contains(folder), "{words}");
            assert_eq!(ReadOnlyReason::from(words), reason);
        }
    }

    #[test]
    fn an_older_daemon_still_says_which_folder_is_missing() {
        assert_eq!(
            ReadOnlyReason::from(
                "The saved working directory /work/shed is unavailable. Conversation history is read-only."
            ),
            ReadOnlyReason::FolderMissing("/work/shed".into())
        );
    }

    #[test]
    fn any_other_reason_keeps_its_words() {
        for words in [
            "This automation run has finished.",
            "The saved working directory is unavailable. Conversation history is read-only.",
            "",
        ] {
            let reason = ReadOnlyReason::from(words);
            assert_eq!(reason, ReadOnlyReason::Other(words.into()));
            assert_eq!(String::from(reason), words);
        }
    }

    /// The event is written as it was before the reason had kinds.
    #[test]
    fn the_event_still_holds_the_reason_as_text() {
        let event = super::super::Event::ReadOnlyHistory {
            reason: ReadOnlyReason::FolderMissing("/work/shed".into()),
        };
        let written = serde_json::to_value(&event).unwrap();
        assert_eq!(
            written,
            serde_json::json!({"ReadOnlyHistory": {
                "reason": "This conversation ran in /work/shed, which no longer exists. Restore that folder to continue it."
            }})
        );
        assert_eq!(
            serde_json::from_value::<super::super::Event>(written).unwrap(),
            event
        );
    }
}
