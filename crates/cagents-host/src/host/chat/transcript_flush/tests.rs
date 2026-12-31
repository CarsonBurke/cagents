use super::*;
use crate::{agent::Provider, model::LaunchRecipe};
use std::{io::Write as _, sync::Mutex};

/// Every file this process flushed, once for each time.
pub(super) static FLUSHED: Mutex<Vec<Flushed>> = Mutex::new(Vec::new());

/// How long the file at `path` was each time it was flushed.
pub(in crate::host) fn flushed_lengths(path: &Path) -> Vec<u64> {
    let flushed = FLUSHED.lock().unwrap();
    let of_path = flushed.iter().filter(|flushed| flushed.path == path);
    of_path.map(|flushed| flushed.length).collect()
}

const THREAD: &str = "019a0000-0000-7000-8000-000000000001";

fn launch(provider: Provider, home: &Path) -> Launch {
    Launch {
        provider,
        session_id: Some(THREAD.into()),
        recipe: LaunchRecipe {
            program: "agent".into(),
            arguments: Vec::new(),
            working_directory: home.to_owned(),
            environment: [("HOME".to_owned(), home.to_str().unwrap().to_owned())].into(),
            unset_environment: Default::default(),
        },
        draft_model: None,
    }
}

/// When a conversation whose file never appears is looked at for each trigger.
fn looks(changes: impl IntoIterator<Item = Duration>) -> Vec<Duration> {
    let start = Instant::now();
    let launch = launch(Provider::Claude, Path::new("/project"));
    let mut conversation = Conversation::new(Some(launch.clone()));
    let mut changes = changes.into_iter().peekable();
    let mut looks = Vec::new();
    let mut token = 0u64;
    loop {
        let due = conversation.due.map(|due| due - start);
        if let Some(change) = changes.next_if(|&change| due.is_none_or(|due| change < due)) {
            token += 1;
            conversation.person_wrote(Some(launch.clone()), token, start + change);
        } else if let Some(due) = due {
            looks.push(due);
            conversation.looking(start + due);
        } else {
            return looks;
        }
    }
}

const fn ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

#[test]
fn a_change_is_looked_at_soon_and_twice_more() {
    assert_eq!(looks([ms(0)]), [ms(500), ms(5_500), ms(15_500)]);
}

#[test]
fn a_change_soon_after_a_look_waits_for_the_next_and_has_all_its_looks() {
    assert_eq!(
        looks([ms(0), ms(1_000)]),
        [ms(500), ms(5_500), ms(10_500), ms(20_500)]
    );
    // One that comes long after is looked at as soon as the first was.
    assert_eq!(
        looks([ms(0), ms(12_000)]),
        [ms(500), ms(5_500), ms(12_500), ms(17_500), ms(27_500)]
    );
    // One right after the last look keeps its distance as well.
    assert_eq!(looks([ms(0), ms(15_600)])[2..4], [ms(15_500), ms(20_500)]);
}

#[test]
fn rapid_person_writes_stay_spaced_by_between() {
    let looks = looks((0..600).map(|tenth| ms(tenth * 100)));
    let during: Vec<_> = looks.iter().filter(|look| **look < ms(60_000)).collect();
    assert_eq!(during.len(), 12, "{looks:?}");
    for pair in looks.windows(2) {
        assert!(pair[1] - pair[0] >= BETWEEN, "{looks:?}");
    }
}

#[test]
fn a_file_is_flushed_when_it_is_there_and_again_when_it_grew() {
    let day = "sessions/2026/11/06";
    for (provider, file) in [
        (
            Provider::Claude,
            format!(".claude/projects/PROJECT/{THREAD}.jsonl"),
        ),
        (
            Provider::Codex,
            format!(".codex/{day}/rollout-2026-11-06T10-00-00-{THREAD}.jsonl"),
        ),
        (
            Provider::Omp,
            format!(".omp/agent/sessions/--work--/2026-11-06T10-00-00-000Z_{THREAD}.jsonl"),
        ),
        (
            Provider::Antigravity,
            format!(".gemini/antigravity-cli/conversations/{THREAD}.db-wal"),
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let project = home
            .to_str()
            .unwrap()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        let path = home.join(file.replace("PROJECT", &project));
        let launch = launch(provider, &home);
        assert_eq!(
            flush(&launch, None).unwrap(),
            FlushOutcome::Missing,
            "{provider:?}"
        );

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}\n").unwrap();
        let FlushOutcome::Flushed(first) = flush(&launch, None).unwrap() else {
            panic!("expected a flush for {provider:?}");
        };
        assert_eq!((&first.path, first.length), (&path, 3));
        assert_eq!(flushed_lengths(&path), [3]);

        let FlushOutcome::Unchanged(same) = flush(&launch, Some(&first)).unwrap() else {
            panic!("expected unchanged for {provider:?}");
        };
        assert_eq!(same, first);
        assert_eq!(flushed_lengths(&path), [3]);

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{}\n").unwrap();
        let FlushOutcome::Flushed(grown) = flush(&launch, Some(&first)).unwrap() else {
            panic!("expected a flush after growth for {provider:?}");
        };
        assert_eq!(grown.length, 6);
        assert_eq!(flushed_lengths(&path), [3, 6]);
    }
    let muse = launch(Provider::Muse, Path::new("/project"));
    assert_eq!(crate::agent::unflushed_history_path(&muse), None);
}

