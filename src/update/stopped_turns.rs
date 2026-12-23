//! The turns updates have interrupted, by the names their providers gave them.
//!
//! A provider records only that a turn was interrupted, which reads as the
//! person's own stop. The update knows better, but its records go when later
//! ones replace them, so what they say of these turns is kept here for as
//! long as the conversations may be read.
use super::{
    InstallLayout, UpdateError,
    in_flight::{Fate, ResumePoint},
    locate, read_job, read_private, recovery, write_state_file,
};
use std::{collections::HashSet, fs, io, path::Path};

const FILE: &str = "turns-stopped-by-updates.json";
const LIMIT: u64 = 512 * 1024;
/// The latest turns kept. One update interrupts at most a turn a conversation.
const MAX_TURNS: usize = 1024;

/// Keep the turns the last update interrupted. A replacement service calls
/// this before it opens any conversation again. The version that started the
/// update has saved its record by then, whichever version that was.
pub fn keep() -> Result<(), UpdateError> {
    let InstallLayout { prefix, .. } = match locate(&crate::process::current_executable()?) {
        Ok(layout) => layout,
        Err(UpdateError::UnsupportedInstallation) => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(directories) = crate::instance::project_dirs() else {
        return Ok(());
    };
    keep_from(&prefix.join(".update"), directories.data_local_dir())
}

fn keep_from(state: &Path, root: &Path) -> Result<(), UpdateError> {
    let Some(job) = read_job(state)? else {
        return Ok(());
    };
    let mut kept = read(root)?;
    // The job says what became of the conversations only once it has ended,
    // which on Linux is after they are open again. Its worker recorded the
    // same before it let the replacement service start.
    #[cfg(target_os = "linux")]
    let recorded = super::linux_handoff::recorded_outcomes(state, &job.id)?;
    #[cfg(not(target_os = "linux"))]
    let recorded = Vec::new();
    let mut stopped: Vec<_> = job
        .in_flight
        .into_iter()
        .chain(recorded)
        // Work a turn left running can be interrupted after the person
        // stopped the turn itself.
        .filter(|outcome| outcome.fate == Fate::Interrupted && outcome.work.turn)
        .filter_map(|outcome| Some((outcome.work.id, outcome.resume_point?)))
        .filter(|(_, point)| !kept.contains(point))
        .collect();
    if stopped.is_empty() {
        return Ok(());
    }
    let census = recovery::Census::load(&recovery::census_path(state, &job.id))?;
    stopped.retain(|(id, point)| {
        census
            .chat_launch(*id)
            .is_some_and(|launch| point.names_last_turn(launch))
    });
    if stopped.is_empty() {
        return Ok(());
    }
    for (_, point) in stopped {
        if !kept.contains(&point) {
            kept.push(point);
        }
    }
    kept.drain(..kept.len().saturating_sub(MAX_TURNS));
    fs::create_dir_all(root)?;
    write_state_file(root, FILE, &kept)
}

fn read(root: &Path) -> Result<Vec<ResumePoint>, UpdateError> {
    match read_private(&root.join(FILE), LIMIT) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// The turns kept under `root`, each by the name [`ResumePoint`] knows it by.
/// Providers name turns uniquely, and a copied conversation keeps the names,
/// so they need no conversation beside them.
pub fn load(root: &Path) -> HashSet<String> {
    match read(root) {
        Ok(points) => points.into_iter().map(ResumePoint::into_turn).collect(),
        Err(error) => {
            tracing::warn!(%error, "Cannot read which turns updates stopped");
            HashSet::new()
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{agent::Provider, model::TerminalId, update::UpdateJob};
    use serde_json::{Value, json};
    use std::io::Write as _;

    const JOB: &str = "4a6def45-da52-4c57-a1bc-1932312dab8e";

    struct Chat {
        id: TerminalId,
        provider: Provider,
        session: String,
        turn: String,
    }

    impl Chat {
        fn new(provider: Provider) -> Self {
            Self {
                id: TerminalId::new(),
                provider,
                session: uuid::Uuid::new_v4().to_string(),
                turn: uuid::Uuid::new_v4().to_string(),
            }
        }

        fn outcome(&self, turn: bool, fate: Fate) -> Value {
            json!({
                "id": self.id, "turn": turn, "label": "Fix the login test", "fate": fate,
                "resume_point": {
                    "provider": self.provider, "session": self.session, "turn": self.turn,
                },
            })
        }

        /// As the census holds a conversation begun in the window, which
        /// was launched before its provider named it.
        fn census(&self, home: &Path) -> Value {
            serde_json::to_value(crate::chat::Session {
                id: self.id,
                launch: crate::chat::Launch {
                    provider: self.provider,
                    session_id: None,
                    recipe: crate::model::LaunchRecipe {
                        program: self.provider.executable().into(),
                        arguments: Vec::new(),
                        working_directory: home.to_owned(),
                        environment: [("HOME".into(), home.to_string_lossy().into_owned())].into(),
                        unset_environment: Default::default(),
                    },
                    draft_model: None,
                },
                proof: None,
                terminal: None,
                owned_codex_listener: None,
                native_continuity: Default::default(),
            })
            .unwrap()
        }

        fn rollout(&self, home: &Path, turns: &[(&str, &str)]) {
            let day = home.join(".codex/sessions/2026/12/23");
            fs::create_dir_all(&day).unwrap();
            let name = format!("rollout-2026-12-23T00-00-00-{}.jsonl", self.session);
            let mut file = fs::File::create(day.join(name)).unwrap();
            let header =
                json!({"type":"session_meta", "payload":{"id":self.session, "source":"cli"}});
            writeln!(file, "{header}").unwrap();
            for (kind, turn) in turns {
                let row = json!({"type":"event_msg", "payload":{"type":kind, "turn_id":turn}});
                writeln!(file, "{row}").unwrap();
            }
        }
    }

    fn save_job(state: &Path, in_flight: &[Value]) {
        let job: UpdateJob = serde_json::from_value(json!({
            "id": JOB, "version": "0.2.20", "phase": "Installing",
            "message": "Starting the installed application",
            "log_path": state.join("update.log"), "in_flight": in_flight,
        }))
        .unwrap();
        write_state_file(state, "status.json", &job).unwrap();
    }

    fn save_census(state: &Path, chats: &[Value]) {
        let census = json!({
            "version": 1, "transaction": JOB,
            "source": crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("original"),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: crate::model::HostIncarnation::new("original"),
            },
            "terminals": [], "chats": chats,
        });
        write_state_file(state, &format!("{JOB}.census.json"), &census).unwrap();
    }

    /// 0.2.19 leaves its worker's record beside a job that says nothing of
    /// the conversations yet.
    #[test]
    fn the_turns_an_older_version_interrupted_are_known_before_its_job_ends() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let (state, root) = (base.join("state"), base.join("data"));
        fs::create_dir_all(&state).unwrap();
        let claude = Chat::new(Provider::Claude);
        let codex = Chat::new(Provider::Codex);
        // Only its background work was interrupted, so its turn had ended.
        let resting = Chat::new(Provider::Claude);
        let continued = Chat::new(Provider::Claude);
        // The turn known here is one before the last, which had no input.
        let compacting = Chat::new(Provider::Codex);
        // A long turn's start lies before the end of the file that is read.
        codex.rollout(&base, &[("turn_aborted", &codex.turn)]);
        let last = uuid::Uuid::new_v4().to_string();
        compacting.rollout(
            &base,
            &[
                ("task_started", &compacting.turn),
                ("turn_aborted", &compacting.turn),
                ("task_started", &last),
                ("turn_aborted", &last),
            ],
        );
        save_job(&state, &[]);
        let chats = [&claude, &codex, &resting, &continued, &compacting];
        save_census(&state, &chats.map(|chat| chat.census(&base)));
        let entry = |outcome| json!({"outcome": outcome, "disposition": null});
        let work = json!({
            "handoff_digest": "a".repeat(64),
            "entries": [
                entry(claude.outcome(true, Fate::Interrupted)),
                entry(codex.outcome(true, Fate::Interrupted)),
                entry(resting.outcome(false, Fate::Interrupted)),
                entry(continued.outcome(true, Fate::Unknown)),
                entry(compacting.outcome(true, Fate::Interrupted)),
            ],
        });
        write_state_file(&state, &format!("{JOB}.linux-handoff-work.json"), &work).unwrap();

        keep_from(&state, &root).unwrap();
        let expected = HashSet::from([claude.turn.clone(), codex.turn.clone()]);
        assert_eq!(load(&root), expected);

        // Neither another start nor the next update forgets them.
        keep_from(&state, &root).unwrap();
        let next = Chat::new(Provider::Claude);
        save_census(&state, &[next.census(&base)]);
        save_job(&state, &[next.outcome(true, Fate::Interrupted)]);
        keep_from(&state, &root).unwrap();
        assert_eq!(read(&root).unwrap().len(), 3);
        assert!(load(&root).is_superset(&expected));
        assert!(load(&root).contains(&next.turn));
    }

    #[test]
    fn without_an_update_no_turn_is_known() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let root = directory.path().join("data");
        keep_from(directory.path(), &root).unwrap();
        assert!(load(&root).is_empty());
        assert!(!root.exists());
    }
}
