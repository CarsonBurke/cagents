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

/// What a chat, by its number, does.
#[derive(Clone, Copy)]
enum Does {
    /// It says something on its way.
    Says,
    /// It is asked something, which begins a turn.
    IsAsked,
    Rests,
}

/// The rounds for what chats do, each with the chats it looks at.
fn rounds(
    events: impl IntoIterator<Item = (Duration, usize, Does)>,
) -> Vec<(Duration, Vec<usize>)> {
    let start = Instant::now();
    let chats: Vec<_> = (0..20).map(|_| TerminalId::new()).collect();
    let number = |id: TerminalId| chats.iter().position(|&chat| chat == id).unwrap();
    let launch = launch(Provider::Claude, Path::new("/project"));
    let mut events: Vec<_> = events.into_iter().collect();
    events.sort_by_key(|(at, ..)| *at);
    let mut latest = BTreeMap::<usize, Latest>::new();
    let mut found = Vec::new();
    let mut rounds = Rounds::default();
    let mut events = events.into_iter().peekable();
    loop {
        let due = rounds.due().map(|due| due - start);
        if let Some((at, chat, does)) = events.next_if(|(at, ..)| due.is_none_or(|due| *at < due)) {
            let now = start + at;
            let exchange = latest.entry(chat).or_default();
            let at = u64::try_from(at.as_millis()).unwrap();
            match does {
                Does::Says => exchange.said = at.to_string(),
                Does::IsAsked => {
                    *exchange = Latest {
                        asked: at.to_string(),
                        started_at: Some(at),
                        ..Latest::default()
                    };
                }
                Does::Rests => exchange.finished_at = Some(at),
            }
            let change = Change {
                chat: chats[chat],
                launch: launch.clone(),
                news: News::Latest(Arc::new(exchange.clone())),
            };
            rounds.changed(change, now);
        } else if let Some(due) = due {
            let begun = rounds.begin(start + due);
            let mut looked_at: Vec<_> = begun.into_iter().map(|(id, _)| number(id)).collect();
            looked_at.sort_unstable();
            found.push((due, looked_at));
        } else {
            return found;
        }
    }
}

/// When the only chat is looked at, which was asked something long ago and now
/// says something at each of `changes`.
fn looks(changes: impl IntoIterator<Item = Duration>) -> Vec<Duration> {
    let begun = ms(100_000);
    let asked = (ms(0), 0, Does::IsAsked);
    let says = changes.into_iter().map(|at| (begun + at, 0, Does::Says));
    rounds(std::iter::once(asked).chain(says))
        .into_iter()
        .filter_map(|(at, _)| at.checked_sub(begun))
        .collect()
}

const fn ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

#[test]
fn a_change_is_looked_at_soon_and_twice_more() {
    assert_eq!(looks([ms(0)]), [ms(500), ms(5_500), ms(15_000)]);
}

