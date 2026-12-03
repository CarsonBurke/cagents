//! Optional private details associated with the update's conversation census.
//!
//! Earlier builds reserialize the recovery census to verify the same
//! rollback proof. Keep these details in a separate job artifact so those
//! builds can still return to the exact original checkpoint.
use super::UpdateError;
#[cfg(any(feature = "ui", test))]
use super::in_flight::MAX_QUEUED;
use super::in_flight::ResumeData;
#[cfg(any(feature = "ui", test, feature = "update-worker"))]
use super::in_flight::{InFlight, QueuedText};
#[cfg(any(test, feature = "update-worker"))]
use super::{retention, write_state_file_through};
#[cfg(any(feature = "ui", test, feature = "update-worker"))]
use crate::chat::QueuedMessage;
#[cfg(any(test, feature = "update-worker"))]
use crate::chat::{ExitedQueue, Session, Snapshot};
use crate::model::TerminalId;
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

const FILE: &str = "resume-census.json";
// Capture holds the worker lease. A fixed path lets the next writer remove
// any private text a killed writer left before the atomic rename.
const TEMPORARY: &str = "resume-census.tmp";
const LIMIT: usize = 512 * 1024;
#[cfg(any(test, feature = "update-worker"))]
const EXITED_SCOPE_BYTES: usize = r#""exited_source":[],"#.len() + 32 * "255,".len();

#[derive(Serialize, Deserialize)]
struct Entry {
    id: TerminalId,
    queued: Vec<String>,
    details: ResumeData,
}

#[derive(Serialize, Deserialize)]
struct Saved<Entries> {
    job: String,
    entries: Entries,
}

#[cfg(any(test, feature = "update-worker"))]
pub(super) struct Capture {
    entries: Vec<Entry>,
    remaining: usize,
}

#[cfg(any(test, feature = "update-worker"))]
impl Capture {
    pub(super) fn new() -> Self {
        Self {
            entries: Vec::new(),
            // The outer object includes one canonical UUID and the array.
            remaining: LIMIT - 128,
        }
    }

    pub(super) fn observe(&mut self, work: &InFlight, snapshot: &Snapshot) {
        if work.queued.is_empty() {
            return;
        }
        let mut entry = Entry {
            id: work.id,
            queued: work.queued.clone(),
            details: ResumeData::default(),
        };
        let Ok(base) = serde_json::to_vec(&entry) else {
            return;
        };
        let overhead = base.len() + r#""queued_text":[],"#.len() + EXITED_SCOPE_BYTES + 1;
        let Some(mut remaining) = self.remaining.checked_sub(overhead) else {
            return;
        };
        // The census already bounded the queue IDs. Walk that same ordered
        // prefix for the corresponding payloads.
        let mut listed = work.queued.iter().peekable();
        for message in &snapshot.queued_messages {
            if listed.peek().is_none() {
                break;
            }
            if listed.next_if(|id| **id == message.id).is_none()
                || !message.editable
                || !message.attachments.is_empty()
                || message.text.is_empty()
                || message.text.len() > QueuedMessage::PREVIEW_BYTES
            {
                continue;
            }
            let text = QueuedText {
                id: message.id.clone(),
                text: message.text.clone(),
            };
            let Ok(encoded) = serde_json::to_vec(&text) else {
                continue;
            };
            if let Some(left) = remaining.checked_sub(encoded.len() + 1) {
                remaining = left;
                entry.details.queued_text.push(text);
            }
        }
        if !entry.details.queued_text.is_empty() {
            self.remaining = remaining;
            self.entries.push(entry);
        }
    }

    pub(super) fn contains(&self, id: TerminalId) -> bool {
        self.entries.iter().any(|entry| entry.id == id)
    }

