use std::{collections::VecDeque, path::Path};

use cagents::{
    agent::{ActivityState, Provider},
    agent_execution::Lineage,
    github,
    model::TerminalId,
    process::CancellationToken,
    repository::{DiffEntry, RepositoryService},
    work::{
        self, Activity, ActivitySource, Comparison, Dirty, Head, HeadComparison, ItemKey, Session,
        Worktree, holders::SendBack,
    },
};

use super::*;

/// Runs `git` in `directory`, away from the person's configuration, and
/// returns what it printed.
pub(in crate::mobile_bridge) fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.invalid")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.invalid")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "git {arguments:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A project whose `feature` branch is checked out with two commits of its
/// own, and whose Git answers for real; GitHub's answers are given.
pub(in crate::mobile_bridge) struct Computer {
    directory: tempfile::TempDir,
    reviews: VecDeque<ReviewAnswer>,
    asked: Vec<ReviewOperation>,
    /// Whether there are too many untracked files to list.
    untracked_overflow: bool,
}

impl Computer {
    pub(in crate::mobile_bridge) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "--quiet", "--initial-branch=main"]);
        std::fs::write(root.join("old name"), "kept\n".repeat(8)).unwrap();
        std::fs::write(root.join("count"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(root.join(".env"), "SECRET\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "--quiet", "-m", "Start"]);
        git(root, &["switch", "--quiet", "-c", "feature"]);
        std::fs::write(root.join("count"), "one\n2\nthree\n").unwrap();
        git(
            root,
            &[
                "commit",
                "--quiet",
                "-am",
                "Count in digits\n\nThey line up.",
            ],
        );
        git(root, &["mv", "old name", "new name"]);
        git(root, &["commit", "--quiet", "-m", "Name it"]);
        Self {
            directory,
            reviews: VecDeque::new(),
            asked: Vec::new(),
            untracked_overflow: false,
        }
    }

    pub(in crate::mobile_bridge) fn root(&self) -> &Path {
        self.directory.path()
    }

    pub(in crate::mobile_bridge) fn write(&self, path: &str, text: &str) {
        std::fs::write(self.root().join(path), text).unwrap();
    }

    pub(in crate::mobile_bridge) fn oid(&self, revision: &str) -> String {
        git(self.root(), &["rev-parse", revision])
    }

    pub(in crate::mobile_bridge) fn project(&self) -> Project {
        Project {
            repository: self.root().join(".git"),
            name: "shop".into(),
            root: Some(self.root().into()),
            base: Some("main".into()),
            scanned_at_unix_ms: Some(1),
            scan_error: None,
            forge: Forge::NotGitHub,
        }
    }

    /// The card of the `feature` branch.
    pub(in crate::mobile_bridge) fn item(&self) -> Item {
        Item {
            project: self.root().join(".git"),
            project_name: "shop".into(),
            key: ItemKey::Branch("feature".into()),
            branch: Some("feature".into()),
            worktree: Some(Worktree {
                path: self.root().into(),
                primary: true,
                locked: false,
                created_at_unix_ms: None,
            }),
            head: Some(Head {
                oid: self.oid("feature"),
                committed_at_unix_ms: None,
            }),
            comparison: Some(Comparison {
                base: "main".into(),
                ahead: 2,
                behind: 0,
            }),
            dirty: None,
            pull_request: None,
            linear: None,
            sessions: Vec::new(),
            last_activity: None,
            error: None,
            column: Column::InProgress,
            derived: Column::InProgress,
            pinned: false,
            head_comparison: None,
            subject: Some("Count in digits".into()),
            summary: None,
            size: None,
        }
    }

    pub(in crate::mobile_bridge) fn board(&self, items: Vec<Item>) -> Board {
        Board {
            generated_at_unix_ms: 1,
            stale_after_days: 7,
            projects: vec![self.project()],
            items,
            linear_unavailable: None,
        }
    }

    fn answer(&mut self, item: &Item, call: api::Call) -> Result<api::Reply, api::Error> {
        let board = self.board(vec![item.clone()]);
        Read::of(call).unwrap()?.answer(&board, self)
    }

    fn changes(&mut self, item: &Item, range: Option<String>) -> api::WorkChanges {
        let call = api::Call::ReadWorkChanges {
            item: item_id(item),
            range,
        };
        *self.answer(item, call).unwrap().changes.unwrap()
    }

    fn file(
        &mut self,
        item: &Item,
        path: &str,
        from: Option<&str>,
        range: Option<String>,
        cursor: Option<String>,
    ) -> Result<api::DetailPage, api::Error> {
        let call = api::Call::ReadWorkFile {
            item: item_id(item),
            path: path.into(),
            from: from.map(str::to_owned),
            range,
            cursor,
        };
        Ok(*self.answer(item, call)?.page.unwrap())
    }
}

impl Repository for Computer {
    fn ask(&mut self, request: RepositoryRequest) -> Result<RepositoryReply, api::Error> {
        let git = RepositoryService::system("git");
        let never = CancellationToken::new();
        Ok(match request {
            RepositoryRequest::WorkRange {
                worktree,
                base,
                head,
            } => {
                RepositoryReply::WorkRange(git.work_range(&worktree, &base, &head, &never).unwrap())
            }
            RepositoryRequest::PushRemote { worktree, branch } => {
                RepositoryReply::PushRemote(git.push_remote(&worktree, &branch, &never).unwrap())
            }
            RepositoryRequest::PushPreview {
                request, commit, ..
            } => RepositoryReply::PushPreview(git.push_preview(&request, &commit, &never).unwrap()),
            RepositoryRequest::Diff(request) => {
                RepositoryReply::Diff(git.diff(&request, &never).unwrap())
            }
            RepositoryRequest::Snapshot {
                worktree, options, ..
            } => {
                let mut read = git
                    .snapshot_if_changed(&worktree, options, None, &never)
                    .unwrap();
                if let SnapshotRead::Changed { snapshot, .. } = &mut read {
                    snapshot.status.untracked_overflow = self.untracked_overflow;
                }
                RepositoryReply::Snapshot(read)
            }
            RepositoryRequest::Review { operation, .. } => {
                self.asked.push(operation);
                RepositoryReply::Review(Ok(self.reviews.pop_front().unwrap()))
            }
            request => panic!("a phone's read asked for {request:?}"),
        })
    }
}

#[test]
fn changes_that_leave_out_untracked_files_are_not_shown_as_everything() {
    let mut computer = Computer::new();
    computer.write("count", "changed\n");
    computer.untracked_overflow = true;
    let item = computer.item();
    let call = api::Call::ReadWorkChanges {
        item: item_id(&item),
        range: None,
    };
    let error = computer.answer(&item, call).unwrap_err();
    assert_eq!(error.code, api::ErrorCode::Unavailable);
    assert!(error.message.contains("too many untracked files"));
}

pub(in crate::mobile_bridge) fn pull_request() -> work::PullRequest {
    work::PullRequest {
        number: 7,
        title: "Count in digits everywhere".into(),
        url: "https://github.com/acme/shop/pull/7".into(),
        state: PullRequestState::Open,
        draft: false,
        head_oid: "a".repeat(40),
        contains_local_head: true,
        checks: Some(Checks::default()),
        review: Some(Review::Required),
        updated_at: "2026-10-21T00:00:30Z".into(),
        read: None,
        size: None,
        created_at: None,
        mergeable: Some(false),
    }
}

fn text(page: &api::DetailPage) -> &str {
    match &page.body {
        api::DetailBody::Diff { patches } => &patches[0].text,
        api::DetailBody::Note { text } => text,
        body => panic!("a file is a patch or a note, not {body:?}"),
    }
}

#[test]
fn the_list_is_what_there_is_to_go_through_last_touched_first() {
    let computer = Computer::new();
    let at = |at_unix_ms| {
        Some(Activity {
            at_unix_ms,
            source: ActivitySource::Commit,
        })
    };
    let session = TerminalId::new();
    let branch = Item {
        last_activity: at(119_999),
        dirty: Some(Dirty {
            paths: 3,
            ..Dirty::default()
        }),
        summary: Some("They line up.".into()),
        column: Column::Stale,
        sessions: vec![Session {
            id: session,
            provider: None,
            title: None,
            state: ActivityState::Idle,
            background: None,
            standing: None,
        }],
        ..computer.item()
    };
    let reviewed = Item {
        key: ItemKey::Branch("reviewed".into()),
        branch: None,
        worktree: None,
        head_comparison: Some(HeadComparison {
            unpushed: Some(true),
            unpulled: None,
        }),
        pull_request: Some(pull_request()),
        ..computer.item()
    };
    let default_branch = Item {
        key: ItemKey::Branch("main".into()),
        branch: Some("main".into()),
        worktree: None,
        ..computer.item()
    };
    let mut board = computer.board(vec![branch.clone(), default_branch, reviewed.clone()]);
    board.projects[0].forge = Forge::Synced {
        at_unix_ms: 1,
        error: Some("no network".into()),
    };

    let sent = |project: &str, number, state| work::holders::SentBack {
        project: computer.root().join(project),
        number,
        state,
    };
    let holders = Holders {
        sent_back: vec![
            sent("another", 7, SendBack::Sent),
            sent(".git", 8, SendBack::Refused),
            sent(".git", 7, SendBack::AgentClosed),
        ],
        ..Holders::default()
    };
    let work = list(&board, Some(&holders), 0);

    let project = translate::path_text(&computer.root().join(".git"));
    assert_eq!(
        work.projects,
        [api::WorkProject {
            id: project.clone(),
            name: "shop".into(),
            reading: false,
            problem: Some("Couldn't read its pull requests: no network".into()),
        }]
    );
    assert_eq!(
        work.items,
        [
            api::WorkItem {
                id: item_id(&reviewed),
                project: project.clone(),
                title: "Count in digits everywhere".into(),
                summary: None,
                branch: None,
                pull_request: Some(api::WorkPullRequest {
                    number: 7,
                    url: "https://github.com/acme/shop/pull/7".into(),
                    state: api::PullRequestState::Open,
                    draft: false,
                    review: Some(api::ReviewState::Required),
                    // It has none in any state.
                    checks: None,
                    conflicts: true,
                    updated_at: Some(1_792_540_830_000),
                }),
                size: None,
                uncommitted: 0,
                unpushed: true,
                touched_at: Some(1_792_540_800_000),
                stale: false,
                sessions: Vec::new(),
                sent_back: Some(api::SentBack {
                    text: "Needs you: its agent is closed".into(),
                    needs_you: true,
                }),
                next_step: Some(api::NextStep {
                    group: api::NextStepGroup::NeedsYou,
                    reason: Some("Its agent is closed".into()),
                }),
            },
            api::WorkItem {
                id: item_id(&branch),
                project,
                title: "Count in digits".into(),
                summary: Some("They line up.".into()),
                branch: Some("feature".into()),
                pull_request: None,
                size: None,
                uncommitted: 3,
                unpushed: false,
                touched_at: Some(60_000),
                stale: true,
                sessions: vec![session.to_string()],
                sent_back: None,
                next_step: None,
            },
        ]
    );
    assert_ne!(item_id(&branch), item_id(&reviewed));

    // gh's words for being offline are about the computer, not the phone.
    board.projects[0].forge = Forge::Unavailable {
        reason: "error connecting to api.github.com".into(),
    };
    let problem = list(&board, None, 0).projects.remove(0).problem.unwrap();
    assert!(problem.ends_with(" can't reach GitHub."), "{problem}");
    assert!(!problem.contains("api.github.com"), "{problem}");

    // A pull request made elsewhere: the board names its branch all the same.
    let elsewhere = Item {
        key: ItemKey::Branch("elsewhere".into()),
        branch: Some("elsewhere".into()),
        head: None,
        ..reviewed
    };
    let mut board = computer.board(vec![elsewhere]);
    board.projects[0].forge = Forge::Pending;
    let work = list(&board, None, 0);
    assert_eq!(work.items[0].branch, None);
    assert_eq!(work.items[0].next_step, None, "nobody said whose it is");
    assert!(work.projects[0].reading, "GitHub hasn't answered yet");
}

/// What was left in the project's own checkout, where an agent works unless it
/// has a worktree, is listed as on the desktop, and read like any other work.
#[test]
fn what_was_left_in_the_main_checkout_is_listed_and_read() {
    let mut computer = Computer::new();
    git(computer.root(), &["switch", "--quiet", "main"]);
    computer.write("count", "one\n2\n3\n");
    let left = |ahead, paths| Item {
        key: ItemKey::Branch("main".into()),
        branch: Some("main".into()),
        head: Some(Head {
            oid: computer.oid("main"),
            committed_at_unix_ms: None,
        }),
        comparison: Some(Comparison {
            base: "origin/main".into(),
            ahead,
            behind: 0,
        }),
        dirty: Some(Dirty {
            paths,
            ..Dirty::default()
        }),
        subject: (ahead > 0).then(|| "Count in digits".into()),
        summary: (ahead > 0).then(|| "They line up.".into()),
        ..computer.item()
    };
    let listed = |item: &Item, base: Option<&str>| {
        let mut board = computer.board(vec![item.clone()]);
        board.projects[0].base = base.map(str::to_owned);
        list(&board, None, 0).items.pop()
    };
    let origin = Some("origin/main");

    assert_eq!(listed(&left(0, 0), origin), None, "there is nothing left");
    let changed = left(0, 1);
    for base in [origin, None] {
        let item = listed(&changed, base).unwrap();
        assert_eq!((&*item.title, item.uncommitted), ("main", 1));
        assert_eq!(item.branch.as_deref(), Some("main"));
        assert_eq!(item.summary, None);
    }
    // Called by the branch, and not by what its first commit is about.
    let committed = |ahead| {
        let item = listed(&left(ahead, 0), origin).unwrap();
        (item.title, item.summary.unwrap())
    };
    assert_eq!(
        committed(1),
        ("main".into(), "Has 1 commit that isn’t pushed.".into())
    );
    assert_eq!(committed(2).1, "Has 2 commits that aren’t pushed.");

    let changes = computer.changes(&changed, None);
    assert!(changes.commits.is_empty() && changes.files.is_empty());
    let uncommitted: Vec<_> = (changes.uncommitted.iter())
        .map(|file| &*file.path)
        .collect();
    assert_eq!(uncommitted, ["count"]);
}

#[test]
fn a_checkout_without_a_commit_yet_lists_what_is_in_it() {
    let mut computer = Computer::new();
    git(
        computer.root(),
        &["checkout", "--quiet", "--orphan", "fresh"],
    );
    let item = Item {
        key: ItemKey::Branch("fresh".into()),
        branch: Some("fresh".into()),
        head: None,
        comparison: None,
        ..computer.item()
    };

    let changes = computer.changes(&item, None);

    assert_eq!((changes.range, changes.commits.len()), (None, 0));
    let paths: Vec<_> = (changes.uncommitted.iter())
        .map(|file| &*file.path)
        .collect();
    assert_eq!(paths, [".gitignore", "count", "new name"]);
}

/// The rule itself is tested where it is shared; what a phone is told of it
/// here.
#[test]
fn what_comes_next_gives_a_reason_only_where_the_item_does_not() {
    let computer = Computer::new();
    let agent = |state| Session {
        id: TerminalId::new(),
        provider: Some(Provider::Claude),
        title: None,
        state,
        background: None,
        standing: None,
    };
    let now = 1_800_000_000_000;
    let with = |change: &dyn Fn(&mut Item, &mut work::PullRequest)| {
        let mut item = computer.item();
        let mut pull_request = work::PullRequest {
            mergeable: Some(true),
            review: None,
            read: Some(work::Read::new("someone", now)),
            ..pull_request()
        };
        change(&mut item, &mut pull_request);
        item.pull_request = Some(pull_request);
        next(&item, &Holders::default(), now).map(|step| (step.group, step.reason))
    };
    use api::NextStepGroup::{NeedsYou, ReadyToMerge, UnderWay};

    assert_eq!(with(&|_, _| ()), Some((ReadyToMerge, None)));
    assert_eq!(
        with(&|_, it| it.mergeable = Some(false)),
        Some((NeedsYou, None))
    );
    assert_eq!(
        with(&|_, it| it.review = Some(Review::Required)),
        Some((UnderWay, Some("Waits for a review".into())))
    );
    assert_eq!(
        with(&|item, _| item.sessions = vec![agent(ActivityState::Approval)]),
        Some((NeedsYou, None)),
        "its session's state says so"
    );
    assert_eq!(
        with(&|_, it| it.contains_local_head = false),
        Some((NeedsYou, Some("Has commits that aren't pushed".into())))
    );
    assert_eq!(with(&|_, it| it.draft = true), None);

    // An agent at work on it from another checkout is on no row of it.
    let session = TerminalId::new();
    let holder = work::holders::Contributor {
        session,
        lineage: Lineage(session),
        provider: Some(Provider::Claude),
        title: None,
        state: work::holders::Standing::Waiting,
        account: None,
        limit: None,
        cache: None,
        relation: work::Relation::Pushed,
        first_at_unix_ms: 0,
        last_at_unix_ms: 0,
        by_subagent: false,
        moved_on: false,
    };
    let item = computer.item();
    let holders = Holders {
        cards: vec![work::holders::Held {
            project: item.project.clone(),
            key: item.key.clone(),
            holder,
        }],
        ..Holders::default()
    };
    let step = next(&item, &holders, now).unwrap();
    assert_eq!(step.group, NeedsYou);
    assert_eq!(
        step.reason.as_deref(),
        Some("Its agent waits for your answer")
    );
}

#[test]
fn a_pull_request_its_agent_went_on_from_is_under_way_only_with_a_problem() {
    use api::NextStepGroup::{NeedsYou, ReadyToMerge, UnderWay};
    use work::holders::Standing;

    let computer = Computer::new();
    let now = 1_800_000_000_000;
    let hour = 60 * 60 * 1_000;
    let session = TerminalId::new();
    let group = |state, mergeable| {
        let mut item = computer.item();
        item.pull_request = Some(work::PullRequest {
            mergeable: Some(mergeable),
            review: None,
            read: Some(work::Read::new("someone", now)),
            ..pull_request()
        });
        let held = |key, last_at_unix_ms| work::holders::Held {
            project: item.project.clone(),
            key,
            holder: work::holders::Contributor {
                session,
                lineage: Lineage(session),
                provider: Some(Provider::Claude),
                title: None,
                state,
                account: None,
                limit: None,
                cache: None,
                relation: work::Relation::Pushed,
                first_at_unix_ms: 0,
                last_at_unix_ms,
                by_subagent: false,
                moved_on: false,
            },
        };
        let holders = Holders {
            cards: vec![
                held(item.key.clone(), now - hour),
                held(ItemKey::Branch("its next one".into()), now),
            ],
            ..Holders::default()
        };
        next(&item, &holders, now).unwrap().group
    };
    assert_eq!(group(Standing::Working, true), ReadyToMerge);
    assert_eq!(group(Standing::Waiting, true), ReadyToMerge);
    assert_eq!(
        group(Standing::Working, false),
        UnderWay,
        "it is told of the conflict once it rests"
    );
    assert_eq!(group(Standing::Idle, false), NeedsYou);
}

#[test]
fn a_branch_changes_what_it_adds_to_the_default_branch_and_what_is_uncommitted() {
    let mut computer = Computer::new();
    let item = computer.item();
    computer.write("count", "one\n2\n3\n");
    git(computer.root(), &["add", "count"]);
    computer.write("count", "one\n2\n3\n4\n");
    computer.write("notes", "a\nb\n");

    let changes = computer.changes(&item, None);

    let range = format!("{}..{}", computer.oid("main"), computer.oid("feature"));
    assert_eq!(changes.range, Some(range.clone()));
    assert_eq!(
        changes
            .commits
            .iter()
            .map(|commit| (commit.subject.as_str(), commit.body.as_str()))
            .collect::<Vec<_>>(),
        [("Name it", ""), ("Count in digits", "They line up.")]
    );
    assert_eq!(changes.commits[0].author, "Ada");
    assert_eq!(changes.commits[0].id, computer.oid("feature"));
    let file =
        |path: &str, change, from: Option<&str>, added_lines, removed_lines| api::FileChange {
            path: path.into(),
            change,
            from: from.map(str::to_owned),
            added_lines,
            removed_lines,
            preview: Vec::new(),
        };
    assert_eq!(
        changes.files,
        [
            file("count", api::ChangeKind::Updated, None, 1, 1),
            file("new name", api::ChangeKind::Renamed, Some("old name"), 0, 0),
        ]
    );
    // A file that is staged and changed since is one file.
    assert_eq!(
        changes.uncommitted,
        [
            file("count", api::ChangeKind::Updated, None, 2, 1),
            file("notes", api::ChangeKind::Added, None, 2, 0),
        ]
    );
    assert_eq!((changes.more_commits, changes.more_files), (false, 0));

    // Naming the same commits reads the same, whatever the checkout is on.
    assert_eq!(computer.changes(&item, Some(range)).files, changes.files);
}

#[test]
fn a_file_is_one_patch_from_the_commits_or_of_everything_uncommitted() {
    let mut computer = Computer::new();
    let item = computer.item();
    let range = format!("{}..{}", computer.oid("main"), computer.oid("feature"));
    computer.write("count", "one\n2\n3\n");
    git(computer.root(), &["add", "count"]);
    computer.write("count", "one\n2\n3\n4\n");
    computer.write("notes", "a\nb\n");
    computer.write("picture", "\0\u{1}");

    let committed = computer.file(&item, "count", None, Some(range.clone()), None);
    assert_eq!(
        text(&committed.unwrap()),
        "@@ -1,3 +1,3 @@\n one\n-two\n+2\n three\n"
    );
    let renamed = computer.file(&item, "new name", Some("old name"), Some(range), None);
    assert_eq!(text(&renamed.unwrap()), "No line of this file changed.");

    let mut uncommitted = |path: &str| computer.file(&item, path, None, None, None);
    assert_eq!(
        text(&uncommitted("count").unwrap()),
        "@@ -1,3 +1,4 @@\n one\n 2\n-three\n+3\n+4\n"
    );
    assert_eq!(
        text(&uncommitted("notes").unwrap()),
        "@@ -0,0 +1,2 @@\n+a\n+b\n"
    );
    assert_eq!(
        text(&uncommitted("picture").unwrap()),
        "This file isn't text."
    );
    // What Git doesn't list as changed is not the phone's to read: neither a
    // file it ignores nor one outside the checkout.
    for path in [".env", ".gitignore", "../elsewhere", "/etc/hostname"] {
        assert_eq!(
            uncommitted(path).unwrap_err().code,
            api::ErrorCode::NotFound,
            "{path}"
        );
    }
}

/// Elsewhere a file can't have such a name.
#[cfg(target_os = "linux")]
#[test]
fn a_committed_file_whose_name_is_not_utf_8_is_read_and_not_said_to_be_empty() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let mut computer = Computer::new();
    let base = computer.oid("feature");
    let write = |computer: &Computer, name: &[u8], text: &str| {
        std::fs::write(computer.root().join(OsStr::from_bytes(name)), text).unwrap();
    };
    write(&computer, b"caf\xe9", "one\n");
    write(&computer, b"twin\xe8", "a\n");
    write(&computer, b"twin\xe9", "b\n");
    git(computer.root(), &["add", "."]);
    git(computer.root(), &["commit", "--quiet", "-m", "Add them"]);
    let item = computer.item();
    let range = format!("{base}..{}", computer.oid("feature"));

    let listed = computer.changes(&item, Some(range.clone())).files;
    assert_eq!(listed[0].path, "caf\u{fffd}");
    let mut read = |path: &str| computer.file(&item, path, None, Some(range.clone()), None);
    assert_eq!(
        text(&read("caf\u{fffd}").unwrap()),
        "@@ -0,0 +1,1 @@\n+one\n"
    );
    // Which of two it is can't be told, nor what a name not listed is.
    assert_eq!(
        read("twin\u{fffd}").unwrap_err().code,
        api::ErrorCode::Unavailable
    );
    assert_eq!(
        read("tea\u{fffd}").unwrap_err().code,
        api::ErrorCode::NotFound
    );
    assert_eq!(text(&read("tea").unwrap()), "This file is no longer there.");
}

