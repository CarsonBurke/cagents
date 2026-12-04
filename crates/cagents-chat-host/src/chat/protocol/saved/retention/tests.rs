use super::*;
use crate::chat::protocol::saved::{self, Fact, Scope, file_name};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, symlink},
    path::PathBuf,
    sync::mpsc,
};

const CLAUDE: &str = "4590b66d-d8d1-47f1-87ce-9c3dad11817e";
const AGY: &str = "4590b66d-d8d1-47f1-87ce-9c3dad11817f";
const QUESTION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SECOND_QUESTION: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Question(String);

impl Fact for Question {
    const KIND: &'static str = QUESTIONS;
    const LABEL: &'static str = "fixture question";

    fn validate_scope(scope: &str) -> Result<(), String> {
        if Provider::Antigravity.valid_scope(scope) {
            Ok(())
        } else {
            Err("Invalid scope".into())
        }
    }

    fn identity(&self) -> String {
        self.0.clone()
    }
}

fn prune(path: &Path, now: SystemTime, budget: Usage) -> io::Result<()> {
    super::prune(path, now, budget, || Some(HostedScopes::default()))
}

fn private(path: &Path, bytes: &[u8], modified: SystemTime) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    file.write_all(bytes).unwrap();
    file.set_modified(modified).unwrap();
}

fn legacy(root: &Path, kind: &str, scope: &str, id: &str, modified: SystemTime) -> PathBuf {
    let path = root.join(kind).join(scope).join(file_name(id));
    private(
        &path,
        &serde_json::to_vec(&Question(id.into())).unwrap(),
        modified,
    );
    path
}

fn transcript_file(config: &Path, project: &str) -> PathBuf {
    config
        .join("projects")
        .join(project)
        .join(format!("{CLAUDE}.jsonl"))
}

#[test]
fn replay_keeps_legacy_records_until_their_retention_window_ends() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let path = legacy(data.path(), QUESTIONS, QUESTION, "answer", now);
    let mode = legacy(
        data.path(),
        "antigravity-permission-modes",
        QUESTION,
        "mode",
        now,
    );
    let obsolete = legacy(
        data.path(),
        QUESTIONS,
        SECOND_QUESTION,
        "expired",
        now - MAX_AGE,
    );

    prune(data.path(), now + ORPHAN_GRACE, BUDGET).unwrap();
    assert!(path.exists());
    assert!(!obsolete.parent().unwrap().exists());
    assert_eq!(
        saved::find::<Question>(data.path(), QUESTION, "answer").unwrap(),
        Some(Question("answer".into()))
    );
    assert_eq!(
        saved::load::<Question>(data.path(), QUESTION).unwrap(),
        [Question("answer".into())]
    );

    let reopened = fs::metadata(path.parent().unwrap().join(ACCESSED))
        .unwrap()
        .modified()
        .unwrap();
    prune(data.path(), reopened + MAX_AGE - ORPHAN_GRACE, BUDGET).unwrap();
    assert!(path.exists());
    prune(data.path(), reopened + MAX_AGE, BUDGET).unwrap();
    assert!(
        saved::load::<Question>(data.path(), QUESTION)
            .unwrap()
            .is_empty()
    );
    assert!(mode.exists());
}