    /// Match the initial text to the exact actor's confirmed, held input.
    /// A queue listing taken while the actor runs may include optimistic input.
    pub(super) fn confirm_exit(&mut self, source: &Session, exit: &ExitedQueue) -> bool {
        let (Some(conversation), Some(account)) = (&exit.confirmed_session, exit.account_scope)
        else {
            return false;
        };
        if source.launch.session_id.as_ref() != Some(conversation) {
            return false;
        }
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.id == source.id) else {
            return false;
        };
        let mut final_messages = std::collections::HashMap::new();
        for message in &exit.messages {
            final_messages
                .entry(message.id.as_str())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(message));
        }
        entry.details.queued_text.retain(|captured| {
            final_messages
                .get(captured.id.as_str())
                .and_then(|message| *message)
                .is_some_and(|message| {
                    message.editable
                        && message.attachments.is_empty()
                        && message.text == captured.text
                })
        });
        entry.details.exited_source = Some(ResumeData::exited_source_for(
            source.launch.provider,
            conversation,
            account,
        ));
        true
    }

    /// An exact empty queue also replaces the earlier optimistic capture.
    pub(super) fn has_confirmed_exit(&self) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.details.exited_source.is_some())
    }

    pub(super) fn save(&self, state: &Path, job: &str) -> Result<(), UpdateError> {
        if !retention::canonical_id(job) {
            return Err(super::invalid("invalid update job identifier"));
        }
        if self.entries.is_empty() {
            return clear(state);
        }
        let temporary = state.join(TEMPORARY);
        match fs::remove_file(&temporary) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        write_state_file_through(
            state,
            FILE,
            &temporary,
            &Saved {
                job: job.to_owned(),
                entries: &self.entries,
            },
        )
    }
}