#[test]
fn a_long_patch_is_read_in_pages_until_it_changes() {
    let mut computer = Computer::new();
    let item = computer.item();
    let lines = |count: usize| {
        (0..count)
            .map(|line| format!("line {line}\n"))
            .collect::<String>()
    };
    computer.write("long", &lines(12_000));

    let mut read = String::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
        let page = computer
            .file(&item, "long", None, None, cursor.take())
            .unwrap();
        assert!(text(&page).len() <= PATCH_PAGE_BYTES);
        assert!(text(&page).ends_with('\n'));
        read.push_str(text(&page));
        pages += 1;
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(read.lines().count(), 12_001);
    assert!(read.ends_with("+line 11999\n"));

    let first = computer.file(&item, "long", None, None, None).unwrap();
    computer.write("long", &lines(12_001));
    let next = computer.file(&item, "long", None, None, first.next);
    assert_eq!(next.unwrap_err().code, api::ErrorCode::BadRequest);
}

#[test]
fn a_pull_request_says_what_github_has_of_it() {
    let mut computer = Computer::new();
    let item = Item {
        pull_request: Some(pull_request()),
        ..computer.item()
    };
    let checks = serde_json::json!([
        {
            "__typename": "CheckRun",
            "name": "lint",
            "status": "COMPLETED",
            "conclusion": "SUCCESS",
            "detailsUrl": "https://github.com/acme/shop/runs/1",
            "workflowName": "CI",
        },
        {
            "__typename": "StatusContext",
            "context": "deploy",
            "state": "FAILURE",
            "targetUrl": "https://ci.example.invalid/2",
        },
    ]);
    computer
        .reviews
        .push_back(ReviewAnswer::PullRequest(Box::new(PullRequest {
            title: "Count in digits everywhere".into(),
            body: Some("They line up.\n\n## Why\n\nEasier to read.".into()),
            base_ref_oid: Some("b".repeat(40)),
            status_check_rollup: Some(serde_json::from_value(checks).unwrap()),
            ..github::fixture_pull_request(7)
        })));

    let call = api::Call::ReadPullRequest {
        item: item_id(&item),
    };
    let page = *computer.answer(&item, call).unwrap().pull_request.unwrap();

    assert_eq!(
        computer.asked,
        [ReviewOperation::PullRequest(
            PullRequestKey::from_url("https://github.com/acme/shop/pull/7").unwrap()
        )]
    );
    assert_eq!(page.title, "Count in digits everywhere");
    assert_eq!(page.body, "They line up.\n\n## Why\n\nEasier to read.");
    assert_eq!(
        (page.head.as_str(), page.base.as_str()),
        ("feature", "main")
    );
    assert_eq!(
        page.range,
        Some(format!("{}..{}", "b".repeat(40), "a".repeat(40)))
    );
    // The one that failed comes first.
    assert_eq!(
        page.checks,
        [
            api::Check {
                name: "deploy".into(),
                workflow: None,
                state: api::CheckState::Failed,
                url: Some("https://ci.example.invalid/2".into()),
            },
            api::Check {
                name: "lint".into(),
                workflow: Some("CI".into()),
                state: api::CheckState::Passed,
                url: Some("https://github.com/acme/shop/runs/1".into()),
            },
        ]
    );
}

