use super::*;
use crate::app::{pane_inspector::tests::worktree_app, tests::current_thread_runtime};
use crate::file_ranking::Query;

fn typed(app: &mut Cagents, query: &str) {
    drop(app.update(Message::Palette(Action::Query(query.into()))));
}

fn searched(app: &Cagents) -> &Files {
    app.palette.files.as_ref().expect("files are searched")
}

/// Answers the read the palette is waiting for.
fn list(app: &mut Cagents, paths: &[&str]) {
    let generation = searched(app).generation;
    let result = Ok(Listed::new(paths.iter().map(PathBuf::from), true));
    drop(app.update(Message::Palette(Action::FilesListed { generation, result })));
}

/// The answer to the ranking the palette asked for when `query` was typed.
fn ranking_of(app: &Cagents, query: &str) -> Message {
    let files = searched(app);
    assert!(files.ranking, "nothing is being ranked");
    let Listing::Read(listed) = &files.listing else {
        panic!("the files are listed");
    };
    let query = Query::parse(query);
    let rows = rank(&listed.files, &query, &[], None, SHOWN).rows;
    Message::Palette(Action::FilesRanked {
        generation: files.generation,
        query,
        rows,
    })
}

/// Types `query` over `paths` and waits for the files it finds.
fn found(app: &mut Cagents, paths: &[&str], query: &str) {
    typed(app, query);
    list(app, paths);
    let ranked = ranking_of(app, query);
    drop(app.update(ranked));
    assert!(!app.palette_files_pending());
}

fn is_file(entry: &Entry) -> bool {
    matches!(entry.identity, Some(EntryIdentity::File(..)))
}

fn files(app: &Cagents) -> Vec<&str> {
    app.palette
        .results()
        .filter(|entry| is_file(entry))
        .map(|entry| entry.label.as_str())
        .collect()
}

#[test]
fn files_are_listed_once_something_is_typed_and_dropped_as_the_palette_closes() {
    let (mut app, _) = worktree_app();
    drop(app.update(Message::Palette(Action::Open)));
    for query in ["", " ", "./", ">main", "@main", ":42"] {
        typed(&mut app, query);
        assert!(app.palette.files.is_none(), "{query:?} names no file");
    }
    typed(&mut app, "main");
    let generation = searched(&app).generation;
    let cancel = searched(&app).cancel.clone();
    typed(&mut app, "main.rs");
    assert_eq!(searched(&app).generation, generation, "one read is enough");
    assert!(!cancel.is_cancelled());
    drop(app.update(Message::Palette(Action::Close)));
    assert!(app.palette.files.is_none());
    assert!(cancel.is_cancelled(), "closing ends the read");
}

#[test]
fn nothing_is_said_to_match_until_the_files_are_read() {
    let (mut app, _) = worktree_app();
    let query = "zzqx978.rs";
    typed(&mut app, query);
    assert!(app.palette.matches.is_empty());
    assert_eq!(app.palette_empty_caption(query), "Looking through files…");
    // Enter waits for the file rather than closing the palette, which stays
    // to say that none was found.
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(app.palette.is_open());

    list(&mut app, &["src/main.rs"]);
    assert_eq!(app.palette_empty_caption(query), "Looking through files…");
    let ranked = ranking_of(&app, query);
    drop(app.update(ranked));
    assert!(app.palette.is_open());
    assert_eq!(app.palette_empty_caption(query), "No matching results");
    // More of what found nothing finds nothing, without looking again.
    typed(&mut app, "zzqx978.rst");
    assert!(!searched(&app).ranking);
    assert!(!app.palette_files_pending());
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.is_open());
}

#[test]
fn files_come_below_what_the_query_names_and_are_capped() {
    let (mut app, _) = worktree_app();
    let mut paths = vec!["src/settings.rs".to_owned()];
    paths.extend((0..20).map(|index| format!("src/settings_{index}.rs")));
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    found(&mut app, &paths, "settings");
    let shown = files(&app);
    assert_eq!(shown.len(), SHOWN);
    assert_eq!(shown[0], "settings.rs · src");
    let first = app.palette.results().next().expect("a result");
    assert!(!is_file(first), "a command called settings leads");
    let from = app.palette.results().position(is_file).unwrap();
    assert!(
        app.palette.results().skip(from).take(SHOWN).all(is_file),
        "the files stand together"
    );
}

