//! The stops updates have made, by the names providers' transcripts give them.
//!
//! A provider records only that a turn was interrupted, which reads as the
//! person's own stop. The update's records tell which conversations it
//! interrupted and when, but later ones replace them, so the stops made then
//! are kept here for as long as the conversations may be read.
use super::{
    InstallLayout, UpdateError,
    in_flight::Fate,
    locate, read_job, read_private, recovery,
    resume_point::{latest_records, open_native_history},
    write_state_file,
};
use crate::{agent::Provider, chat::Launch};
use std::{
    collections::HashSet,
    fs, io,
    path::Path,
    time::{Duration, SystemTime},
};

const FILE: &str = "turns-stopped-by-updates.json";
const LIMIT: u64 = 512 * 1024;
/// The latest stops kept. One update makes few in any conversation.
const MAX_STOPS: usize = 1024;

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
    // The job says what became of the conversations only once it has ended,
    // which on Linux is after they are open again. Its worker recorded the
    // same before it let the replacement service start.
    #[cfg(target_os = "linux")]
    let recorded = super::linux_handoff::recorded_outcomes(state, &job.id)?;
    #[cfg(not(target_os = "linux"))]
    let recorded: Option<(SystemTime, Vec<_>)> = None;
    let (ended, recorded) = recorded.unzip();
    let interrupted: Vec<_> = job
        .in_flight
        .into_iter()
        .chain(recorded.into_iter().flatten())
        .filter(|outcome| outcome.fate == Fate::Interrupted)
        .collect();
    if interrupted.is_empty() {
        return Ok(());
    }
    // An interrupted conversation may only have had background work left
    // after the person stopped its turn, which the record doesn't tell apart
    // from a turn. The time of each stop does. The census is saved once the
    // update is confirmed and before it interrupts anything.
    let census_path = recovery::census_path(state, &job.id);
    let since = written_at(&census_path)?;
    let until = match ended {
        Some(ended) => ended,
        None => written_at(&recovery::outcome_path(state, &job.id))?,
    };
    let census = recovery::Census::load(&census_path)?;
    let mut kept = read(root)?;
    let before = kept.len();
    for outcome in interrupted {
        let Some(launch) = census.chat_launch(outcome.work.id) else {
            continue;
        };
        let mut launch = launch.clone();
        // A conversation begun in the window has no session at its launch.
        if let Some(point) = &outcome.resume_point {
            launch.session_id = Some(point.session().to_owned());
        }
        for stop in stops_made(&launch, since, until).unwrap_or_default() {
            if !kept.contains(&stop) {
                kept.push(stop);
            }
        }
    }
    if kept.len() == before {
        return Ok(());
    }
    kept.drain(..kept.len().saturating_sub(MAX_STOPS));
    fs::create_dir_all(root)?;
    write_state_file(root, FILE, &kept)
}

fn written_at(path: &Path) -> io::Result<SystemTime> {
    fs::symlink_metadata(path)?.modified()
}

/// The stops of its own turns that the provider's transcript of `launch`
/// records between `since` and `until`.
fn stops_made(launch: &Launch, since: SystemTime, until: SystemTime) -> Option<Vec<String>> {
    let (file, len) = open_native_history(launch)?;
    let mut stops = Vec::new();
    latest_records(&file, len, |line| {
        stops.extend(
            stop(launch.provider, line)
                .filter(|(_, at)| (since..=until).contains(at))
                .map(|(id, _)| id),
        );
        false
    })?;
    Some(stops)
}

/// The stop a transcript's `line` records, by the name its reader knows it
/// by, and when it was made.
fn stop(provider: Provider, line: &[u8]) -> Option<(String, SystemTime)> {
    let mark: &[u8] = match provider {
        Provider::Claude => b"[Request interrupted by user",
        Provider::Codex => b"\"turn_aborted\"",
        _ => return None,
    };
    if !line.windows(mark.len()).any(|part| part == mark) {
        return None;
    }
    let row = serde_json::from_slice::<serde_json::Value>(line).ok()?;
    let payload = &row["payload"];
    let id = match provider {
        Provider::Claude
            if row["type"] == "user"
                && row["isSidechain"] != true
                && crate::agent::claude::stop_record(&row["message"]) =>
        {
            &row["uuid"]
        }
        Provider::Codex if row["type"] == "event_msg" && payload["type"] == "turn_aborted" => {
            &payload["turn_id"]
        }
        _ => return None,
    };
    Some((id.as_str()?.to_owned(), recorded_at(&row["timestamp"])?))
}