#[test]
fn an_oh_my_pi_conversation_is_found_in_any_folder() {
    const OTHER: &str = "019a0000-0000-7000-8000-000000000002";
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().canonicalize().unwrap();
    let named = |folder: &str, id: &str| {
        let folder = home.join(folder);
        std::fs::create_dir_all(&folder).unwrap();
        folder.join(format!("2026-11-06T10-00-00-000Z_{id}.jsonl"))
    };
    let sessions = ".omp/agent/sessions";
    std::fs::write(named(&format!("{sessions}/--a--"), OTHER), "other\n").unwrap();
    let path = named(&format!("{sessions}/--b--"), THREAD);
    // What it keeps beside a conversation has its name, and isn't it.
    std::fs::create_dir(path.with_extension("")).unwrap();
    std::fs::write(&path, "{}\n").unwrap();
    let mut launch = launch(Provider::Omp, &home);
    let FlushOutcome::Flushed(found) = flush(&launch, None).unwrap() else {
        panic!("expected initial flush");
    };
    assert_eq!(found.path, path);

    // `/move` takes it to another folder.
    let moved = named(&format!("{sessions}/--c--"), THREAD);
    std::fs::rename(&path, &moved).unwrap();
    let FlushOutcome::Flushed(found) = flush(&launch, Some(&found)).unwrap() else {
        panic!("expected flush after move");
    };
    assert_eq!(found.path, moved);

    // The chat goes on with another conversation, whose file isn't known yet.
    launch.session_id = Some(OTHER.into());
    let FlushOutcome::Flushed(other) = flush(&launch, Some(&found)).unwrap() else {
        panic!("expected flush for switched conversation");
    };
    assert_eq!(other.length, 6);

    let own = named("own", OTHER);
    std::fs::write(&own, "{}\n").unwrap();
    launch.recipe.arguments = vec!["--session-dir=own".into()];
    let FlushOutcome::Flushed(own_found) = flush(&launch, None).unwrap() else {
        panic!("expected flush for --session-dir");
    };
    assert_eq!(own_found.path, own);
    launch.session_id = Some(THREAD.into());
    let FlushOutcome::Flushed(moved_found) = flush(&launch, None).unwrap() else {
        panic!("expected flush for moved session");
    };
    assert_eq!(moved_found.path, moved);
}

#[test]
fn a_change_never_waits_for_a_thread_that_is_held_up() {
    let (sender, held) = mpsc::sync_channel(1);
    let handle = Handle {
        sender,
        pending: Arc::new(Pending::default()),
    };
    let launch = launch(Provider::Claude, Path::new("/project"));
    let first = TerminalId::new();
    let second = TerminalId::new();
    let third = TerminalId::new();
    handle.person_wrote(first, Some(launch.clone()));
    handle.person_wrote(second, Some(launch.clone()));
    handle.person_wrote(third, Some(launch));
    assert_eq!(held.try_iter().count(), 1);
    // Dropped sends must not leave their chats stuck in `pending`.
    assert!(handle.is_pending(first));
    assert!(!handle.is_pending(second));
    assert!(!handle.is_pending(third));
}

#[test]
fn a_conversation_is_forgotten_long_after_its_last_look() {
    let start = Instant::now();
    let launch = launch(Provider::Claude, Path::new("/project"));
    let mut conversation = Conversation::new(Some(launch.clone()));
    conversation.person_wrote(Some(launch), 1, start);
    assert!(!conversation.is_forgotten(start + 2 * REMEMBERED));
    while let Some(due) = conversation.due {
        conversation.looking(due);
    }
    assert!(!conversation.is_forgotten(start + REMEMBERED));
    assert!(conversation.is_forgotten(start + 2 * REMEMBERED));
}