#[test]
fn missing_backing_sessions_expire_after_grace_and_linked_locations_are_ambiguous() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let config = provider.path().join("claude");
    let transcript = transcript_file(&config, "-my-project");
    private(&transcript, b"provider transcript", now);
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now);
    let stop = legacy(data.path(), STOP_MARKERS, CLAUDE, "stopped", now);
    saved::remember_claude(
        data.path(),
        CLAUDE,
        &Source::claude(config.clone(), PathBuf::from("/my/project")),
    );

    let home = provider.path().join("agy");
    let db = home.join("conversations").join(format!("{AGY}.db"));
    private(&db, b"provider database", now);
    let answer = Question("answered".into());
    saved::save(
        data.path(),
        QUESTION,
        &answer,
        Some(&Source::Antigravity {
            home: home.clone(),
            inode: fs::metadata(&home).unwrap().ino(),
            session: uuid::Uuid::try_parse(AGY).unwrap(),
        }),
    )
    .unwrap();
    assert_eq!(
        saved::find(data.path(), QUESTION, "answered").unwrap(),
        Some(answer)
    );
    let later = SystemTime::now() + ORPHAN_GRACE;
    let hidden_config = provider.path().join("hidden-claude");
    let hidden_home = provider.path().join("hidden-agy");
    fs::rename(&config, &hidden_config).unwrap();
    fs::rename(&home, &hidden_home).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    assert!(data.path().join(QUESTIONS).join(QUESTION).exists());
    fs::create_dir(&config).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    fs::remove_dir(&config).unwrap();
    fs::rename(hidden_config, config).unwrap();
    fs::rename(hidden_home, home).unwrap();

    fs::remove_file(&transcript).unwrap();
    fs::remove_file(db).unwrap();
    symlink("another-session", &transcript).unwrap();
    prune(data.path(), later, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    assert!(
        saved::find::<Question>(data.path(), QUESTION, "answered")
            .unwrap()
            .is_none()
    );

    fs::remove_file(&transcript).unwrap();
    prune(data.path(), now, BUDGET).unwrap();
    assert!(blocked.exists() && stop.exists());
    prune(data.path(), later, BUDGET).unwrap();
    assert!(!blocked.exists() && !stop.exists());
}

#[test]
fn claude_long_project_keys_require_absence_across_matching_projects() {
    let provider = tempfile::tempdir().unwrap();
    let config = provider.path().join("config");
    let cwd = PathBuf::from(format!("/{}", "a".repeat(220)));
    let project = format!("-{}-hash", "a".repeat(199));
    let actual = transcript_file(&config, &project);
    private(&actual, b"history", SystemTime::now());
    let config = data_root(&config, false).unwrap();
    let presence = || crate::agent::claude::transcript_presence(&config, &cwd, CLAUDE);
    assert_eq!(presence(), TranscriptPresence::Present);
    fs::remove_file(&actual).unwrap();
    assert_eq!(presence(), TranscriptPresence::Missing);
    symlink("missing-provider-file", &actual).unwrap();
    assert_eq!(presence(), TranscriptPresence::Unknown);
    private(
        &transcript_file(config.path(), &format!("-{}-other", "a".repeat(199))),
        b"history",
        SystemTime::now(),
    );
    assert_eq!(presence(), TranscriptPresence::Present);
}

#[test]
fn byte_and_entry_budgets_evict_oldest_conversations_across_kinds() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = now - Duration::from_secs(10);
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", old);
    let stopped = legacy(data.path(), STOP_MARKERS, CLAUDE, "stopped", now);
    let question = legacy(data.path(), QUESTIONS, QUESTION, "answer", old);

    // A newer stop keeps Claude's older blocked call with it.
    prune(
        data.path(),
        now,
        Usage {
            bytes: u64::MAX,
            entries: 4,
        },
    )
    .unwrap();
    assert!(blocked.exists() && stopped.exists());
    assert!(!question.exists());

    let large = data
        .path()
        .join(QUESTIONS)
        .join(SECOND_QUESTION)
        .join(file_name("large"));
    private(&large, &vec![b'x'; 64 * 1024], old);
    prune(
        data.path(),
        now,
        Usage {
            bytes: 32 * 1024,
            entries: u64::MAX,
        },
    )
    .unwrap();
    assert!(blocked.exists() && stopped.exists());
    assert!(!large.exists());
}

#[test]
fn collection_skips_locked_conversations_and_revalidates_its_snapshot() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", now - MAX_AGE);
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let guard = Scope::open(data.path(), BLOCKED_CALLS, CLAUDE, false, libc::LOCK_SH).unwrap();
    prune(data.path(), now, BUDGET).unwrap();
    assert!(blocked.exists());
    drop(guard);

    let mut candidate = Conversation {
        provider: Provider::Claude,
        name: CLAUDE.into(),
        scopes: Vec::new(),
        latest: SystemTime::UNIX_EPOCH,
        usage: Usage::default(),
        has_facts: false,
    };
    let (_, scope) = open_scope(&root, BLOCKED_CALLS, CLAUDE).unwrap();
    inventory(&scope, &locks, BLOCKED_CALLS, &mut candidate, now).unwrap();
    let stop = legacy(data.path(), STOP_MARKERS, CLAUDE, "stop", now);
    assert!(!candidate.evict(&root, &locks, now).unwrap());
    assert!(blocked.exists() && stop.exists());

    fs::remove_dir_all(stop.parent().unwrap()).unwrap();
    let new = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "new block", now);
    assert!(!candidate.evict(&root, &locks, now).unwrap());
    assert!(blocked.exists() && new.exists());
}