#[test]
fn a_pull_request_whose_commits_are_not_here_is_fetched_to_be_read() {
    let mut computer = Computer::new();
    let item = Item {
        pull_request: Some(pull_request()),
        worktree: None,
        ..computer.item()
    };
    let (base, head) = (computer.oid("main"), computer.oid("feature"));
    let mirror = |name: &str| ValidatedRefName::parse(format!("refs/cagents/pull/7/{name}"));
    computer.reviews.extend([
        ReviewAnswer::PullRequest(Box::new(PullRequest {
            base_ref_oid: Some(base.clone()),
            head_ref_oid: head.clone(),
            ..github::fixture_pull_request(7)
        })),
        ReviewAnswer::MatchedRemote(Some("origin".into())),
        ReviewAnswer::Range(cagents::repository::PullRequestRange {
            number: 7,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            head_mirror: mirror("head").unwrap(),
            base_mirror: mirror("base").unwrap(),
            head: Oid::parse(head.as_str()).unwrap(),
            base_tip: Oid::parse(base.as_str()).unwrap(),
            merge_base: Oid::parse(base.as_str()).unwrap(),
        }),
    ]);

    let absent = format!("{}..{}", "b".repeat(40), "a".repeat(40));
    let changes = computer.changes(&item, Some(absent));

    assert_eq!(changes.range, Some(format!("{base}..{head}")));
    assert_eq!(changes.commits.len(), 2);
    assert_eq!(changes.uncommitted, []);
    // From the base GitHub recorded, which the branch has moved on from once
    // the pull request is merged.
    assert_eq!(
        computer.asked[2],
        ReviewOperation::FetchRange(PullRequestFetch {
            remote: "origin".into(),
            number: 7,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            base: Some(Oid::parse(base.as_str()).unwrap()),
            head: Oid::parse(head.as_str()).unwrap(),
        })
    );

    // Commits here are read as they are, without asking GitHub anything.
    computer.asked.clear();
    let here = computer.changes(&item, changes.range.clone());
    assert_eq!(here.files, changes.files);
    assert_eq!(computer.asked, []);
}