/// A file that only has the query's letters somewhere in it says less than
/// a command whose words it abbreviates.
#[test]
fn a_loose_match_comes_after_an_abbreviated_command() {
    let (mut app, _) = worktree_app();
    found(&mut app, &["src/new_tree_form.rs"], "newterm");
    let command = app
        .palette
        .results()
        .position(|entry| entry.identity == Some(EntryIdentity::Command(Command::NewTerminal)))
        .expect("New terminal is found");
    let file = app.palette.results().position(is_file).unwrap();
    assert!(command < file);
}

/// The ranker puts a name's initials before a word inside one, and neither
/// falls beneath what the palette finds more loosely.
#[test]
fn initials_do_not_push_down_the_files_that_hold_the_word() {
    let (mut app, _) = worktree_app();
    found(&mut app, &["zz_qx.rs", "azqxb.rs", "z_foo_q_ax.rs"], "zqx");
    assert_eq!(files(&app), ["zz_qx.rs", "azqxb.rs", "z_foo_q_ax.rs"]);
    let qualities: Vec<_> = app
        .palette
        .results()
        .filter_map(|entry| entry.found.as_ref())
        .map(|found| found.quality)
        .collect();
    assert_eq!(
        qualities,
        [
            ranking::Quality::File,
            ranking::Quality::File,
            ranking::Quality::FileLetters
        ]
    );
}

#[test]
fn only_the_answer_for_what_is_typed_is_shown() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "main");
    list(&mut app, &["src/main.rs", "src/map.rs", "src/lib.rs"]);
    let stale = ranking_of(&app, "main");
    typed(&mut app, "lib.rs");
    drop(app.update(stale));
    assert!(files(&app).is_empty());
    assert!(
        app.palette_files_pending(),
        "the later query is ranked next"
    );
    let ranked = ranking_of(&app, "lib.rs");
    drop(app.update(ranked));
    assert_eq!(files(&app), ["lib.rs · src"]);

    // An answer to a palette since closed is not the next one's.
    let generation = searched(&app).generation;
    drop(app.update(Message::Palette(Action::Close)));
    typed(&mut app, "main");
    drop(app.update(Message::Palette(Action::FilesListed {
        generation,
        result: Err("late".into()),
    })));
    assert!(matches!(searched(&app).listing, Listing::Reading));
}

#[test]
fn typing_on_narrows_the_files_shown_at_once() {
    let (mut app, _) = worktree_app();
    found(&mut app, &["src/main.rs", "src/map.rs"], "ma");
    assert_eq!(files(&app).len(), 2);
    typed(&mut app, "main");
    assert_eq!(files(&app), ["main.rs · src"]);
    assert!(app.palette_files_pending());
    // Back at what was answered, all of it shows again.
    typed(&mut app, "ma");
    assert_eq!(files(&app).len(), 2);
    assert!(!app.palette_files_pending());
}

#[test]
fn a_file_takes_the_highlight_unless_it_was_moved() {
    let paths = ["src/zzqx978_settings.rs"];
    let (mut app, _) = worktree_app();
    typed(&mut app, "zzqx978");
    assert_eq!(app.palette.selected, None);
    found(&mut app, &paths, "zzqx978");
    assert!(matches!(
        app.palette.selected,
        Some(EntryIdentity::File(..))
    ));

    let (mut app, _) = worktree_app();
    typed(&mut app, "settings");
    drop(app.step_palette_selection(ListStep::Next));
    let chosen = app.palette.selected.clone();
    assert!(chosen.is_some());
    list(&mut app, &paths);
    let ranked = ranking_of(&app, "settings");
    drop(app.update(ranked));
    assert_eq!(app.palette.selected, chosen);
}

/// The file `query` finds is on its way behind an older, narrowed one.
fn typed_on(app: &mut Cagents) {
    // Eight better matches for "zq" leave the one meant out of its answer.
    let mut paths: Vec<String> = (0..SHOWN).map(|index| format!("zq{index}.rs")).collect();
    paths[0] = "zq_main.rs".into();
    paths.push("src/zq_long_name_main.rs".into());
    paths.push("azq/main.rs".into());
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    found(app, &paths, "zq");
    typed(app, "zq main.rs");
    assert_eq!(files(app), ["zq_main.rs"]);
    assert!(app.palette_files_pending());
}