#[test]
fn antigravity_replacement_home_does_not_prove_the_original_session_is_missing() {
    let data = tempfile::tempdir().unwrap();
    let provider = tempfile::tempdir().unwrap();
    let home = provider.path().join("antigravity-cli");
    fs::create_dir(&home).unwrap();
    let inode = fs::metadata(&home).unwrap().ino();
    let session = uuid::Uuid::try_parse(AGY).unwrap();
    let source = Source::Antigravity {
        home: home.clone(),
        inode,
        session,
    };
    saved::save(
        data.path(),
        QUESTION,
        &Question("answer".into()),
        Some(&source),
    )
    .unwrap();
    let now = SystemTime::now();

    fs::rename(&home, provider.path().join("original")).unwrap();
    fs::create_dir(&home).unwrap();
    assert_ne!(fs::metadata(&home).unwrap().ino(), inode);
    let system = Root::open(Path::new("/")).unwrap();
    assert_eq!(
        Provider::Antigravity.source_presence(&system, QUESTION, &source),
        TranscriptPresence::Unknown
    );
    prune(data.path(), now + ORPHAN_GRACE, BUDGET).unwrap();
    assert!(data.path().join(QUESTIONS).join(QUESTION).exists());
    prune(data.path(), now + MAX_AGE, BUDGET).unwrap();
    assert!(!data.path().join(QUESTIONS).join(QUESTION).exists());
}

#[test]
fn age_and_quota_skip_hosted_conversations_for_both_providers() {
    let data = tempfile::tempdir().unwrap();
    let provider_home = tempfile::tempdir().unwrap();
    let antigravity = Launch {
        provider: crate::agent::Provider::Antigravity,
        recipe: crate::model::LaunchRecipe {
            program: "agy".into(),
            arguments: Vec::new(),
            working_directory: provider_home.path().to_owned(),
            environment: [("HOME".into(), provider_home.path().to_str().unwrap().into())].into(),
            unset_environment: Default::default(),
        },
        session_id: Some(AGY.into()),
        draft_model: None,
    };
    fs::create_dir_all(provider_home.path().join(".gemini/antigravity-cli")).unwrap();
    let agy_scope =
        crate::chat::protocol::acp::hosted_transcript_scope(data.path(), &antigravity).unwrap();
    let claude = Launch {
        provider: crate::agent::Provider::Claude,
        session_id: Some(CLAUDE.into()),
        ..antigravity.clone()
    };
    let now = SystemTime::now();
    let old = now - MAX_AGE;
    let blocked = legacy(data.path(), BLOCKED_CALLS, CLAUDE, "blocked", old);
    let stop = legacy(data.path(), STOP_MARKERS, CLAUDE, "stop", old);
    let question = legacy(data.path(), QUESTIONS, &agy_scope, "answer", old);
    let closed = legacy(data.path(), QUESTIONS, SECOND_QUESTION, "closed", now);
    super::prune(data.path(), now, Usage::default(), || {
        Some(HostedScopes::from_launches(
            data.path(),
            &[claude, antigravity],
        ))
    })
    .unwrap();

    assert!(blocked.exists() && stop.exists() && question.exists());
    assert!(!closed.exists());
}

#[derive(Serialize, Deserialize)]
#[serde(transparent)]
struct PausedQuestion {
    answer: String,
    #[serde(skip)]
    pause: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl Fact for PausedQuestion {
    const KIND: &'static str = QUESTIONS;
    const LABEL: &'static str = "fixture question";

    fn validate_scope(scope: &str) -> Result<(), String> {
        Question::validate_scope(scope)
    }

    fn identity(&self) -> String {
        if let Some((locked, proceed)) = &self.pause {
            locked.send(()).unwrap();
            proceed
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap();
        }
        self.answer.clone()
    }
}

#[test]
fn a_concurrent_save_defers_eviction_and_invalidates_the_old_inventory() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let old = legacy(data.path(), QUESTIONS, QUESTION, "old", now - MAX_AGE);
    let root = data_root(data.path(), false).unwrap();
    let locks = locks(&root).unwrap();
    let (_, scope) = open_scope(&root, QUESTIONS, QUESTION).unwrap();
    let mut candidate = Conversation {
        provider: Provider::Antigravity,
        name: QUESTION.into(),
        scopes: Vec::new(),
        latest: SystemTime::UNIX_EPOCH,
        usage: Usage::default(),
        has_facts: false,
    };
    inventory(&scope, &locks, QUESTIONS, &mut candidate, now).unwrap();

