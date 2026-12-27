//! Who stopped each turn cagents asked a provider to stop, by the ID of the
//! marker the turn's stop leaves in the transcript, for as long as the
//! conversation is kept.
//!
//! A provider records any interruption as the person's, whoever asked for
//! it: Claude Code writes "[Request interrupted by user]" and Codex an
//! aborted turn, for the person's Stop as much as for an agent's or for
//! cagents closing the conversation. So who did is kept here, once the stop
//! is seen, and the marker says so whenever the conversation is read again.
//!
//! Each provider's are kept apart, beside the conversation's other facts, so
//! that they are collected with them.
use super::saved;
use crate::chat::StopCause;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, io, path::Path};

/// What a stop of a turn left: its marker's ID, and who asked for it.
#[derive(Debug, Deserialize, Serialize)]
struct Recorded {
    marker: String,
    by: StopCause,
}

fn validate_session(scope: &str) -> Result<(), String> {
    if saved::is_session_id(scope) {
        Ok(())
    } else {
        Err("A conversation's ID must be a canonical lowercase UUID".into())
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
struct Claude(Recorded);

impl saved::Fact for Claude {
    const KIND: &'static str = saved::CLAUDE_STOP_CAUSES;
    const LABEL: &'static str = "Claude stop cause";
    fn validate_scope(scope: &str) -> Result<(), String> {
        validate_session(scope)
    }
    fn identity(&self) -> String {
        self.0.marker.clone()
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
struct Codex(Recorded);

impl saved::Fact for Codex {
    const KIND: &'static str = saved::CODEX_STOP_CAUSES;
    const LABEL: &'static str = "Codex stop cause";
    fn validate_scope(scope: &str) -> Result<(), String> {
        validate_session(scope)
    }
    fn identity(&self) -> String {
        self.0.marker.clone()
    }
}

/// The causes of a conversation's stops, by marker ID.
pub(crate) type Causes = HashMap<String, StopCause>;

/// Keeps that `by` stopped the turn whose marker is `marker`, in Claude
/// Code's conversation `session`.
pub(super) fn save_claude(
    root: &Path,
    session: &str,
    marker: &str,
    by: &StopCause,
    source: Option<&saved::Source>,
) -> io::Result<()> {
    let recorded = Claude(Recorded {
        marker: marker.into(),
        by: by.clone(),
    });
    saved::save(root, session, &recorded, source)
}

/// As [`save_claude`], for Codex's thread `thread` in the Codex at `home`.
pub(super) fn save_codex(
    root: &Path,
    thread: &str,
    marker: &str,
    by: &StopCause,
    home: &Path,
) -> io::Result<()> {
    let recorded = Codex(Recorded {
        marker: marker.into(),
        by: by.clone(),
    });
    saved::save(
        root,
        thread,
        &recorded,
        Some(&saved::Source::Codex { home: home.into() }),
    )
}

/// Who stopped the turns of Claude Code's conversation `session`. What can't
/// be read says no one did.
pub(super) fn load_claude(root: Option<&Path>, session: Option<&str>) -> Causes {
    load::<Claude>(root, session, |Claude(recorded)| recorded)
}

/// As [`load_claude`], for Codex's thread `thread`.
pub(super) fn load_codex(root: Option<&Path>, thread: Option<&str>) -> Causes {
    load::<Codex>(root, thread, |Codex(recorded)| recorded)
}

fn load<T: saved::Fact>(
    root: Option<&Path>,
    session: Option<&str>,
    recorded: impl Fn(T) -> Recorded,
) -> Causes {
    let Some((root, session)) = root.zip(session.filter(|id| saved::is_session_id(id))) else {
        return Causes::new();
    };
    match saved::load::<T>(root, session) {
        Ok(facts) => facts
            .into_iter()
            .map(|fact| {
                let Recorded { marker, by } = recorded(fact);
                (marker, by)
            })
            .collect(),
        Err(error) => {
            tracing::warn!(%error, "Cannot read who stopped a conversation's turns");
            Causes::new()
        }
    }
}

/// Has each marker among `items` that says no one stopped its turn say who
/// did, where `causes` knows.
pub(crate) fn attribute<'a>(
    causes: &Causes,
    items: impl IntoIterator<Item = &'a mut crate::chat::Item>,
) {
    if causes.is_empty() {
        return;
    }
    for item in items {
        if let Some(cause) = causes.get(&item.id) {
            crate::chat::attribute_stop(item, cause);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::stopped_notice;

    const SESSION: &str = "01a2b4a7-b97e-7433-92bd-aa78999760ce";

    #[test]
    fn a_kept_cause_is_read_back_by_its_marker() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let agent = StopCause::agent("astra-coordinator");
        save_codex(
            root.path(),
            SESSION,
            "codex-stopped:turn",
            &agent,
            home.path(),
        )
        .unwrap();
        save_claude(root.path(), SESSION, "record:0", &StopCause::Person, None).unwrap();
        let codex = load_codex(Some(root.path()), Some(SESSION));
        assert_eq!(codex.len(), 1);
        assert_eq!(codex["codex-stopped:turn"], agent);
        // Each provider's are its own.
        let claude = load_claude(Some(root.path()), Some(SESSION));
        assert_eq!(claude.len(), 1);
        assert_eq!(claude["record:0"], StopCause::Person);
        assert!(load_codex(Some(root.path()), Some("not-a-session")).is_empty());
        assert!(load_codex(None, Some(SESSION)).is_empty());

        let mut items = [
            stopped_notice("codex-stopped:turn".into()),
            stopped_notice("other".into()),
        ];
        attribute(&codex, items.iter_mut());
        assert_eq!(crate::chat::stop_cause(&items[0].content), Some(agent));
        assert!(crate::chat::is_unattributed_stop(&items[1]));
    }

    /// What this version keeps, byte for byte, so that a later one that reads
    /// it is checked against it.
    #[test]
    fn a_cause_is_kept_in_these_words() {
        for (by, bytes) in [
            (StopCause::Person, r#"{"marker":"m","by":"person"}"#),
            (
                StopCause::agent("lead"),
                r#"{"marker":"m","by":{"agent":{"name":"lead"}}}"#,
            ),
            (StopCause::Cagents, r#"{"marker":"m","by":"cagents"}"#),
        ] {
            let recorded = Codex(Recorded {
                marker: "m".into(),
                by: by.clone(),
            });
            assert_eq!(serde_json::to_string(&recorded).unwrap(), bytes);
            let Codex(read) = serde_json::from_str(bytes).unwrap();
            assert_eq!(read.by, by);
        }
        // A cause a later version names can't be read here, and its marker
        // says no one stopped the turn: `load` passes over it.
        assert!(serde_json::from_str::<Codex>(r#"{"marker":"m","by":"automation"}"#).is_err());
    }
}