#[test]
fn enter_waits_for_the_best_file_rather_than_opening_an_older_row() {
    let (mut app, _) = worktree_app();
    typed_on(&mut app);
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(app.palette.is_open() && app.pending_panel_open.is_none());
    // Another is best once all are ranked, and is what opens.
    let Message::Palette(Action::FilesRanked {
        generation,
        query,
        rows,
    }) = ranking_of(&app, "zq main.rs")
    else {
        unreachable!("a ranking answers");
    };
    let Listing::Read(listed) = &searched(&app).listing else {
        panic!("the files are listed");
    };
    let other = rows
        .into_iter()
        .filter(|row| listed.files[row.index].text != "zq_main.rs")
        .collect::<Vec<_>>();
    let best = listed.files[other[0].index].path.clone();
    drop(app.update(Message::Palette(Action::FilesRanked {
        generation,
        query,
        rows: other,
    })));
    assert!(!app.palette.is_open());
    assert_eq!(app.pending_panel_open.as_ref().unwrap().path, best);
}

#[test]
fn a_waiting_enter_is_forgotten_once_something_else_is_done() {
    let submit = || Message::Palette(Action::Submit);
    let (mut app, _) = worktree_app();
    typed_on(&mut app);
    drop(app.update(submit()));
    assert!(app.palette.enter_waits());
    typed(&mut app, "zq main");
    assert!(!app.palette.enter_waits(), "another query");

    drop(app.update(submit()));
    assert!(app.palette.enter_waits());
    drop(app.step_palette_selection(ListStep::Next));
    assert!(!app.palette.enter_waits(), "the highlight was moved");

    typed(&mut app, "zq main.rs");
    drop(app.update(submit()));
    assert!(app.palette.enter_waits());
    app.palette.files.as_mut().unwrap().key.canonical_path = "/elsewhere".into();
    drop(app.follow_palette_files());
    assert!(!app.palette.enter_waits(), "another checkout");

    drop(app.update(submit()));
    assert!(app.palette.enter_waits());
    drop(app.update(Message::Palette(Action::Close)));
    assert!(!app.palette.enter_waits(), "the palette closed");
    assert!(app.pending_panel_open.is_none());
}

/// A channel's row, say, is another once the channel changes.
#[test]
fn enter_on_a_result_since_changed_does_not_open_a_file() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "zzqx978");
    assert!(app.palette_files_pending());
    app.palette.selected = Some(EntryIdentity::Pane(CardId::new()));
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.enter_waits());
    assert!(app.palette.refusal.is_some(), "it says the result is gone");
}

#[test]
fn a_held_enter_that_found_nothing_leaves_the_palette_open() {
    let press = |app: &mut Cagents, repeat| {
        let event = crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
            .repeat(repeat)
            .event();
        let palette = held_key::Surface::Palette(app.palette.page());
        let admitted = app.input_focus.held_key.admits(&event, palette);
        if admitted {
            drop(app.update(Message::Palette(Action::Submit)));
        }
        admitted
    };
    // Nothing is found.
    let (mut app, _) = worktree_app();
    typed(&mut app, "zzqx978");
    assert!(press(&mut app, false));
    list(&mut app, &["src/main.rs"]);
    assert!(press(&mut app, true), "it still waits");
    let ranked = ranking_of(&app, "zzqx978");
    drop(app.update(ranked));
    assert!(!press(&mut app, true));
    assert!(app.palette.is_open());
    // Nothing could be read.
    let (mut app, _) = worktree_app();
    typed(&mut app, "zzqx978");
    assert!(press(&mut app, false));
    let generation = searched(&app).generation;
    drop(app.update(Message::Palette(Action::FilesListed {
        generation,
        result: Err("gone".into()),
    })));
    assert!(!press(&mut app, true));
    assert!(app.palette.is_open());
}