    std::thread::scope(|thread| {
        let (locked, lock_observed) = mpsc::channel();
        let (proceed, resumed) = mpsc::channel();
        let path = data.path();
        let writer = thread.spawn(move || {
            saved::save(
                path,
                QUESTION,
                &PausedQuestion {
                    answer: "new".into(),
                    pause: Some((locked, resumed)),
                },
                None,
            )
        });
        lock_observed
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        let during_write = candidate.evict(&root, &locks, now);
        proceed.send(()).unwrap();
        writer.join().unwrap().unwrap();
        assert!(!during_write.unwrap());
    });
    assert!(!candidate.evict(&root, &locks, now).unwrap());
    assert!(old.exists());
    assert_eq!(
        saved::find::<Question>(data.path(), QUESTION, "new").unwrap(),
        Some(Question("new".into()))
    );
}

#[test]
fn collection_cannot_follow_links_or_touch_another_instance() {
    let parent = tempfile::tempdir().unwrap();
    let instance = parent.path().join("primary");
    let sibling = parent.path().join("development");
    let now = SystemTime::now();
    let other = legacy(&sibling, BLOCKED_CALLS, CLAUDE, "other", now - MAX_AGE);
    let nested = legacy(&instance, QUESTIONS, SECOND_QUESTION, "own", now - MAX_AGE);
    let scope = nested.parent().unwrap();
    symlink(
        other.parent().unwrap(),
        instance.join(QUESTIONS).join(QUESTION),
    )
    .unwrap();
    symlink(sibling.join(BLOCKED_CALLS), instance.join(BLOCKED_CALLS)).unwrap();
    symlink(&other, scope.join(file_name("linked"))).unwrap();
    fs::hard_link(&other, scope.join(file_name("hard link"))).unwrap();
    let unknown = scope.join("unknown");
    private(&unknown, b"unmanaged", now - MAX_AGE);

    prune(&instance, now, BUDGET).unwrap();
    assert!(!nested.exists());
    assert_eq!(fs::read(&unknown).unwrap(), b"unmanaged");
    assert!(scope.join(file_name("linked")).is_symlink());
    assert!(scope.join(file_name("hard link")).exists());
    assert!(other.exists());

    let alias = parent.path().join("alias");
    symlink(&sibling, &alias).unwrap();
    assert!(prune(&alias, now, BUDGET).is_err());
    assert!(prune(&alias.join("child"), now, BUDGET).is_err());
    assert!(other.exists());
}

#[test]
fn collecting_abandoned_temporary_files_does_not_renew_old_facts() {
    let data = tempfile::tempdir().unwrap();
    let now = SystemTime::now();
    let fact = legacy(data.path(), QUESTIONS, QUESTION, "answer", now - MAX_AGE);
    let temp = fact.parent().unwrap().join(".tmpABC123");
    private(&temp, b"unfinished legacy publication", now);
    prune(data.path(), now, BUDGET).unwrap();
    assert!(fact.exists() && temp.exists());
    prune(data.path(), now + ORPHAN_GRACE, BUDGET).unwrap();
    assert!(!fact.exists() && !temp.exists());
}

#[test]
fn exclusive_publication_fallback_preserves_an_existing_fact() {
    let data = tempfile::tempdir().unwrap();
    let directory = data_root(data.path(), false).unwrap();
    let existing = OsStr::new("existing");
    let pending = OsStr::new("pending");
    let now = SystemTime::now();
    private(&data.path().join(existing), b"original", now);
    private(&data.path().join(pending), b"complete replacement", now);
    assert_eq!(
        saved::link_new(&directory, pending, existing)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(data.path().join(existing)).unwrap(), b"original");
    let installed = OsStr::new("installed");
    saved::link_new(&directory, pending, installed).unwrap();
    fs_safety::unlink_within(&directory, pending).unwrap();
    assert_eq!(
        fs::read(data.path().join(installed)).unwrap(),
        b"complete replacement"
    );
}