/// When a provider wrote a record, to the millisecond it gives.
fn recorded_at(timestamp: &serde_json::Value) -> Option<SystemTime> {
    let text = timestamp.as_str()?;
    let seconds = u64::try_from(crate::account::parse_rfc3339(text)?).ok()?;
    let millis = text
        .get(19..)
        .and_then(|rest| rest.strip_prefix('.')?.get(..3)?.parse().ok())
        .unwrap_or(0);
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(millis))
}

/// A file that cannot be understood holds nothing to keep, and must not stop
/// later updates from being recorded.
fn read(root: &Path) -> Result<Vec<String>, UpdateError> {
    let bytes = match read_private(&root.join(FILE), LIMIT) {
        Ok(bytes) => bytes,
        Err(UpdateError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(error) => return Err(error),
    };
    Ok(serde_json::from_slice(&bytes).unwrap_or_else(|error| {
        tracing::warn!(%error, "Starting the record of which turns updates stopped again");
        Vec::new()
    }))
}

/// The stops kept under `root`: a Codex one by its turn, and a Claude one by
/// the record of it. Providers name both uniquely, and a copied conversation
/// keeps the names, so they need no conversation beside them.
pub fn load(root: &Path) -> HashSet<String> {
    match read(root) {
        Ok(stops) => stops.into_iter().collect(),
        Err(error) => {
            tracing::warn!(%error, "Cannot read which turns updates stopped");
            HashSet::new()
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{model::TerminalId, update::UpdateJob};
    use serde_json::{Value, json};
    use std::{io::Write as _, os::unix::fs::PermissionsExt as _};

    const JOB: &str = "4a6def45-da52-4c57-a1bc-1932312dab8e";
    /// The update was confirmed at 10:00:00.500 and had stopped its turns by
    /// 10:00:30.
    const CONFIRMED: &str = "2026-12-23T10:00:00.500Z";
    const STOPPED: &str = "2026-12-23T10:00:30.000Z";
    const BEFORE: &str = "2026-12-23T10:00:00.400Z";
    const DURING: &str = "2026-12-23T10:00:00.600Z";
    const AFTER: &str = "2026-12-23T10:00:31.000Z";

    struct Chat {
        id: TerminalId,
        provider: Provider,
        session: String,
    }

    impl Chat {
        fn new(provider: Provider) -> Self {
            Self {
                id: TerminalId::new(),
                provider,
                session: uuid::Uuid::new_v4().to_string(),
            }
        }

        /// As the updater records an interrupted conversation: always with a
        /// turn, though the person may have stopped it with `tasks` running.
        fn outcome(&self, tasks: Value, fate: Fate) -> Value {
            json!({
                "id": self.id, "turn": true, "tasks": tasks,
                "label": "Fix the login test", "fate": fate,
                "resume_point": {
                    "provider": self.provider, "session": self.session,
                    "turn": uuid::Uuid::new_v4(),
                },
            })
        }

        /// As the census holds a conversation begun in the window, which
        /// was launched before its provider named it.
        fn census(&self, home: &Path) -> Value {
            serde_json::to_value(crate::chat::Session {
                id: self.id,
                launch: Launch {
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

        /// The provider's transcript, holding `stops` by name and time.
        fn transcript(&self, home: &Path, stops: &[(&str, Option<&str>)]) {
            let (path, header) = if self.provider == Provider::Codex {
                let name = format!("rollout-2026-12-23T00-00-00-{}.jsonl", self.session);
                (
                    home.join(".codex/sessions/2026/12/23").join(name),
                    json!({"type":"session_meta", "payload":{"id":self.session, "source":"cli"}}),
                )
            } else {
                let project = home
                    .to_str()
                    .unwrap()
                    .replace(|ch: char| !ch.is_ascii_alphanumeric(), "-");
                let name = format!("{}.jsonl", self.session);
                (
                    home.join(".claude/projects").join(project).join(name),
                    json!({"type":"user", "uuid":"prompt", "sessionId":self.session,
                        "message":{"role":"user", "content":"Fix the login test"}}),
                )
            };
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = fs::File::create(path).unwrap();
            writeln!(file, "{header}").unwrap();
            for (id, at) in stops {
                let row = if self.provider == Provider::Codex {
                    json!({"timestamp":at, "type":"event_msg", "payload":{
                        "type":"turn_aborted", "turn_id":id, "reason":"interrupted"}})
                } else {
                    json!({"timestamp":at, "type":"user", "uuid":id, "isSidechain":false,
                        "sessionId":self.session, "message":{"role":"user", "content":[
                            {"type":"text", "text":"[Request interrupted by user]"}]}})
                };
                writeln!(file, "{row}").unwrap();
            }
        }
    }

    fn save_at(state: &Path, name: &str, value: &Value, at: &str) {
        write_state_file(state, name, value).unwrap();
        let file = fs::File::open(state.join(name)).unwrap();
        file.set_modified(recorded_at(&json!(at)).unwrap()).unwrap();
    }

    /// What 0.2.19 leaves: its worker's record beside a job that says nothing
    /// of the conversations yet.
    fn save_update(state: &Path, chats: &[Value], outcomes: &[Value]) {
        fs::create_dir_all(state).unwrap();
        let job: UpdateJob = serde_json::from_value(json!({
            "id": JOB, "version": "0.2.20", "phase": "Installing",
            "message": "Starting the installed application",
            "log_path": state.join("update.log"),
        }))
        .unwrap();
        write_state_file(state, "status.json", &job).unwrap();
        let census = json!({
            "version": 1, "transaction": JOB,
            "source": crate::model::HostSessionProof {
                host_session_id: crate::model::HostSessionId::new("original"),
                boot_id: crate::daemon::read_boot_id().unwrap(),
                host_incarnation: crate::model::HostIncarnation::new("original"),
            },
            "terminals": [], "chats": chats,
        });
        save_at(state, &format!("{JOB}.census.json"), &census, CONFIRMED);
        let entries: Vec<_> = outcomes
            .iter()
            .map(|outcome| json!({"outcome": outcome, "disposition": null}))
            .collect();
        let work = json!({"handoff_digest": "a".repeat(64), "entries": entries});
        save_at(
            state,
            &format!("{JOB}.linux-handoff-work.json"),
            &work,
            STOPPED,
        );
    }

    #[test]
    fn only_the_stops_an_older_version_made_are_kept() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let (state, root) = (base.join("state"), base.join("data"));
        let claude = Chat::new(Provider::Claude);
        claude.transcript(
            &base,
            &[
                ("claude-before", Some(BEFORE)),
                ("claude-update", Some(DURING)),
                ("claude-after", Some(AFTER)),
            ],
        );
        let codex = Chat::new(Provider::Codex);
        codex.transcript(
            &base,
            &[
                ("codex-before", Some(BEFORE)),
                ("codex-update", Some(DURING)),
                ("codex-untimed", None),
            ],
        );
        // The person stopped these turns while their subagents ran on, and
        // the update then interrupted the subagents.
        let resting = [Provider::Claude, Provider::Codex].map(Chat::new);
        for chat in &resting {
            chat.transcript(&base, &[("theirs", Some(BEFORE))]);
        }
        let continued = Chat::new(Provider::Claude);
        continued.transcript(&base, &[("continued", Some(DURING))]);
        let subagent = json!([{"id": "toolu_review", "kind": "subagent", "name": "Review"}]);
        let [resting_claude, resting_codex] = &resting;
        save_update(
            &state,
            &[&claude, &codex, resting_claude, resting_codex, &continued]
                .map(|chat| chat.census(&base)),
            &[
                claude.outcome(json!([]), Fate::Interrupted),
                codex.outcome(json!([]), Fate::Interrupted),
                resting_claude.outcome(subagent.clone(), Fate::Interrupted),
                resting_codex.outcome(subagent, Fate::Interrupted),
                continued.outcome(json!([]), Fate::Unknown),
            ],
        );

        keep_from(&state, &root).unwrap();
        let expected = ["claude-update", "codex-update"].map(str::to_owned);
        assert_eq!(load(&root), HashSet::from(expected.clone()));

        // Neither another start nor the next update forgets them.
        keep_from(&state, &root).unwrap();
        assert_eq!(read(&root).unwrap().len(), 2);
        let next = Chat::new(Provider::Claude);
        next.transcript(&base, &[("next-update", Some(DURING))]);
        save_update(
            &state,
            &[next.census(&base)],
            &[next.outcome(json!([]), Fate::Interrupted)],
        );
        keep_from(&state, &root).unwrap();
        assert_eq!(read(&root).unwrap().len(), 3);
        assert!(load(&root).is_superset(&HashSet::from(expected)));
    }

    #[test]
    fn a_damaged_record_is_started_again_but_an_exposed_one_is_refused() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let (state, root) = (base.join("state"), base.join("data"));
        let chat = Chat::new(Provider::Claude);
        chat.transcript(&base, &[("update", Some(DURING))]);
        save_update(
            &state,
            &[chat.census(&base)],
            &[chat.outcome(json!([]), Fate::Interrupted)],
        );
        fs::create_dir_all(&root).unwrap();
        let path = root.join(FILE);
        fs::write(&path, "[\"cut sho").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(keep_from(&state, &root).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"[\"cut sho");

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        keep_from(&state, &root).unwrap();
        assert_eq!(load(&root), HashSet::from(["update".to_owned()]));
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