#[test]
fn a_change_soon_after_a_look_waits_for_the_next_and_has_all_its_looks() {
    assert_eq!(
        looks([ms(0), ms(1_000)]),
        [ms(500), ms(5_500), ms(10_500), ms(16_000)]
    );
    // One that comes long after is looked at as soon as the first was.
    assert_eq!(
        looks([ms(0), ms(12_000)]),
        [ms(500), ms(5_500), ms(12_500), ms(17_500), ms(27_000)]
    );
    // One right after the last look keeps its distance as well.
    assert_eq!(looks([ms(0), ms(15_100)])[2..4], [ms(15_000), ms(20_000)]);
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
fn a_round_for_one_chat_makes_no_other_wait_longer() {
    let asked = (0..3).map(|chat| (ms(0), chat, Does::IsAsked));
    let events = asked.chain([
        // Begins a round before the one the others wait for, which is then
        // another five seconds away.
        (ms(3_900), 1, Does::Rests),
        (ms(4_300), 2, Does::Says),
    ]);
    let rounds = rounds(events);
    assert_eq!(rounds[1], (ms(4_400), vec![0, 1, 2]));
    // They still have the looks that were due.
    assert_eq!(rounds[2], (ms(9_400), vec![0, 1, 2]));
}

#[test]
fn a_prompt_right_after_the_end_of_a_turn_has_a_look_of_its_own() {
    let events = [
        (ms(0), 0, Does::IsAsked),
        (ms(20_000), 0, Does::Rests),
        (ms(20_400), 0, Does::IsAsked),
    ];
    let looks: Vec<_> = rounds(events).into_iter().map(|(at, _)| at).collect();
    assert_eq!(looks[3..5], [ms(20_500), ms(21_500)]);
}

#[test]
fn a_prompt_and_the_end_of_a_turn_do_not_wait_for_the_next_round() {
    let events = [
        (ms(0), 0, Does::IsAsked),
        // What it says on its way does, unless there is one before.
        (ms(1_000), 0, Does::Says),
        (ms(2_000), 1, Does::IsAsked),
        (ms(2_700), 0, Does::Rests),
    ];
    let rounds = rounds(events);
    assert_eq!(
        rounds[..3],
        [
            (ms(500), vec![0]),
            (ms(2_500), vec![0, 1]),
            // Rounds keep a second between them even then.
            (ms(3_500), vec![0, 1]),
        ]
    );
}

#[test]
fn chats_at_work_share_their_rounds() {
    // Fifteen that each say something every seven seconds, one after another.
    let says = (0..8 * 15u64).map(|index| {
        let chat = usize::try_from(index % 15).unwrap();
        (ms(1_000 + index * 467), chat, Does::Says)
    });
    let events: Vec<_> = (0..15)
        .map(|chat| (ms(0), chat, Does::IsAsked))
        .chain(says)
        .collect();
    let rounds = rounds(events.clone());
    let minute = rounds.iter().filter(|(at, _)| *at < ms(60_000));
    assert_eq!(minute.count(), 12, "{rounds:?}");
    // What each said is looked for within seconds, when it had the time to be
    // written, and once more after that.
    for (said, chat, _) in events {
        let looks = rounds.iter().filter(|(_, chats)| chats.contains(&chat));
        let looks = looks.map(|(at, _)| at.saturating_sub(said));
        let looks: Vec<_> = looks.filter(|after| *after >= LOOKS[0]).collect();
        assert!(looks[0] <= BETWEEN + LOOKS[0], "{looks:?}");
        assert!(looks[1] <= LOOKS[2] + BETWEEN, "{looks:?}");
    }
}

/// Looks at the conversation once and tells what it was last flushed as.
fn look_at(conversation: &mut Conversation) -> Option<Flushed> {
    look(vec![(TerminalId::new(), &mut *conversation)]);
    conversation.flushed.clone()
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
        let mut conversation = Conversation::new(launch(provider, &home), Instant::now());
        assert_eq!(look_at(&mut conversation), None, "{provider:?}");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{}\n").unwrap();
        let first = look_at(&mut conversation).expect("a file to flush");
        assert_eq!((&first.path, first.length), (&path, 3));
        assert_eq!(flushed_lengths(&path), [3]);

        assert_eq!(look_at(&mut conversation), Some(first));
        assert_eq!(flushed_lengths(&path), [3]);

        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{}\n").unwrap();
        assert_eq!(look_at(&mut conversation).unwrap().length, 6);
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
    let mut conversation = Conversation::new(launch(Provider::Omp, &home), Instant::now());
    assert_eq!(look_at(&mut conversation).unwrap().path, path);

    // `/move` takes it to another folder.
    let moved = named(&format!("{sessions}/--c--"), THREAD);
    std::fs::rename(&path, &moved).unwrap();
    assert_eq!(look_at(&mut conversation).unwrap().path, moved);

    // The chat goes on with another conversation, whose file isn't known yet.
    conversation.launch.session_id = Some(OTHER.into());
    assert_eq!(look_at(&mut conversation).unwrap().length, 6);

    let own = named("own", OTHER);
    std::fs::write(&own, "{}\n").unwrap();
    conversation.launch.recipe.arguments = vec!["--session-dir=own".into()];
    conversation.flushed = None;
    assert_eq!(look_at(&mut conversation).unwrap().path, own);
    conversation.launch.session_id = Some(THREAD.into());
    assert_eq!(look_at(&mut conversation).unwrap().path, moved);
}

#[test]
fn a_change_never_waits_for_a_thread_that_is_held_up() {
    let (handle, held) = mpsc::sync_channel(1);
    let handle = Handle(handle);
    let launch = launch(Provider::Claude, Path::new("/project"));
    for _ in 0..3 {
        handle.changed(TerminalId::new(), launch.clone(), News::Name);
    }
    assert_eq!(held.try_iter().count(), 1);
}

#[test]
fn a_conversation_is_forgotten_long_after_it_changed() {
    let start = Instant::now();
    let launch = launch(Provider::Claude, Path::new("/project"));
    let mut conversation = Conversation::new(launch.clone(), start);
    conversation.changed(launch, News::Unknown, start);
    assert!(!conversation.is_forgotten(start + 2 * REMEMBERED));
    while let Some(due) = conversation.due {
        conversation.looking(due);
    }
    assert!(!conversation.is_forgotten(start + REMEMBERED));
    assert!(conversation.is_forgotten(start + 2 * REMEMBERED));
}
