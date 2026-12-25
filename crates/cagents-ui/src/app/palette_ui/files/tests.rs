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
    // Enter waits for the file rather than closing the palette.
    drop(app.update(Message::Palette(Action::Submit)));
    assert!(app.palette.is_open());

    list(&mut app, &["src/main.rs"]);
    assert_eq!(app.palette_empty_caption(query), "Looking through files…");
    let ranked = ranking_of(&app, query);
    drop(app.update(ranked));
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
    drop(app.step_palette_selection(false));
    let chosen = app.palette.selected.clone();
    assert!(chosen.is_some());
    list(&mut app, &paths);
    let ranked = ranking_of(&app, "settings");
    drop(app.update(ranked));
    assert_eq!(app.palette.selected, chosen);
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