#[test]
fn choosing_a_result_that_is_refused_forgets_a_waiting_enter() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "zzqx978");
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(app.palette.enter_waits());
    let mut key = searched(&app).key.clone();
    key.canonical_path = "/elsewhere".into();
    drop(app.update(Message::Palette(Action::Run(MessageBox(Box::new(
        Message::Palette(Action::OpenFile {
            key,
            path: RepoPath::parse("main.rs").unwrap(),
            line: None,
        }),
    ))))));
    assert!(app.palette.is_open(), "the file's checkout is not listed");
    assert!(!app.palette.enter_waits());
}

#[test]
fn files_listed_while_another_page_was_shown_are_ranked_on_the_way_back() {
    let (mut app, terminal) = worktree_app();
    typed(&mut app, "main");
    app.palette.move_pane = Some(terminal);
    list(&mut app, &["src/main.rs"]);
    assert!(!searched(&app).ranking);
    app.palette.move_pane = None;
    drop(app.follow_palette_files());
    let ranked = ranking_of(&app, "main");
    drop(app.update(ranked));
    assert_eq!(files(&app), ["main.rs · src"]);
}

#[test]
fn a_late_file_leaves_the_highlight_on_another_result() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "newterm");
    let command = Some(EntryIdentity::Command(Command::NewTerminal));
    assert_eq!(app.palette.selected, command);
    list(&mut app, &["newterm.rs"]);
    let ranked = ranking_of(&app, "newterm");
    drop(app.update(ranked));
    let first = app.palette.results().next().unwrap();
    assert!(is_file(first), "the file is the better match");
    assert_eq!(app.palette.selected, command);
}

#[test]
fn a_file_s_whole_name_ranks_as_a_name() {
    let (mut app, _) = worktree_app();
    found(&mut app, &["src/Zqx.rs", "src/zqx.rs.orig"], "zqx.rs");
    let qualities = |app: &Cagents| -> Vec<ranking::Quality> {
        app.palette
            .results()
            .filter_map(|entry| entry.found.as_ref())
            .map(|found| found.quality)
            .collect()
    };
    let named_first = [ranking::Quality::Named, ranking::Quality::File];
    assert_eq!(qualities(&app), named_first);
    // A command called the same still comes first.
    let (mut app, _) = worktree_app();
    found(&mut app, &["settings"], "settings");
    assert_eq!(qualities(&app), [ranking::Quality::Named]);
    assert!(!is_file(app.palette.results().next().unwrap()));
}

#[test]
fn a_list_cut_short_is_said_beside_the_files_it_found() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "main.rs");
    let generation = searched(&app).generation;
    let result = Ok(Listed::new(["main.rs".into()], false));
    drop(app.update(Message::Palette(Action::FilesListed { generation, result })));
    assert_eq!(app.palette_files_note(), None, "not while it is ranked");
    let ranked = ranking_of(&app, "main.rs");
    drop(app.update(ranked));
    assert_eq!(files(&app), ["main.rs"]);
    assert!(app.palette_files_note().unwrap().contains("too large"));
}

#[test]
fn a_large_list_is_freed_off_the_update_thread() {
    struct Freed(std::sync::mpsc::Sender<std::thread::ThreadId>);
    impl Drop for Freed {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }
    let runtime = current_thread_runtime();
    let _entered = runtime.enter();
    let (sender, freed) = std::sync::mpsc::channel();
    drop_off_thread(Freed(sender));
    let thread = freed.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_ne!(thread, std::thread::current().id());
}