#[test]
fn person_write_flushes_through_looks_window_and_ignores_ongoing_agent_output() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().canonicalize().unwrap();
    let project = home
        .to_str()
        .unwrap()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let path = home.join(format!(".claude/projects/{project}/{THREAD}.jsonl"));
    let launch = launch(Provider::Claude, &home);
    let chat = TerminalId::new();
    let start = Instant::now();

    let mut conversation = Conversation::new(None);
    // Person starts a brand-new conversation before session_id is assigned.
    let mut pending_launch = launch.clone();
    pending_launch.session_id = None;
    conversation.person_wrote(Some(pending_launch), 1, start);
    assert!(conversation.due.is_some());

    // Provider creates the conversation file and announces the session ID.
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"role\":\"user\",\"text\":\"hi\"}\n").unwrap();
    conversation.launch_known(launch.clone(), start + ms(100));

    // Drain the 3 bounded LOOKS checks: file is unchanged on looks 2 and 3, so
    // only 1 actual fsync happens.
    let mut last_due = start;
    while let Some(due) = conversation.due {
        last_due = due;
        conversation.looking(due);
        assert!(!conversation.look(chat));
    }
    assert_eq!(flushed_lengths(&path).len(), 1);

    // Agent now appends 20 tool calls/replies and emits launch updates: zero flushes.
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    for step in 0..20 {
        writeln!(file, "{{\"role\":\"assistant\",\"step\":{step}}}").unwrap();
        conversation.launch_known(launch.clone(), last_due + ms(1000 * (step + 1)));
        assert!(conversation.due.is_none());
    }
    assert_eq!(flushed_lengths(&path).len(), 1);

    // Person steers/queues a second prompt while the agent is streaming:
    // agent writes a line before LOOKS[0], then provider writes the user prompt
    // before LOOKS[1]. Because PersonWrite keeps the full LOOKS window, the
    // steered user prompt is STILL flushed instead of settling prematurely.
    let t2 = last_due + ms(30_000);
    conversation.person_wrote(Some(launch.clone()), 2, t2);
    writeln!(file, "{{\"role\":\"assistant\",\"tool\":\"mid-turn\"}}").unwrap();
    let due_0 = conversation.due.expect("LOOKS[0]");
    conversation.looking(due_0);
    assert!(!conversation.look(chat));
    assert!(
        conversation.due.is_some(),
        "must not settle prematurely on an intervening agent write"
    );

    writeln!(file, "{{\"role\":\"user\",\"text\":\"follow up\"}}").unwrap();
    let expected_len = std::fs::metadata(&path).unwrap().len();
    while let Some(due) = conversation.due {
        conversation.looking(due);
        assert!(!conversation.look(chat));
    }
    assert_eq!(flushed_lengths(&path).last(), Some(&expected_len));
    let flushes_after_prompt = flushed_lengths(&path).len();

    // Ongoing tool calls after LOOKS completes trigger zero additional flushes.
    for step in 0..10 {
        writeln!(file, "{{\"role\":\"assistant\",\"tool\":{step}}}").unwrap();
    }
    assert!(conversation.due.is_none());
    assert_eq!(flushed_lengths(&path).len(), flushes_after_prompt);
}

#[test]
fn autonomous_updates_do_not_enqueue_or_flush() {
    let (sender, receiver) = mpsc::sync_channel(WAITING);
    let handle = Handle {
        sender,
        pending: Arc::new(Pending::default()),
    };
    let chat = TerminalId::new();
    let launch = launch(Provider::Claude, Path::new("/project"));
    assert!(!handle.is_pending(chat));
    for _ in 0..100 {
        handle.launch_known(chat, launch.clone());
    }
    assert_eq!(receiver.try_iter().count(), 0);
}

#[test]
fn reattach_flushes_once_and_settles() {
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().canonicalize().unwrap();
    let project = home
        .to_str()
        .unwrap()
        .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
    let path = home.join(format!(".claude/projects/{project}/{THREAD}.jsonl"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"role\":\"user\"}\n").unwrap();
    let launch = launch(Provider::Claude, &home);
    let chat = TerminalId::new();
    let start = Instant::now();

    let mut conversation = Conversation::new(None);
    conversation.reattached(launch, 1, start);
    let due = conversation.due.expect("reattach schedules look");
    conversation.looking(due);
    assert!(conversation.look(chat), "reattach settles on first flush");
    conversation.settle();
    assert!(conversation.due.is_none());
    assert_eq!(flushed_lengths(&path).len(), 1);
}