/// The worker lease serializes capture and publication of a newer job.
/// Both clear any optional payload from an earlier capture.
pub(super) fn clear(state: &Path) -> Result<(), UpdateError> {
    let mut removed = false;
    for name in [TEMPORARY, FILE] {
        match fs::remove_file(state.join(name)) {
            Ok(()) => removed = true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if removed {
        fs::File::open(state)?.sync_all()?;
    }
    Ok(())
}

/// Only the UI's view of a terminal job needs access to the private data.
/// An absent, unsafe or outdated file leaves that job usable as before.
#[cfg(any(feature = "ui", test))]
pub(super) fn enrich(state: &Path, job: &mut super::UpdateJob) {
    if !job.phase.is_terminal()
        || !job
            .in_flight
            .iter()
            .any(|outcome| outcome.lost() && !outcome.work.queued.is_empty())
    {
        return;
    }
    let Ok(bytes) = super::read_private(&state.join(FILE), LIMIT as u64) else {
        return;
    };
    let Ok(saved) = serde_json::from_slice::<Saved<Vec<Entry>>>(&bytes) else {
        return;
    };
    if saved.job != job.id {
        return;
    }
    let mut entries: std::collections::HashMap<_, _> = saved
        .entries
        .into_iter()
        .map(|entry| (entry.id, entry))
        .collect();
    for outcome in &mut job.in_flight {
        if outcome.lost()
            && let Some(entry) = entries.remove(&outcome.work.id)
            && outcome.work.queued == entry.queued
        {
            outcome.resume.queued_text = attested_text(&outcome.work, entry.details.queued_text);
            if outcome.fate == super::in_flight::Fate::Ended {
                outcome.resume.exited_source = entry.details.exited_source;
            }
        }
    }
}

#[cfg(any(feature = "ui", test))]
fn attested_text(work: &InFlight, captured: Vec<QueuedText>) -> Vec<QueuedText> {
    if work.queued.len() > MAX_QUEUED || captured.len() > MAX_QUEUED {
        return Vec::new();
    }
    // A payload must name exactly one entry in the public census and exactly
    // one entry in the private file. Keep the source daemon's queue order.
    let mut by_id = std::collections::HashMap::new();
    for message in captured {
        by_id
            .entry(message.id.clone())
            .and_modify(|entry| *entry = None)
            .or_insert(Some(message));
    }
    work.queued
        .iter()
        .filter_map(|id| {
            if id.is_empty() || work.queued.iter().filter(|other| *other == id).count() != 1 {
                return None;
            }
            by_id.remove(id).flatten().filter(|message| {
                !message.text.is_empty() && message.text.len() <= QueuedMessage::PREVIEW_BYTES
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Provider;
    use crate::update::in_flight::{Fate, Outcome};
    use crate::update::{UpdateJob, UpdatePhase, UpdateRequest};
    use crate::upgrade::recovery::Census;
    use sha2::{Digest, Sha256};
    use std::ffi::OsString;
    use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};

    fn job(work: InFlight) -> UpdateJob {
        UpdateJob {
            id: uuid::Uuid::new_v4().to_string(),
            version: "1.2.3".into(),
            phase: UpdatePhase::Complete,
            message: String::new(),
            log_path: Default::default(),
            confirmation: None,
            refusal: None,
            in_flight: vec![Outcome {
                resume_point: None,
                resume_unverified: false,
                work,
                resume: ResumeData::default(),
                label: String::new(),
                fate: Fate::Restarted,
            }],
            recorded_by: None,
        }
    }

    #[test]
    fn a_private_resume_census_keeps_the_legacy_census_and_status_bytes() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let id = TerminalId::new();
        let private = "and then push\nwhen the tests pass";
        let snapshot = Snapshot {
            queued_messages: vec![QueuedMessage::new("q".into(), private.into())],
            ..Snapshot::default()
        };
        let work = InFlight::observe(id, Provider::Claude, &snapshot);
        let census = Census {
            in_flight: vec![work.clone()],
            ..Census::default()
        };
        // The previous launcher's census shape and field order. Its Ready
        // return fingerprint hashes this census as part of the reservation.
        let legacy = format!(
            r#"{{"terminals":[],"chats":[],"snapshots":[],"aliases":[],"presentations":[],"in_flight":[{{"id":"{id}","queued":["q"]}}]}}"#
        );
        let legacy_digest = Sha256::digest(legacy.as_bytes());
        let mut capture = Capture::new();
        capture.observe(&work, &snapshot);

        let mut other_job = job(work.clone());
        let mut job = job(work);
        let before = serde_json::to_vec(&job).unwrap();
        capture.save(directory.path(), &job.id).unwrap();
        let path = directory.path().join(FILE);
        let bytes = std::fs::read(&path).unwrap();
        assert!(String::from_utf8(bytes).unwrap().contains("and then push"));
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);

        enrich(directory.path(), &mut job);
        assert_eq!(job.in_flight[0].resume.queued_text[0].text, private);
        assert!(!format!("{job:?}").contains("and then push"));
        assert_eq!(serde_json::to_vec(&job).unwrap(), before);
        let wire_census = serde_json::to_vec(&census).unwrap();
        assert_eq!(wire_census, legacy.as_bytes());
        assert_eq!(Sha256::digest(&wire_census), legacy_digest);
        assert_eq!(
            serde_json::to_value(&census).unwrap()["in_flight"],
            serde_json::json!([{ "id": id, "queued": ["q"] }]),
        );

        enrich(directory.path(), &mut other_job);
        assert!(other_job.in_flight[0].resume.queued_text.is_empty());

        job.in_flight[0].resume = ResumeData::default();
        job.in_flight[0].work.queued.push("later".into());
        enrich(directory.path(), &mut job);
        assert!(job.in_flight[0].resume.queued_text.is_empty());
    }

    #[test]
    fn the_resume_offer_only_reads_unambiguous_text_for_census_ids() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let work = InFlight {
            id: TerminalId::new(),
            queued: [
                "first",
                "ambiguous",
                "ambiguous",
                "last",
                "repeated",
                "oversize",
                "empty",
            ]
            .map(str::to_owned)
            .to_vec(),
            ..InFlight::default()
        };
        let mut job = job(work.clone());
        let message = |id: &str, text: &str| QueuedText {
            id: id.into(),
            text: text.into(),
        };
        let last = message("last", "finish the job");
        let first = message("first", "start the job");
        let saved = Saved {
            job: job.id.clone(),
            entries: vec![Entry {
                id: work.id,
                queued: work.queued,
                details: ResumeData {
                    queued_text: vec![
                        last.clone(),
                        message("unknown", "does not belong to this queue"),
                        message("ambiguous", "which entry is it?"),
                        message("repeated", "one copy"),
                        first.clone(),
                        message("repeated", "another copy"),
                        message("oversize", &"x".repeat(QueuedMessage::PREVIEW_BYTES + 1)),
                        message("empty", ""),
                    ],
                    ..ResumeData::default()
                },
            }],
        };
        write_state_file_through(
            directory.path(),
            FILE,
            &directory.path().join(TEMPORARY),
            &saved,
        )
        .unwrap();

        enrich(directory.path(), &mut job);

        assert_eq!(job.in_flight[0].resume.queued_text, [first, last]);
    }

    #[test]
    fn exact_exit_confirms_only_unchanged_unambiguous_held_text() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let state = directory.path();
        let message = |id: &str, text: &str| QueuedMessage::new(id.into(), text.into());
        let keep = message("first", "begin the work");
        let later = message("last", "finish the work");
        let exit_messages = vec![
            later.clone(),
            message("edited", "the new text"),
            message("duplicate", "ambiguous"),
            message("duplicate", "another message"),
            message("new", "queued after census"),
            keep.clone(),
        ];
        let snapshot = Snapshot {
            queued_messages: vec![
                keep.clone(),
                message("delivered", "left the queue"),
                message("edited", "the old text"),
                message("duplicate", "ambiguous"),
                later.clone(),
            ],
            ..Snapshot::default()
        };
        let work = InFlight::observe(TerminalId::new(), Provider::Claude, &snapshot);
        let source = Session {
            id: work.id,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                recipe: crate::model::LaunchRecipe {
                    program: "claude".into(),
                    arguments: Vec::new(),
                    working_directory: state.into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                session_id: Some("original-conversation".into()),
                draft_model: None,
            },
            proof: None,
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let mut job = job(work.clone());
        job.in_flight[0].fate = Fate::Ended;
        let legacy = serde_json::to_vec(&job).unwrap();
        let mut capture = Capture::new();
        capture.observe(&work, &snapshot);
        capture.save(state, &job.id).unwrap();

        let mut exit = ExitedQueue {
            account_scope: None,
            confirmed_session: Some("another-conversation".into()),
            messages: exit_messages,
        };
        assert!(!capture.confirm_exit(&source, &exit));
        exit.confirmed_session.clone_from(&source.launch.session_id);
        assert!(!capture.confirm_exit(&source, &exit));
        enrich(state, &mut job);
        assert!(job.in_flight[0].resume.exited_source.is_none());
        assert_eq!(job.in_flight[0].resume.queued_text.len(), 5);

        exit.account_scope = Some([255; 32]);
        assert!(capture.confirm_exit(&source, &exit));
        capture.save(state, &job.id).unwrap();
        enrich(state, &mut job);
        let resume = &job.in_flight[0].resume;
        assert!(resume.matches_exited_source(&source.launch, [255; 32]));
        assert!(!resume.matches_exited_source(&source.launch, [0; 32]));
        let mut wrong_launch = source.launch.clone();
        wrong_launch.session_id = Some("different-conversation".into());
        assert!(!resume.matches_exited_source(&wrong_launch, [255; 32]));
        assert_eq!(
            job.in_flight[0].resume.queued_text,
            [keep, later].map(|message| QueuedText {
                id: message.id,
                text: message.text
            })
        );
        assert_eq!(serde_json::to_vec(&job).unwrap(), legacy);

        job.in_flight[0].fate = Fate::Restarted;
        job.in_flight[0].resume = ResumeData::default();
        enrich(state, &mut job);
        assert!(job.in_flight[0].resume.exited_source.is_none());
    }

    #[test]
    fn a_failed_current_job_keeps_its_text_until_an_empty_recapture_or_new_job() {
        let directory = crate::test_fixture::tempdir().unwrap();
        let state = directory.path();
        let snapshot = Snapshot {
            queued_messages: vec![QueuedMessage::new("q".into(), "keep my request".into())],
            ..Snapshot::default()
        };
        let work = InFlight::observe(TerminalId::new(), Provider::Claude, &snapshot);
        let mut failed = job(work.clone());
        failed.phase = UpdatePhase::Failed;
        let capture = || {
            let mut capture = Capture::new();
            capture.observe(&work, &snapshot);
            capture.save(state, &failed.id).unwrap();
        };

        capture();
        super::super::write_job(state, &failed).unwrap();
        let mut current = super::super::read_job(state).unwrap().unwrap();
        enrich(state, &mut current);
        assert_eq!(
            current.in_flight[0].resume.queued_text[0].text,
            "keep my request"
        );

        let write_interrupted_capture = || {
            use std::io::Write;
            let mut file = super::super::private_create(&state.join(TEMPORARY)).unwrap();
            file.write_all(b"interrupted capture").unwrap();
        };

        write_interrupted_capture();
        Capture::new().save(state, &failed.id).unwrap();
        assert!(!state.join(FILE).exists());
        assert!(!state.join(TEMPORARY).exists());

        for phase in [UpdatePhase::Starting, UpdatePhase::Installing] {
            super::super::write_job(state, &failed).unwrap();
            capture();
            write_interrupted_capture();
            let mut superseding = job(work.clone());
            superseding.phase = phase;
            // Serializing a non-UTF-8 path fails before replacing status.json.
            superseding.log_path = OsString::from_vec(vec![0xff]).into();
            assert!(super::super::write_new_job(state, &superseding).is_err());
            let mut current = super::super::read_job(state).unwrap().unwrap();
            assert_eq!(current.id, failed.id);
            enrich(state, &mut current);
            assert_eq!(
                current.in_flight[0].resume.queued_text[0].text,
                "keep my request"
            );

            superseding.log_path = state.join("superseding.log");
            super::super::write_new_job(state, &superseding).unwrap();
            assert!(!state.join(FILE).exists());
            assert!(!state.join(TEMPORARY).exists());
            assert_eq!(
                super::super::read_job(state).unwrap().unwrap().id,
                superseding.id
            );
        }
    }

    #[test]
    fn a_failed_worker_request_preserves_the_previous_job_until_a_retry_is_published() {
        use super::super::{acquire_lock, private_create, publish_worker_job, read_job, write_job};
        use std::io::Write;

        let directory = crate::test_fixture::tempdir().unwrap();
        let state = directory.path();
        let snapshot = Snapshot {
            queued_messages: vec![QueuedMessage::new("q".into(), "keep my request".into())],
            ..Snapshot::default()
        };
        let work = InFlight::observe(TerminalId::new(), Provider::Claude, &snapshot);
        let mut failed = job(work.clone());
        failed.phase = UpdatePhase::Failed;
        failed.log_path = state.join(format!("{}.log", failed.id));
        private_create(&failed.log_path)
            .unwrap()
            .write_all(b"previous worker failed")
            .unwrap();
        write_job(state, &failed).unwrap();
        let previous = fs::read(state.join("status.json")).unwrap();
        let mut capture = Capture::new();
        capture.observe(&work, &snapshot);
        capture.save(state, &failed.id).unwrap();

        let mut next = job(work);
        next.phase = UpdatePhase::Starting;
        next.in_flight.clear();
        next.log_path = state.join(format!("{}.log", next.id));
        let request = UpdateRequest::Installed {
            root: state.join("candidate"),
        };
        let request_path = state.join(format!("{}.request", next.id));
        let nonce = state.join(format!("{}.cancel-nonce", next.id));
        {
            let _lease = acquire_lock(state).unwrap();
            let unserializable = UpdateRequest::Installed {
                root: OsString::from_vec(vec![0xff]).into(),
            };
            let error = publish_worker_job(state, &next, &unserializable).unwrap_err();
            assert!(matches!(error, UpdateError::Json(_)));
            assert!(!request_path.exists());

            fs::write(&request_path, b"existing file").unwrap();
            let error = publish_worker_job(state, &next, &request).unwrap_err();
            assert!(
                matches!(error, UpdateError::Io(error) if error.kind() == io::ErrorKind::AlreadyExists)
            );
        }
        assert_eq!(fs::read(state.join("status.json")).unwrap(), previous);
        assert_eq!(
            fs::read(&failed.log_path).unwrap(),
            b"previous worker failed"
        );
        assert_eq!(fs::read(&request_path).unwrap(), b"existing file");
        assert!(!next.log_path.exists());
        assert!(!nonce.exists());
        let mut current = read_job(state).unwrap().unwrap();
        enrich(state, &mut current);
        assert_eq!(
            current.in_flight[0].resume.queued_text[0].text,
            "keep my request"
        );

        let _lease = acquire_lock(state).unwrap();
        fs::remove_file(&request_path).unwrap();
        fs::write(&next.log_path, b"existing log").unwrap();
        assert!(publish_worker_job(state, &next, &request).is_err());
        assert_eq!(fs::read(&next.log_path).unwrap(), b"existing log");
        assert!(!request_path.exists());
        assert!(!nonce.exists());
        fs::remove_file(&next.log_path).unwrap();

        fs::write(&nonce, b"existing nonce").unwrap();
        assert!(publish_worker_job(state, &next, &request).is_err());
        assert_eq!(fs::read(&nonce).unwrap(), b"existing nonce");
        assert!(!request_path.exists());
        assert!(!next.log_path.exists());
        assert_eq!(fs::read(state.join("status.json")).unwrap(), previous);
        assert!(state.join(FILE).is_file());
        fs::remove_file(&nonce).unwrap();

        let log = publish_worker_job(state, &next, &request).unwrap();
        assert_eq!(log.metadata().unwrap().len(), 0);
        assert_eq!(read_job(state).unwrap().unwrap().id, next.id);
        assert_eq!(
            fs::read(request_path).unwrap(),
            serde_json::to_vec(&request).unwrap()
        );
        assert!(nonce.is_file());
        assert!(!state.join(FILE).exists());
        assert_eq!(
            fs::read(&failed.log_path).unwrap(),
            b"previous worker failed"
        );
    }

    #[test]
    fn the_resume_census_keeps_only_complete_text_inside_its_bound() {
        let mut truncated = QueuedMessage::new("truncated".into(), "excerpt".into());
        truncated.editable = false;
        let snapshot = Snapshot {
            queued_messages: vec![
                QueuedMessage::new("first".into(), "\u{1}".repeat(QueuedMessage::PREVIEW_BYTES)),
                truncated,
                QueuedMessage::new("last".into(), "end 🙂".into()),
            ],
            ..Snapshot::default()
        };
        let mut capture = Capture::new();
        for _ in 0..250 {
            let work = InFlight::observe(TerminalId::new(), Provider::Claude, &snapshot);
            capture.observe(&work, &snapshot);
        }

        assert!(!capture.entries.is_empty());
        assert!(capture.entries.len() < 250);
        let first = &capture.entries[0].details.queued_text;
        assert_eq!(first[0].text, snapshot.queued_messages[0].text);
        assert_eq!(first[1].text, "end 🙂");
        assert_eq!(first.len(), 2);
        let bytes = serde_json::to_vec(&Saved {
            job: uuid::Uuid::new_v4().to_string(),
            entries: capture.entries,
        })
        .unwrap();
        assert!(bytes.len() < LIMIT);
    }
}