/// A device's listing has to fit in one message; one read here doesn't.
#[test]
fn a_checkout_too_large_for_a_message_is_listed_on_this_computer() {
    use crate::repository::MAX_MENTION_FILES_BYTES;
    use std::io::Write as _;

    let directory = tempfile::tempdir().unwrap();
    let git = |arguments: &[&str]| {
        let mut command = std::process::Command::new("git");
        command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(directory.path())
            .args(arguments);
        command
    };
    assert!(git(&["init", "-q"]).status().unwrap().success());
    // Only the index holds them, which is all a listing reads.
    let name = "n".repeat(240);
    let count = MAX_MENTION_FILES_BYTES / name.len() + 1;
    let index: String = (0..count)
        .map(|file| {
            format!("100644 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0\t{file:06}/{name}\n")
        })
        .collect();
    let mut update = git(&["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = update.stdin.take().unwrap();
    input.write_all(index.as_bytes()).unwrap();
    drop(input);
    assert!(update.wait().unwrap().success());
    let listed = Source::Checkout(directory.path().to_path_buf())
        .list(&CancellationToken::new())
        .expect("all of them are listed");
    assert_eq!(listed.files.len(), count);
}

#[test]
fn another_checkout_in_front_is_listed_again() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "main");
    let before = searched(&app).generation;
    let cancel = searched(&app).cancel.clone();
    // As if the read were of the checkout that was in front.
    let files = app.palette.files.as_mut().unwrap();
    files.key.canonical_path = "/elsewhere".into();
    drop(app.follow_palette_files());
    assert!(cancel.is_cancelled());
    assert_ne!(searched(&app).generation, before);
    assert!(app.palette_files_pending());

    // With no project left there are no files, and nothing to wait for.
    let projects = app.sidebar_model.projects.clone();
    app.sidebar_model.projects.clear();
    drop(app.follow_palette_files());
    assert!(app.palette.files.is_none());
    assert!(!app.palette_files_pending());

    // One that comes in front is listed without another key.
    app.sidebar_model.projects = projects;
    drop(app.follow_palette_files());
    assert!(app.palette_files_pending());
}

#[test]
fn a_file_opens_at_the_line_typed_after_it() {
    use iced::futures::{StreamExt, executor::block_on};

    let (mut app, _) = worktree_app();
    found(&mut app, &["src/main.rs"], "main.rs");
    // The line is not part of what is looked for.
    typed(&mut app, "main.rs:42");
    assert!(!app.palette_files_pending());
    let entry = app.palette.results().find(|entry| is_file(entry)).unwrap();
    assert_eq!(entry.detail, Detail::Text("Line 42".into()));
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(!app.palette.is_open());

    let open = app.pending_panel_open.clone().expect("the file opens");
    assert_eq!(open.path, Path::new("src/main.rs"));
    let line = Some(LineTarget {
        line: 42,
        column: None,
    });
    assert_eq!(open.line, line);
    let flushed = app.flush_pending_panel_open(open.card);
    let mut stream = iced::runtime::task::into_stream(flushed).expect("a message");
    let Some(iced::runtime::Action::Output(cosmic::Action::App(Message::Repository(
        RepositoryAction::OpenFileAt { path, target, .. },
    )))) = block_on(stream.next())
    else {
        panic!("the editor is asked for the line");
    };
    assert_eq!((path, Some(target)), (open.path, line));
}

#[test]
fn a_file_s_folder_follows_its_name_with_the_matches_marked() {
    let (mut app, _) = worktree_app();
    found(&mut app, &["src/app/main.rs", "README.md"], "app main");
    let entry = app.palette.results().find(|entry| is_file(entry)).unwrap();
    let found = entry.found.as_ref().unwrap();
    assert_eq!(entry.label, "main.rs · src/app");
    let marked: Vec<&str> = found
        .marks
        .iter()
        .map(|range| &entry.label[range.clone()])
        .collect();
    assert_eq!(marked, ["main", "app"]);
    assert_eq!(&entry.label[..found.place], "main.rs");
}

#[test]
fn a_read_that_failed_says_so() {
    let (mut app, _) = worktree_app();
    typed(&mut app, "zzqx978.rs");
    let generation = searched(&app).generation;
    drop(app.update(Message::Palette(Action::FilesListed {
        generation,
        result: Err("This folder isn't there any more.".into()),
    })));
    assert!(!app.palette_files_pending());
    let note = app.palette_files_note().expect("the failure is shown");
    assert!(note.starts_with("Files couldn't be read. This folder isn't there any more"));
}

#[test]
fn a_folder_is_walked_without_its_ignored_files() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "").unwrap();
    std::fs::write(root.join(".ignore"), "*.log\n").unwrap();
    std::fs::write(root.join("run.log"), "").unwrap();
    let read = |root: &Path| {
        current_thread_runtime()
            .block_on(Source::Folder(root.to_path_buf()).read(CancellationToken::new()))
    };
    let listed = read(root).expect("the folder is listed");
    let paths: Vec<&str> = listed.files.iter().map(|file| file.text.as_str()).collect();
    assert!(paths.contains(&"src/main.rs"));
    assert!(!paths.contains(&"src") && !paths.contains(&"run.log"));
    assert!(listed.whole);
    assert!(read(&root.join("gone")).is_err());
}