#[test]
fn commits_not_pushed_yet_are_read_against_the_pull_requests_own_base() {
    let mut computer = Computer::new();
    // The pull request merges its last pushed commit into the first of them.
    let (base, pushed) = (computer.oid("feature~1"), computer.oid("feature"));
    computer.write("count", "one\n2\n3\n");
    git(computer.root(), &["commit", "--quiet", "-am", "Three too"]);
    let here = computer.oid("feature");
    let mut item = Item {
        pull_request: Some(pull_request()),
        head_comparison: Some(HeadComparison {
            unpushed: Some(true),
            unpulled: Some(false),
        }),
        ..computer.item()
    };
    let range = format!("{base}..{pushed}");

    let changes = computer.changes(&item, Some(range.clone()));

    assert_eq!(changes.range, Some(format!("{base}..{here}")));
    let subjects = |changes: &api::WorkChanges| {
        let subjects = changes.commits.iter().map(|commit| &commit.subject);
        subjects.cloned().collect::<Vec<_>>()
    };
    assert_eq!(subjects(&changes), ["Three too", "Name it"]);

    // What the pull request has beyond the branch here is its own.
    item.head_comparison = Some(HeadComparison {
        unpushed: Some(false),
        unpulled: Some(true),
    });
    let changes = computer.changes(&item, Some(range));
    assert_eq!(subjects(&changes), ["Name it"]);
}

