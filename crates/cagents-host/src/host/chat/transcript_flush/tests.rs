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

/// When a conversation that changes at each of `changes` is looked at.
fn looks(changes: impl IntoIterator<Item = Duration>) -> Vec<Duration> {
    let start = Instant::now();
    let launch = launch(Provider::Claude, Path::new("/project"));
    let mut conversation = Conversation::new(launch.clone());
    let mut changes = changes.into_iter().peekable();
    let mut looks = Vec::new();
    loop {
        let due = conversation.due.map(|due| due - start);
        if let Some(change) = changes.next_if(|&change| due.is_none_or(|due| change < due)) {
            conversation.changed(launch.clone(), start + change);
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
fn a_conversation_that_changes_all_the_time_is_looked_at_every_few_seconds() {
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
    ] {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let project = home
            .to_str()
            .unwrap()
            .replace(|c: char| !c.is_ascii_alphanumeric(), "-");
        let path = home.join(file.replace("PROJECT", &project));
        let launch = launch(provider, &home);
        assert_eq!(flush(&launch, None).unwrap(), None, "{provider:?}");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}\n").unwrap();
        let first = flush(&launch, None).unwrap().expect("a file to flush");
        assert_eq!((&first.path, first.length), (&path, 3));
        assert_eq!(flushed_lengths(&path), [3]);

        let same = flush(&launch, Some(&first)).unwrap().unwrap();
        assert_eq!(same, first);
        assert_eq!(flushed_lengths(&path), [3]);

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{}\n").unwrap();
        let grown = flush(&launch, Some(&first)).unwrap().unwrap();
        assert_eq!(grown.length, 6);
        assert_eq!(flushed_lengths(&path), [3, 6]);
    }
}

#[test]
fn a_change_never_waits_for_a_thread_that_is_held_up() {
    let (handle, held) = mpsc::sync_channel(1);
    let handle = Handle(handle);
    let launch = launch(Provider::Claude, Path::new("/project"));
    for _ in 0..3 {
        handle.changed(TerminalId::new(), launch.clone());
    }
    assert_eq!(held.try_iter().count(), 1);
}

#[test]
fn a_conversation_is_forgotten_long_after_its_last_look() {
    let start = Instant::now();
    let launch = launch(Provider::Claude, Path::new("/project"));
    let mut conversation = Conversation::new(launch.clone());
    conversation.changed(launch, start);
    assert!(!conversation.is_forgotten(start + 2 * REMEMBERED));
    while let Some(due) = conversation.due {
        conversation.looking(due);
    }
    assert!(!conversation.is_forgotten(start + REMEMBERED));
    assert!(conversation.is_forgotten(start + 2 * REMEMBERED));
}