#[test]
fn a_branch_that_is_not_here_is_not_said_to_change_nothing() {
    let mut computer = Computer::new();
    let item = Item {
        pull_request: Some(pull_request()),
        head: None,
        worktree: None,
        ..computer.item()
    };
    let call = api::Call::ReadWorkChanges {
        item: item_id(&item),
        range: None,
    };
    assert_eq!(
        computer.answer(&item, call).unwrap_err().code,
        api::ErrorCode::Unavailable
    );
}

#[test]
fn a_request_names_only_what_the_list_gave_it() {
    let mut computer = Computer::new();
    let item = computer.item();
    let changes = |item: &str, range: Option<&str>| api::Call::ReadWorkChanges {
        item: item.into(),
        range: range.map(str::to_owned),
    };
    let mut code = |call| computer.answer(&item, call).unwrap_err().code;
    assert_eq!(
        code(changes("feature", None)),
        api::ErrorCode::NotFound,
        "a branch's name isn't its ID"
    );
    let id = item_id(&item);
    for range in ["main..feature", "HEAD", "--output=x..HEAD"] {
        assert_eq!(code(changes(&id, Some(range))), api::ErrorCode::BadRequest);
    }
    let of_pull_request = api::Call::ReadPullRequest { item: id };
    assert_eq!(code(of_pull_request), api::ErrorCode::NotFound);
}

#[test]
fn an_answer_lists_so_many_files_and_says_how_many_more() {
    let file = |index: usize| api::FileChange {
        path: index.to_string(),
        change: api::ChangeKind::Added,
        from: None,
        added_lines: 1,
        removed_lines: 0,
        preview: Vec::new(),
    };
    let changes = work_changes(None, (0..MAX_FILES + 3).map(file).collect());
    assert_eq!(changes.uncommitted.len(), MAX_FILES);
    assert_eq!((changes.more_files, changes.more_uncommitted), (3, Some(3)));

    // Those left out of what the commits change are told apart.
    let committed = |files: usize| WorkRange {
        head: Oid::parse("b".repeat(40)).unwrap(),
        merge_base: Oid::parse("a".repeat(40)).unwrap(),
        entries: (0..files)
            .map(|index| DiffEntry {
                path: RepoPath::parse(format!("committed/{index}")).unwrap(),
                old_path: None,
                kind: ChangeKind::Added,
                added_lines: Some(1),
                removed_lines: Some(0),
            })
            .collect(),
        commits: Vec::new(),
        more_commits: false,
        earlier_commits: None,
    };
    let changes = work_changes(Some(committed(MAX_FILES)), (0..2).map(file).collect());
    assert_eq!(changes.files.len(), MAX_FILES - 2);
    assert_eq!((changes.more_files, changes.more_uncommitted), (2, Some(0)));
    let changes = work_changes(Some(committed(1)), (0..2).map(file).collect());
    assert_eq!((changes.more_files, changes.more_uncommitted), (0, None));
}
