use super::test_support::*;
use super::*;
use crate::github::RemoteValue;

fn listed(number: u64) -> ListedPullRequest {
    ListedPullRequest::new(pull_request(number), browser_unix_ms(), None)
}

/// A long title takes the summary's three lines and no more, the last
/// fading where it runs out, while a short one keeps its own height.
#[test]
fn summary_title_is_held_to_its_lines() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{layout, widget::Tree};

    let height = |title: &'static str| {
        let mut title: Element<'_, ()> = crate::ui_controls::FadeText::heading(title)
            .lines(SUMMARY_TITLE_LINES)
            .width(Length::Fill)
            .into();
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(title.as_widget());
        title
            .as_widget_mut()
            .layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(160.0, 1000.0)),
            )
            .size()
            .height
    };
    let line = height("Fix it");
    assert!(line > 0.0);
    let long = height(
        "Pack my box with five dozen liquor jugs. Sphinx of black quartz, \
             judge my vow. The five boxing wizards jump quickly over the lazy dog.",
    );
    assert_eq!(long, SUMMARY_TITLE_LINES as f32 * line);
}

pub(super) fn open_with(state: &mut State, loaded: Loaded) {
    drop(state.update(Action::Open(target(1))));
    finish_load(state, loaded);
}

#[test]
fn a_listed_review_loads_from_an_ssh_alias_and_checks_its_authority() {
    use crate::github::{GitHubService, ListPullRequestsRequest, PullRequestStateFilter};
    use crate::repository::{CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput};
    use std::{collections::VecDeque, sync::Mutex};

    /// Answers each command once, with the first answer left for it: a review
    /// that opens asks GitHub and Git at the same time.
    struct Sequence(Mutex<VecDeque<(&'static str, &'static str, String)>>);
    impl ProcessExecutor for Sequence {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let (_, argument, stdout) = {
                let mut answers = self.0.lock().unwrap();
                let answer = answers.iter().position(|(program, argument, _)| {
                    command.program == Path::new(program)
                        && command.arguments.iter().any(|arg| arg == argument)
                });
                answers
                    .remove(answer.unwrap_or_else(|| panic!("{command:?}")))
                    .unwrap()
            };
            if argument.starts_with('+') {
                for expected in ["origin", "+refs/pull/1/head:refs/cagents/pull/1/head"] {
                    assert!(
                        command.arguments.iter().any(|arg| arg == expected),
                        "{command:?}"
                    );
                }
            }
            // The commits aren't here yet.
            let success = argument != "rev-list";
            Ok(ProcessOutput {
                success,
                exit_code: Some(if success { 0 } else { 128 }),
                signal: None,
                stdout: stdout.into_bytes(),
                stderr: vec![],
            })
        }
    }

    let host = "review-remote-casing.invalid";
    let mut pr = serde_json::to_value(pull_request(1)).unwrap();
    pr["url"] = format!("https://{host}/carsonburke/cagents/pull/1").into();
    pr["baseRefOid"] = "b".repeat(40).into();
    let mut refresh_pr = pr.clone();
    refresh_pr["viewerDidAuthor"] = false.into();
    refresh_pr["reviews"] = serde_json::json!({
        "nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}
    });
    refresh_pr["files"] = serde_json::json!({
        "nodes": [{"path": "file.rs", "viewerViewedState": "VIEWED"}],
        "pageInfo": {"hasNextPage": false, "endCursor": null}
    });
    let refresh = serde_json::json!({"data": {
        "viewer": {"login": "reviewer"}, "repository": {"pullRequest": refresh_pr}
    }});
    let remote_config = "remote.origin.url\ngit@github-work:carsonburke/cagents.git\0".to_owned();
    let repo_view = serde_json::json!({
        "nameWithOwner": "CarsonBurke/Cagents",
        "url": format!("https://{host}/CarsonBurke/Cagents")
    })
    .to_string();
    let ssh_config = format!("hostname {host}\n");
    let executor = Arc::new(Sequence(Mutex::new(VecDeque::from([
        ("git", "config", remote_config.clone()),
        ("gh", "repo", repo_view.clone()),
        ("gh", "list", serde_json::json!([pr.clone()]).to_string()),
        ("gh", "graphql", format!("HTTP/2.0 200 OK\r\n\r\n{refresh}")),
        ("git", "config", remote_config.clone()),
        ("ssh", "github-work", ssh_config.clone()),
        ("ssh", "git", ssh_config.clone()),
        ("gh", "repo", repo_view),
        ("gh", "view", pr.to_string()),
        ("git", "rev-list", String::new()),
        (
            "git",
            "--git-common-dir",
            "/fixture/review-remote-casing/.git\n".into(),
        ),
        // The base is GitHub's `baseRefOid`, not wherever `main` now points.
        (
            "git",
            "+bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb:refs/cagents/pull/1/base",
            String::new(),
        ),
        (
            "git",
            "refs/cagents/pull/1/head^{commit}",
            format!("{}\n", "a".repeat(40)),
        ),
        (
            "git",
            "refs/cagents/pull/1/base^{commit}",
            format!("{}\n", "b".repeat(40)),
        ),
        ("git", "merge-base", format!("{}\n", "c".repeat(40))),
        ("git", "--name-status", "M\0file.rs\0".into()),
        ("git", "--numstat", "1\t0\tfile.rs\0".into()),
        ("git", "config", remote_config),
        ("ssh", "github-work", ssh_config.clone()),
        ("ssh", "git", ssh_config),
        ("gh", "graphql", format!("HTTP/2.0 200 OK\r\n\r\n{refresh}")),
    ]))));
    let git = RepositoryService::new("git", executor.clone());
    let api = GitHubService::new("gh", executor.clone());
    let worktree = Path::new("/fixture/review-remote-casing");
    let cancellation = CancellationToken::new();
    let remotes = git.remotes(worktree, &cancellation).unwrap();
    let repository = api
        .resolve_repository(worktree, &remotes, &cancellation)
        .unwrap();
    assert_eq!(repository.owner, "CarsonBurke");
    assert_eq!(repository.name, "Cagents");
    let listed = api
        .list(
            &ListPullRequestsRequest {
                repository: repository.clone(),
                state: PullRequestStateFilter::Open,
                limit: 10,
            },
            &cancellation,
        )
        .unwrap();
    assert_eq!(listed.len(), 1);
    let target = ReviewTarget {
        repository,
        worktree: worktree.into(),
        pull_request: Arc::new(listed.into_iter().next().unwrap()),
    };
    let loaded = load_review(&api, &git, &target, None, &cancellation)
        .expect("a listed review must load from its SSH alias");
    discussion::verify_authority(
        &api,
        &git,
        &discussion::Authority {
            target,
            context: loaded.context.clone(),
            merge_base: Some(loaded.range.merge_base.clone()),
        },
        &cancellation,
    )
    .expect("the same alias must verify before a change");
    assert_eq!(loaded.context.viewer, "reviewer");
    assert_eq!(loaded.range.head.as_str(), "a".repeat(40));
    assert_eq!(loaded.entries.len(), 1);
    assert_eq!(loaded.entries[0].path, path("file.rs"));
    assert_eq!(loaded.entries[0].kind, ChangeKind::Modified);
    assert_eq!(loaded.entries[0].added_lines, Some(1));
    assert_eq!(loaded.entries[0].removed_lines, Some(0));
    assert_eq!(
        loaded.files.files[0].viewer_viewed_state,
        FileViewedState::Viewed
    );
    assert!(executor.0.lock().unwrap().is_empty());
}

/// The discussion is asked for beside the review, and waits for it if it
/// arrives first. The next refresh reads it again, as GitHub may have answered
/// it before a comment that the review's answer already counts.
#[test]
fn a_discussion_that_arrives_before_its_review_shows_once_the_review_does() {
    let (mut state, _) = state();
    drop(state.update(Action::Open(target(1))));
    let arrived = |state: &State| {
        Action::Discussion(discussion_ui::Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Ok(Arc::default()),
        })
    };
    let action = arrived(&state);
    drop(state.update(action));
    assert!(!state.discussion.has_conversation());
    finish_load(&mut state, loaded(Vec::new(), Vec::new()));
    assert!(state.discussion.has_conversation());
    assert!(state.force_conversation);

    let action = arrived(&state);
    drop(state.update(action));
    assert!(!state.force_conversation);

    // The review can be first as well.
    let (mut state, _) = test_support::state();
    drop(state.update(Action::Open(target(1))));
    finish_load(&mut state, loaded(Vec::new(), Vec::new()));
    assert!(!state.discussion.has_conversation());
    let action = arrived(&state);
    drop(state.update(action));
    assert!(state.discussion.has_conversation());

    // Nothing changed since before it was asked for, so it stands.
    let (mut state, _) = test_support::state();
    drop(state.update(Action::Open(target(1))));
    let mut unchanged = loaded(Vec::new(), Vec::new());
    unchanged.discussion_stamp = Some(target(1).pull_request.updated_at.clone());
    finish_load(&mut state, unchanged);
    let action = arrived(&state);
    drop(state.update(action));
    assert!(!state.force_conversation);
}

#[test]
fn unchanged_refresh_never_calls_git_or_rewrites_unchanged_cache() {
    struct NoGit;
    impl crate::repository::ProcessExecutor for NoGit {
        fn execute(
            &self,
            _: &crate::repository::CommandSpec,
            _: &CancellationToken,
        ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure> {
            panic!("unchanged review must not run Git, including fetch or diff");
        }
    }
    let api = ScriptedApi::new();
    let previous = loaded(
        vec![entry("file.rs", ChangeKind::Modified)],
        vec![remote_file("file.rs", true)],
    );
    *api.context.lock().unwrap() = Some(previous.context.clone());
    *api.page.lock().unwrap() = Some(crate::github::PullRequestFilePage {
        files: previous.files.files.clone(),
        next_cursor: None,
        viewer: previous.context.viewer.clone(),
        pull_request_id: previous.context.pull_request_id.clone(),
        head_oid: previous.context.head_oid.clone(),
        base_oid: previous.context.base_oid.clone(),
    });
    let refreshed = load_review(
        &api,
        &RepositoryService::new("git", Arc::new(NoGit)),
        &target(1),
        Some(&previous),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        api.context_calls.load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    let (mut state, _) = state();
    state.target = Some(target(1));
    state.adopt(&previous);
    state.cache_dirty = false;
    state.adopt(&refreshed);
    assert!(!state.cache_dirty);
}

#[tokio::test]
async fn closing_a_pending_review_load_does_not_pause_host_polling() {
    use cosmic::iced::futures::StreamExt;

    struct NeverExecute;
    impl crate::repository::ProcessExecutor for NeverExecute {
        fn execute(
            &self,
            _: &crate::repository::CommandSpec,
            _: &CancellationToken,
        ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure> {
            panic!("closed review must cancel before launching its read");
        }
    }
    let host = "review-cancelled-load-test.invalid";
    let api = Arc::new(crate::github::GitHubService::new(
        "gh",
        Arc::new(NeverExecute),
    ));
    let mut state = State::new(api, RepositoryService::system("git"));
    let mut target = target(1);
    target.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    assert!(crate::github::polling::ready(host, false));
    let task = state.open(target);
    let generation = state.generation;
    drop(state.close());
    assert_ne!(state.generation, generation);

    let mut stream = iced::runtime::task::into_stream(task).unwrap();
    let mut completions = 0;
    while let Some(action) = stream.next().await {
        if let iced::runtime::Action::Output(action) = action {
            // The review, and the discussion asked for beside it.
            assert!(matches!(
                &action,
                Action::Loaded { result: Err(_), .. }
                    | Action::Discussion(discussion_ui::Action::Loaded { result: Err(_), .. })
            ));
            drop(state.update_inner(action));
            completions += 1;
        }
    }
    assert_eq!(completions, 2);
    assert_eq!(state.load, LoadState::Idle);
    assert!(state.target.is_none());
    assert!(crate::github::polling::ready(host, false));
    assert!(crate::github::polling::ready(host, true));
    assert!(crate::github::polling::rate_limit(host).is_none());
}

fn viewed_folder_fixture(viewed: bool) -> (tempfile::TempDir, State, Arc<ScriptedApi>) {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(dir.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(["remote", "add", "origin", "https://github.com/o/r"])
            .status()
            .unwrap()
            .success()
    );
    let (mut state, api) = state();
    let mut target = target(1);
    target.worktree = dir.path().into();
    state.target = Some(target);
    let files: Vec<_> = (0..200).map(|i| format!("folder/file-{i:03}.rs")).collect();
    let previous = loaded(
        files
            .iter()
            .map(|name| entry(name, ChangeKind::Modified))
            .collect(),
        files
            .iter()
            .map(|name| remote_file(name, !viewed))
            .collect(),
    );
    *api.context.lock().unwrap() = Some(previous.context.clone());
    state.adopt(&previous);
    (dir, state, api)
}

#[tokio::test]
async fn two_hundred_folder_marks_recheck_authority_for_each_of_four_chunks() {
    use cosmic::iced::futures::StreamExt;
    for viewed in [true, false] {
        let (_dir, mut state, api) = viewed_folder_fixture(viewed);
        let task = state.update(Action::SetDirectoryViewed {
            directory: path("folder"),
            viewed,
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let mut completions = 0;
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                let Action::ViewedApplied { results, .. } = &action else {
                    panic!("expected one progress receipt per chunk: {action:?}");
                };
                assert_eq!(results.len(), 50);
                assert!(results.iter().all(|(_, value, outcome)| {
                    *value == viewed && matches!(outcome, ViewedOutcome::Applied)
                }));
                drop(state.update(action));
                completions += 1;
                assert_eq!(
                    state
                        .files
                        .iter()
                        .filter(|file| file.sync == ViewedSync::Settled)
                        .count(),
                    completions * 50
                );
            }
        }
        assert_eq!(completions, 4);
        assert_eq!(
            api.context_calls.load(std::sync::atomic::Ordering::Relaxed),
            4
        );
        assert_eq!(
            api.batch_calls.load(std::sync::atomic::Ordering::Relaxed),
            4
        );
        assert_eq!(api.viewed.lock().unwrap().len(), 200);
        assert!(
            state
                .files
                .iter()
                .all(|file| file.viewed == viewed && file.sync == ViewedSync::Settled)
        );
    }
}

#[tokio::test]
async fn remote_head_change_between_viewed_chunks_keeps_progress_and_refuses_the_rest() {
    use cosmic::iced::futures::StreamExt;
    for viewed in [true, false] {
        let (_dir, mut state, api) = viewed_folder_fixture(viewed);
        let original_context = state.context.clone().unwrap();
        let task = state.update(Action::SetDirectoryViewed {
            directory: path("folder"),
            viewed,
        });
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        let mut completions = 0;
        let mut summaries = 0;
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                match &action {
                    Action::ViewedApplied { results, .. } => {
                        completions += 1;
                        assert_eq!(results.len(), 50);
                        assert!(results.iter().all(|(_, value, outcome)| {
                            *value == viewed
                                && if completions == 1 {
                                    matches!(outcome, ViewedOutcome::Applied)
                                } else {
                                    matches!(outcome, ViewedOutcome::NotApplied(message)
                                        if message.contains("diff revision changed"))
                                }
                        }));
                        drop(state.update(action));
                        if completions == 1 {
                            assert!(state.files[..50].iter().all(|file| {
                                file.viewed == viewed && file.sync == ViewedSync::Settled
                            }));
                            assert!(state.files[50..].iter().all(|file| {
                                file.viewed == viewed && file.sync == ViewedSync::Pending
                            }));
                            // Only GitHub moves to H2; no local refresh cancels H1.
                            api.context.lock().unwrap().as_mut().unwrap().head_oid = "d".repeat(40);
                        } else if completions == 2 {
                            // A refused operation must not resume if H1 returns.
                            *api.context.lock().unwrap() = Some(original_context.clone());
                        }
                    }
                    Action::ViewedBatchSummary {
                        shortfall, total, ..
                    } => {
                        assert_eq!(
                            (shortfall.refused, shortfall.unconfirmed, *total),
                            (150, 0, 200)
                        );
                        summaries += 1;
                        drop(state.update(action));
                    }
                    _ => panic!("unexpected viewed operation receipt: {action:?}"),
                }
                assert_eq!(state.context.as_ref(), Some(&original_context));
                assert!(!state.viewed.is_cancelled());
            }
        }
        assert_eq!((completions, summaries), (4, 1));
        assert_eq!(
            api.context_calls.load(std::sync::atomic::Ordering::Relaxed),
            2
        );
        assert_eq!(
            api.batch_calls.load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let recorded = api.viewed.lock().unwrap();
        assert_eq!(recorded.len(), 50);
        assert!(
            state.files[..50]
                .iter()
                .zip(recorded.iter())
                .all(|(file, (path, value))| {
                    file.entry.path.display().as_ref() == path.as_str() && *value == viewed
                })
        );
        assert!(
            state.files[..50]
                .iter()
                .all(|file| { file.viewed == viewed && file.sync == ViewedSync::Settled })
        );
        assert!(
            state.files[50..]
                .iter()
                .all(|file| { file.viewed != viewed && file.sync == ViewedSync::Settled })
        );
        let notice = state.notice.as_deref().unwrap();
        assert!(
            notice.starts_with("150 of 200 files could not be marked. The diff revision changed."),
            "one summary, not a stack of batch notices: {notice}"
        );
        assert_eq!(notice.matches("could not be marked").count(), 1, "{notice}");
    }
}

#[test]
fn unchanged_revision_refreshes_branch_names_and_preserves_loaded_checks() {
    struct CompactRefresh {
        calls: std::sync::atomic::AtomicUsize,
        response: Vec<u8>,
    }
    impl crate::repository::ProcessExecutor for CompactRefresh {
        fn execute(
            &self,
            command: &crate::repository::CommandSpec,
            _: &CancellationToken,
        ) -> Result<crate::repository::ProcessOutput, crate::repository::ProcessFailure> {
            assert_eq!(command.program, Path::new("gh"), "must not run Git");
            assert_eq!(
                self.calls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                0,
                "unchanged review needs only its compact refresh"
            );
            let query = command
                .arguments
                .iter()
                .find_map(|arg| arg.to_str()?.strip_prefix("query="))
                .expect("compact GraphQL refresh");
            assert!(query.contains("baseRefName"));
            assert!(query.contains("headRefName"));
            // Read for what stands against merging, not into the metadata.
            assert!(query.contains("fragment Mergeable on PullRequest"));
            Ok(crate::repository::ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: self.response.clone(),
                stderr: vec![],
            })
        }
    }

    let mut previous = loaded(
        vec![entry("file.rs", ChangeKind::Modified)],
        vec![remote_file("file.rs", true)],
    );
    previous.pull_request.status_check_rollup =
        Some(vec![crate::github::PullRequestCheckRollup::StatusContext {
            context: "CI".into(),
            state: RemoteValue("PENDING".into()),
            target_url: None,
            created_at: None,
        }]);
    let mut target = target(1);
    target.repository =
        GitHubRepoKey::new("review-metadata-refresh-test.invalid", None, "o", "r").unwrap();
    previous.pull_request.url =
        Url::parse("https://review-metadata-refresh-test.invalid/o/r/pull/1").unwrap();
    target.pull_request = Arc::new(previous.pull_request.clone());
    let body = serde_json::json!({"data":{
        "viewer":{"login":"me"},
        "repository":{"pullRequest":{
            "id":"PR_1",
            "number":1,
            "title":"Retargeted review",
            "body":"Updated description",
            "state":"OPEN",
            "isDraft":false,
            "headRefName":"renamed-feature",
            "headRefOid":previous.context.head_oid,
            "baseRefName":"release",
            "baseRefOid":previous.context.base_oid,
            "updatedAt":"2026-10-28T00:00:00Z",
            "url":previous.pull_request.url,
            "viewerDidAuthor":false,
            "reviews":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}},
            "files":{"nodes":[{"path":"file.rs","viewerViewedState":"VIEWED"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}
        }}
    }});
    let executor = Arc::new(CompactRefresh {
        calls: Default::default(),
        response: format!("HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 4000\r\n\r\n{body}")
            .into_bytes(),
    });
    let api = crate::github::GitHubService::new("gh", executor.clone());
    let refreshed = load_review(
        &api,
        &RepositoryService::new("git", executor.clone()),
        &target,
        Some(&previous),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(executor.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert_eq!(refreshed.context, previous.context);
    assert_eq!(refreshed.range, previous.range);
    assert_eq!(refreshed.entries, previous.entries);
    assert_eq!(refreshed.pull_request.base_ref_name, "release");
    assert_eq!(refreshed.pull_request.head_ref_name, "renamed-feature");
    assert_eq!(refreshed.pull_request.title, "Retargeted review");
    // The compact query does not fetch checks; keep the last loaded snapshot.
    assert_eq!(
        refreshed.pull_request.status_check_rollup,
        previous.pull_request.status_check_rollup
    );

    let (mut state, _) = state();
    state.target = Some(target);
    state.adopt(&refreshed);
    let summary = &state.target.as_ref().unwrap().pull_request;
    assert_eq!(summary.base_ref_name, "release");
    assert_eq!(summary.head_ref_name, "renamed-feature");
}

#[test]
fn adopted_metadata_replaces_stale_header() {
    let (mut state, _) = state();
    let mut fresh = loaded(vec![], vec![]);
    fresh.pull_request.title = "Renamed on GitHub".into();
    fresh.pull_request.base_ref_name = "release".into();
    fresh.pull_request.review_decision = Some(RemoteValue("APPROVED".into()));
    open_with(&mut state, fresh.clone());
    assert_eq!(
        *state.target.as_ref().unwrap().pull_request,
        fresh.pull_request
    );
    assert!(metadata_matches_context(
        &fresh.pull_request,
        &fresh.context
    ));
    fresh.pull_request.head_ref_oid = "d".repeat(40);
    assert!(!metadata_matches_context(
        &fresh.pull_request,
        &fresh.context
    ));
}

#[test]
fn cached_review_is_read_only_and_survives_offline_refresh() {
    let (mut state, _) = state();
    drop(state.update(Action::Open(target(1))));
    let generation = state.generation;
    state.cache_loading = true;
    drop(state.update(Action::Cached {
        generation,
        result: Ok(Some(Arc::new(cache::fixture()))),
    }));
    assert_eq!(state.selected, Some(path("src/main.rs")));
    assert_eq!(state.load, LoadState::Ready);
    assert!(state.context.is_none());
    assert_eq!(state.files[0].sync, ViewedSync::Unverified);
    drop(state.update(Action::ToggleViewed(path("src/main.rs"))));
    assert!(state.files[0].viewed);
    drop(state.update(Action::Loaded {
        generation,
        load: state.load_generation,
        result: Err("Offline".into()),
    }));
    assert_eq!(state.load, LoadState::Ready);
    assert!(state.context.is_none());
    let mut fresh = loaded(
        vec![entry("src/main.rs", ChangeKind::Modified)],
        vec![remote_file("src/main.rs", false)],
    );
    fresh.context.viewer = "other-account".into();
    state.adopt(&fresh);
    assert!(!state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Settled);
    assert!(state.cached_viewer.is_none());
    assert_eq!(state.selected, Some(path("src/main.rs")));
    drop(state.update(Action::Cached {
        generation,
        result: Ok(Some(Arc::new(cache::fixture()))),
    }));
    assert!(
        !state.files[0].viewed,
        "late cache cannot replace fresh authority"
    );
}

#[test]
fn cached_old_head_restores_only_selection_and_stale_load_cannot_open_another_target() {
    let (mut state, _) = state();
    let mut newer = target(1);
    Arc::make_mut(&mut newer.pull_request).head_ref_oid = "d".repeat(40);
    drop(state.open(newer));
    state.adopt_cache(cache::fixture());
    assert!(state.files.is_empty());
    assert!(state.range.is_none());
    state.adopt(&loaded(
        vec![entry("src/main.rs", ChangeKind::Modified)],
        vec![remote_file("src/main.rs", false)],
    ));
    assert_eq!(state.selected, Some(path("src/main.rs")));
    let generation = state.generation;
    drop(state.open(target(2)));
    drop(state.update(Action::Cached {
        generation,
        result: Ok(Some(Arc::new(cache::fixture()))),
    }));
    assert!(state.files.is_empty());
    assert!(state.selected.is_none());
}

#[test]
fn cached_viewed_shortcut_does_not_advance_without_marking() {
    let (mut state, _) = state();
    drop(state.open(target(1)));
    let mut snapshot = cache::fixture();
    snapshot.files[0].viewed = false;
    snapshot.files.push(cache::File {
        entry: entry("z.rs", ChangeKind::Modified),
        viewed: false,
        unverified: false,
    });
    state.adopt_cache(snapshot);
    drop(state.update(Action::MarkViewedAndAdvance));
    assert_eq!(state.selected, Some(path("src/main.rs")));
    assert!(!state.files[0].viewed);
}

#[test]
fn multi_page_search_refresh_retains_loaded_depth_query_and_viewport() {
    use cosmic::iced::futures::StreamExt;
    let (mut state, api) = state();
    state.source = Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    });
    state.browser_query = "needle".into();
    state.list = ListState::Ready(vec![listed(500)]);
    state.search = Some(RepositorySearch {
        query: "needle".into(),
        rows: (1..=100).map(listed).collect(),
        cursor: Some("page-3".into()),
    });
    state.list_request.last_refresh = Some(Instant::now());
    state.search_request.last_refresh = Some(Instant::now() - Duration::from_secs(31));
    state.browser_viewport.scroll_to(800.0);
    api.search_pages.lock().unwrap().extend([
        PullRequestPage {
            pull_requests: (2..=51).map(pull_request).collect(),
            next_cursor: Some("page-2".into()),
        },
        PullRequestPage {
            pull_requests: (52..=101).map(pull_request).collect(),
            next_cursor: Some("page-3".into()),
        },
    ]);
    let task = state.update(Action::RefreshIfDue(Instant::now()));
    let reply = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut stream = iced::runtime::task::into_stream(task).unwrap();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action @ Action::ListLoaded { .. }) = action {
                    return action;
                }
            }
            panic!("list request produced no result");
        });
    drop(state.update(reply));
    assert_eq!(
        *api.searches.lock().unwrap(),
        vec![
            ("needle".into(), None),
            ("needle".into(), Some("page-2".into()))
        ]
    );
    let search = state.search.as_ref().expect("loaded search");
    assert_eq!(search.rows.len(), 100);
    assert!(state.listed_target(1).is_none());
    assert!(state.listed_target(101).is_some());
    assert!(
        matches!(&state.list, ListState::Ready(rows) if rows.len() == 1 && rows[0].pull_request().number == 500),
        "a search refresh leaves the open list alone"
    );
    assert_eq!(state.browser_query, "needle");
    assert_eq!(state.browser_viewport.offset(), 800.0);
}

#[test]
fn visible_browser_refreshes_on_cadence_and_drops_closed_rows() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1)],
            next_cursor: None,
        }),
    }));
    let before = state.browser_generation;
    drop(state.update(Action::RefreshIfDue(Instant::now())));
    assert_eq!(state.browser_generation, before);
    let due = state.list_request.last_refresh.unwrap() + Duration::from_secs(31);
    drop(state.update(Action::RefreshIfDue(due)));
    assert!(state.list_request.loading);
    assert!(state.listed_target(1).is_some());
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(2)],
            next_cursor: None,
        }),
    }));
    assert!(state.listed_target(1).is_none());
    assert!(state.listed_target(2).is_some());
}

#[test]
fn selected_review_refresh_obeys_shared_server_and_transient_backoff() {
    for (host, error, manual_allowed) in [
        (
            "review-server-limit.invalid",
            crate::github::GitHubError::RateLimited {
                limit: crate::github::polling::RateLimit::secondary(
                    crate::github::polling::now() + 120,
                ),
            },
            false,
        ),
        (
            "review-transient-backoff.invalid",
            crate::github::GitHubError::Inspection("offline".into()),
            true,
        ),
    ] {
        let (mut state, _) = state();
        let mut selected = target(1);
        selected.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
        state.target = Some(selected);
        state.load = LoadState::Ready;
        state.last_refresh = Some(Instant::now() - Duration::from_secs(31));
        let before = state.load_generation;
        crate::github::polling::failed(host, &error);

        drop(state.update(Action::RefreshIfDue(Instant::now())));
        assert_eq!(state.load_generation, before, "{host}");
        assert!(!state.refreshing, "{host}");
        assert_eq!(state.load, LoadState::Ready);

        drop(state.update(Action::Refresh));
        assert_eq!(
            state.load_generation,
            before + u64::from(manual_allowed),
            "{host}"
        );
        assert_eq!(state.refreshing, manual_allowed, "{host}");
        assert_eq!(state.load, LoadState::Ready);
        assert!(state.target.is_some());
        if !manual_allowed {
            assert!(state.notice.as_deref().unwrap().contains("Retrying at"));
        }

        // A UI completion has no credential authority. Only the service
        // that completed the request may clear its captured host budget;
        // a late callback must not alter another account's current budget.
        finish_load(&mut state, loaded(vec![], vec![]));
        assert!(!crate::github::polling::ready(host, false));
        assert!(!state.refreshing);
    }
}

/// Coming back to the window reads a review that went stale meanwhile
/// at once, through the same pacing as the cadence, instead of leaving
/// it to the next tick or a button. A fresh one, or a host GitHub has
/// paused, is left alone.
#[test]
fn returning_to_a_stale_review_reads_it_through_the_shared_pacing() {
    let host = "review-focus-return.invalid";
    let (mut state, _) = state();
    let mut selected = target(1);
    selected.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    state.target = Some(selected);
    state.load = LoadState::Ready;
    state.force_conversation = false;

    state.last_refresh = Some(Instant::now() - Duration::from_secs(10));
    let before = state.load_generation;
    drop(state.update(Action::BrowserFocused));
    assert_eq!(state.load_generation, before, "a fresh review is not read");
    assert!(!state.refreshing);

    state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
    drop(state.update(Action::BrowserFocused));
    assert_eq!(state.load_generation, before + 1, "a stale one is");
    assert!(state.refreshing);
    assert!(
        !state.force_conversation,
        "the read is the cadence's, not a manual one"
    );
    drop(state.update(Action::BrowserFocused));
    assert_eq!(state.load_generation, before + 1, "one read at a time");
    finish_load(&mut state, loaded(vec![], vec![]));

    state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
    crate::github::polling::failed(
        host,
        &crate::github::GitHubError::Inspection("offline".into()),
    );
    drop(state.update(Action::BrowserFocused));
    assert_eq!(
        state.load_generation,
        before + 1,
        "a host in backoff waits for its pacing"
    );
    assert!(!state.refreshing);
}

/// A failure outranks a review the row waits for, wherever each stands.
#[test]
fn a_browser_row_colors_only_its_most_pressing_fact() {
    let fact = |label: &'static str, tone| (Cow::Borrowed(label), tone);
    let facts = [
        fact("#48", None),
        fact("Changes requested", Some(FactTone::Waits)),
        fact("Checks failing", Some(FactTone::Failed)),
    ];
    assert_eq!(colored_fact(&facts), Some(2));
    assert_eq!(colored_fact(&facts[..2]), Some(1));
    assert_eq!(colored_fact(&facts[..1]), None);
}

/// The review and the browser keep themselves current, so neither has a
/// control for reading them again; a list that fails offers Try again.
#[test]
fn neither_the_review_nor_the_browser_offers_a_refresh() {
    use crate::ui_controls::accessibility_probe::control_bounds;
    fn names(element: Element<'_, Action>) -> Vec<String> {
        control_bounds(element, 900.0)
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1)],
            next_cursor: None,
        }),
    }));
    let browser = names(state.browser(false));
    assert!(
        !browser.iter().any(|name| name.contains("efresh")),
        "{browser:?}"
    );
    assert!(
        !browser.iter().any(|name| name == "Try again"),
        "{browser:?}"
    );

    // A later read fails: the rows stay, with the reason and Try again.
    drop(state.update(Action::LoadList));
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Err("GitHub is unreachable.".into()),
    }));
    assert!(state.listed_target(1).is_some());
    assert!(
        browser_texts(&state).iter().any(|text| {
            text.contains("Showing pull requests last read")
                && text.contains("GitHub is unreachable.")
        }),
        "{:?}",
        browser_texts(&state)
    );
    let browser = names(state.browser(false));
    assert!(
        browser.iter().any(|name| name == "Try again"),
        "{browser:?}"
    );

    state.target = Some(target(1));
    state.load = LoadState::Ready;
    let header = names(state.header(false, false));
    assert!(
        header.iter().any(|name| name == "Open on GitHub"),
        "{header:?}"
    );
    assert!(
        !header.iter().any(|name| name.contains("efresh")),
        "{header:?}"
    );
}

/// What pressing the control named `name` in `element`, laid out 900
/// wide, asks for; nothing when there is no such control or it is off.
pub(super) fn press_named<'a>(
    element: impl Fn() -> Element<'a, Action>,
    name: &str,
) -> Option<Vec<Action>> {
    use crate::ui_controls::accessibility_probe::{control_bounds, headless_renderer};
    use cosmic::iced::advanced::{clipboard, mouse};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Size};
    let (_, bounds) = control_bounds(element(), 900.0)
        .into_iter()
        .find(|(control, _)| control == name)?;
    let at = bounds.center();
    let mut renderer = headless_renderer();
    let mut ui = UserInterface::build(
        element(),
        Size::new(900.0, 2000.0),
        Cache::default(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[
            Event::Mouse(mouse::Event::CursorMoved { position: at }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ],
        mouse::Cursor::Available(at),
        &mut renderer,
        &mut clipboard::Null,
        &mut messages,
    );
    Some(messages)
}

/// A file that isn't opened over another says what that one still needs, for
/// as long as it does.
#[test]
fn a_file_kept_open_says_what_it_waits_for() {
    use crate::repository_widget::RepositoryRuntime;

    let card = crate::model::CardId::new();
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    drop(state.take_effects());
    let (mut runtime, saved) = RepositoryRuntime::post_persist_failure_fixture(card);
    let _ = state.apply_action(card, Action::SelectFile(path("a.rs")), &mut runtime);
    assert_eq!(state.notice.as_deref(), Some(EDITS_SAVING));
    drop(runtime.update(saved));
    drop(state.changes_read(card, &runtime));
    assert_eq!(state.notice.as_deref(), Some(SAVE_UNCONFIRMED));

    drop(state.changes_read(card, &RepositoryRuntime::dirty_fixture(card)));
    assert_eq!(state.notice.as_deref(), Some(UNSAVED_EDITS));
    let (saved, _) = RepositoryRuntime::open_fixture(card, "notes.txt", "saved\n");
    drop(state.changes_read(card, &saved));
    assert_eq!(state.notice, None);

    state.notice = Some("Comment posted to GitHub.".into());
    drop(state.changes_read(card, &saved));
    assert!(state.notice.is_some(), "it is about something else");
}

/// Every read that fails says why and offers Try again that repeats
/// that read, except while GitHub's pacing holds reads, which resume on
/// their own; a review read again successfully drops the failure.
#[test]
fn each_read_failure_offers_try_again_for_that_read() {
    let browser_source = |host: &str| ReviewSource {
        repository: GitHubRepoKey::new(host, None, "o", "r").unwrap(),
        worktree: "/repo".into(),
    };

    // Opening by number retries the open, not the list.
    let (mut state, _) = state();
    drop(state.set_source(Some(browser_source("open-number-retry.invalid"))));
    crate::pull_request_review::test_support::ready_due_browser(&mut state);
    drop(state.update(Action::OpenNumber(7)));
    drop(state.update(Action::TargetLoaded {
        generation: state.generation,
        number: 7,
        result: Err("Not found.".into()),
    }));
    assert!(state.list_request.error.is_none());
    assert!(
        browser_texts(&state)
            .iter()
            .any(|text| text == "Couldn’t open #7. Not found.")
    );
    let pressed = press_named(|| state.browser(false), "Try again").unwrap();
    assert!(
        matches!(
            pressed.as_slice(),
            [Action::BrowserFenced { action, .. }] if matches!(**action, Action::OpenNumber(7))
        ),
        "{pressed:?}"
    );
    // It belongs to the number asked for, not to the next search.
    drop(state.update(Action::BrowserQuery("login".into())));
    assert!(state.open_error.is_none());

    // Try again repeats only the read that failed.
    state.search_request.cancel();
    state.search_request.error = Some("Search failed.".into());
    let (listed, searched) = (
        state.list_request.generation,
        state.search_request.generation,
    );
    drop(state.update(Action::RetryBrowser));
    assert_eq!(state.list_request.generation, listed, "the list stood");
    assert_ne!(state.search_request.generation, searched, "the search ran");

    // Paused by GitHub's limit, the reason shows without Try again.
    let source = browser_source("browser-paused-retry.invalid");
    let (mut state, _) = self::state();
    drop(state.set_source(Some(source.clone())));
    crate::pull_request_review::test_support::ready_due_browser(&mut state);
    crate::github::polling::failed(
        &source.repository.authority(),
        &crate::github::GitHubError::RateLimited {
            limit: crate::github::polling::RateLimit::secondary(
                crate::github::polling::now() + 120,
            ),
        },
    );
    drop(state.update(Action::LoadList));
    assert!(state.list_request.error.is_some());
    assert!(press_named(|| state.browser(false), "Try again").is_none());
    let (mut unopened, _) = self::state();
    drop(unopened.set_source(Some(source)));
    assert!(matches!(unopened.list, ListState::Failed(_)));
    assert!(press_named(|| unopened.browser(false), "Try again").is_none());

    // A loaded review whose next read fails keeps what it showed and
    // offers Try again, until a read succeeds.
    let (mut state, _) = self::state();
    let mut selected = target(1);
    selected.repository = GitHubRepoKey::new("review-read-retry.invalid", None, "o", "r").unwrap();
    state.target = Some(selected);
    state.load = LoadState::Ready;
    state.force_conversation = false;
    state.last_refresh = Some(Instant::now() - REVIEW_REFRESH_INTERVAL);
    drop(state.update(Action::RefreshIfDue(Instant::now())));
    assert!(state.refreshing);
    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("GitHub is unreachable.".into()),
    }));
    assert_eq!(state.load, LoadState::Ready);
    let texts = element_texts(state.notice(false));
    assert!(
        texts
            .iter()
            .any(|text| text.contains("GitHub is unreachable.")),
        "{texts:?}"
    );
    let pressed = press_named(|| state.notice(false), "Try again").unwrap();
    assert!(
        matches!(pressed.as_slice(), [Action::Refresh]),
        "{pressed:?}"
    );
    // A rate limit holds the retry too, so it isn't offered meanwhile.
    // The limit is scoped to this check, so the read below still runs.
    let host = state.target.as_ref().unwrap().repository.authority();
    crate::github::polling::with_scope("review-read-retry-limited", || {
        crate::github::polling::failed(
            &host,
            &crate::github::GitHubError::RateLimited {
                limit: crate::github::polling::RateLimit::secondary(
                    crate::github::polling::now() + 120,
                ),
            },
        );
        assert!(press_named(|| state.notice(false), "Try again").is_none());
    });
    let load = state.load_generation;
    drop(state.update(Action::Refresh));
    assert_eq!(
        state.load_generation,
        load + 1,
        "Try again reads the review"
    );
    finish_load(&mut state, loaded(Vec::new(), Vec::new()));
    assert!(state.read_error.is_none());
    assert!(element_texts(state.notice(false)).is_empty());
}

#[test]
fn blocked_repository_search_keeps_rows_and_reports_its_pending_query() {
    let (mut state, _) = state();
    let repository = GitHubRepoKey::new("browser-server-limit.invalid", None, "o", "r").unwrap();
    state.source = Some(ReviewSource {
        repository: repository.clone(),
        worktree: "/repo".into(),
    });
    state.list = ListState::Ready(vec![listed(1)]);
    let before = state.browser_generation;
    crate::github::polling::failed(
        &repository.authority(),
        &crate::github::GitHubError::RateLimited {
            limit: crate::github::polling::RateLimit::secondary(
                crate::github::polling::now() + 120,
            ),
        },
    );

    drop(state.update(Action::BrowserQuery("needle".into())));
    drop(state.update(Action::BrowserSearch("needle".into())));
    assert_eq!(state.browser_generation, before);
    assert!(!state.search_request.loading);
    assert!(
        matches!(&state.list, ListState::Ready(rows) if rows.len() == 1 && rows[0].pull_request().number == 1)
    );
    assert!(state.search.is_none());
    assert_eq!(
        state.browser_query_status(),
        " · repository search unavailable"
    );
    assert!(
        state
            .search_request
            .error
            .as_deref()
            .unwrap()
            .contains("Retrying at")
    );
    assert!(
        state.list_request.error.is_none(),
        "the open list was not asked for anything"
    );

    // The same budget must give an unopened browser a truthful error,
    // rather than a spinner for a request it did not start.
    let (mut unopened, _) = self::state();
    drop(unopened.set_source(state.source.clone()));
    assert!(!unopened.list_request.loading);
    assert!(
        matches!(&unopened.list, ListState::Failed(message) if message.contains("Retrying at"))
    );
}

#[test]
fn repository_search_ignores_obsolete_query_and_old_page() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let open = state.list_request.generation;
    drop(state.update(Action::BrowserQuery("old query".into())));
    drop(state.update(Action::BrowserSearch("old query".into())));
    let old_search = state.search_request.generation;
    assert!(
        state.list_request.answers(open),
        "a search never interrupts the open list's first load"
    );
    drop(state.update(Action::BrowserQuery("needle".into())));
    assert!(
        !state.search_request.loading,
        "a changed query cancels the old search"
    );
    drop(state.update(Action::BrowserSearch("old query".into())));
    assert!(
        !state.search_request.loading,
        "an obsolete debounce starts nothing"
    );
    drop(state.update(Action::ListLoaded {
        generation: old_search,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1)],
            next_cursor: None,
        }),
    }));
    assert!(state.listed_target(1).is_none());
    assert!(state.search.is_none());
    drop(state.update(Action::BrowserSearch("needle".into())));
    assert!(state.search_request.loading);
    drop(state.update(Action::ListLoaded {
        generation: state.search_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(2)],
            next_cursor: None,
        }),
    }));
    assert_eq!(state.search.as_ref().unwrap().query, "needle");
    assert!(state.listed_target(2).is_some());
    assert_eq!(state.list, ListState::Loading, "the open list is still due");
    drop(state.update(Action::ListLoaded {
        generation: open,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(3)],
            next_cursor: None,
        }),
    }));
    assert!(state.listed_target(3).is_some());
}

#[test]
fn a_failed_search_typed_during_the_first_load_leaves_the_list_loading_truthfully() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let open = state.list_request.generation;
    drop(state.update(Action::BrowserQuery("needle".into())));
    drop(state.update(Action::BrowserSearch("needle".into())));
    drop(state.update(Action::ListLoaded {
        generation: state.search_request.generation,
        reader: None,
        result: Err("offline".into()),
    }));
    assert!(
        state.list_request.answers(open),
        "the open list is still in flight"
    );
    assert!(state.list_request.error.is_none());
    assert_eq!(
        state.browser_query_status(),
        " · repository search unavailable"
    );
    drop(state.update(Action::ListLoaded {
        generation: open,
        reader: None,
        result: Err("offline".into()),
    }));
    assert_eq!(state.list, ListState::Failed("offline".into()));
    // A new query forgets the old search's error.
    drop(state.update(Action::BrowserQuery("other".into())));
    assert!(state.search_request.error.is_none());
    assert_eq!(state.browser_query_status(), " · searching repository…");
}

#[test]
fn cadence_refreshes_open_list_behind_an_active_search() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let titled = |number, title: &str| {
        let mut pull_request = pull_request(number);
        pull_request.title = title.into();
        pull_request
    };
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![titled(2, "Flux sensor"), titled(1, "Flux capacitor")],
            next_cursor: None,
        }),
    }));
    drop(state.update(Action::BrowserQuery("flux".into())));
    drop(state.update(Action::BrowserSearch("flux".into())));
    drop(state.update(Action::ListLoaded {
        generation: state.search_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![titled(2, "Flux sensor"), titled(1, "Flux capacitor")],
            next_cursor: None,
        }),
    }));
    let due = Instant::now() + Duration::from_secs(31);
    drop(state.update(Action::RefreshIfDue(due)));
    assert!(state.list_request.loading, "the open list refreshes too");
    assert!(state.search_request.loading);
    // #1 closed: neither list may keep showing it.
    let still_open = || PullRequestPage {
        pull_requests: vec![titled(2, "Flux sensor")],
        next_cursor: None,
    };
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(still_open()),
    }));
    drop(state.update(Action::ListLoaded {
        generation: state.search_request.generation,
        reader: None,
        result: Ok(still_open()),
    }));
    let visible: Vec<_> = state
        .browser_matches()
        .iter()
        .map(|row| row.pull_request().number)
        .collect();
    assert_eq!(visible, vec![2]);
}

/// The text the pull request browser shows, as rendered.
fn browser_texts(state: &State) -> Vec<String> {
    element_texts(state.browser(false))
}

pub(super) fn element_texts(element: Element<'_, Action>) -> Vec<String> {
    texts_within(element, 900.0)
        .into_iter()
        .map(|(text, _)| text)
        .collect()
}

/// The texts of `element` in a `width` wide pane, and how wide each is.
fn texts_within(mut element: Element<'_, Action>, width: f32) -> Vec<(String, f32)> {
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Operation, Tree},
    };
    #[derive(Default)]
    struct Texts(Vec<(String, f32)>);
    impl Operation for Texts {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: iced::Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds.width));
        }
    }
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 900.0)),
    );
    let mut texts = Texts::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
    texts.0
}

/// Sixty comments, as many as are read of a conversation, each by another
/// person and no two beside each other of one height.
pub(super) fn uneven_comments() -> Vec<crate::github::ActivityEntry> {
    (0..60)
        .map(|index| crate::github::ActivityEntry {
            by: Some(format!("Person {index}")),
            at: format!("2026-10-14T10:{index:02}:00Z"),
            what: crate::github::Happened::Commented {
                id: format!("IC_{index}"),
                body: format!("{}\n\n", "More of it. ".repeat(20)).repeat(1 + index * 7 % 12),
                url: format!("https://github.com/o/r/pull/1#issuecomment-{index}"),
                hidden: false,
            },
        })
        .collect()
}

/// Asserts that every one of [`uneven_comments`] is on the page `view` shows at
/// a width, and stays where it is on it, while `scroll` goes to the last ones
/// and back up and while it is made narrower and wide again.
pub(super) fn assert_comments_hold_their_place<'a>(
    view: impl Fn(f32) -> Element<'a, Action>,
    scroll: &widget::Id,
) {
    use cosmic::iced::advanced::{
        clipboard, mouse, renderer,
        widget::{Operation, operation},
    };
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Rectangle, Size, window};

    /// How far down the page each comment is, and how far it is scrolled.
    #[derive(Default)]
    struct Places(Vec<(String, f32)>, f32);
    impl Operation for Places {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: Rectangle, text: &str) {
            if text.starts_with("Person ") {
                self.0.push((text.to_owned(), bounds.y));
            }
        }
        fn scrollable(
            &mut self,
            _: Option<&widget::Id>,
            _: Rectangle,
            _: Rectangle,
            translation: cosmic::iced::Vector,
            _: &mut dyn operation::Scrollable,
        ) {
            self.1 = self.1.max(translation.y);
        }
    }

    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let theme = cosmic::Theme::dark();
    let mut cache = Some(Cache::default());
    let mut places_at = |offset: f32, width: f32| {
        let size = Size::new(width, 600.0);
        let mut ui = UserInterface::build(view(width), size, cache.take().unwrap(), &mut renderer);
        ui.operate(
            &renderer,
            &mut operation::scrollable::scroll_to::<()>(
                scroll.clone(),
                operation::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(offset),
                },
            ),
        );
        // What is drawn can ask for another layout, as the window does.
        for _ in 0..3 {
            let _ = ui.update(
                &[Event::Window(
                    window::Event::RedrawRequested(Instant::now()),
                )],
                mouse::Cursor::Unavailable,
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            ui.draw(
                &mut renderer,
                &theme,
                &renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
        }
        let mut places = Places::default();
        ui.operate(&renderer, &mut places);
        cache = Some(ui.into_cache());
        (places.0, places.1)
    };
    let (first, _) = places_at(0.0, 900.0);
    assert_eq!(first.len(), 60, "every comment is on the page: {first:?}");
    let end = first.last().unwrap().1;
    for up in 0..=10 {
        let offset = ((end - 600.0) * (1.0 - up as f32 / 10.0)).round();
        assert_eq!(places_at(offset, 900.0), (first.clone(), offset));
    }
    let (narrow, _) = places_at(end / 2.0, 500.0);
    assert!(
        narrow.last().unwrap().1 > end,
        "its text takes more lines when narrow: {narrow:?}"
    );
    assert_eq!(places_at(end / 2.0, 900.0).0, first, "wide again");
}

/// The review is refused once both the header and the speculative fetch
/// have been sent. Neither answers until the window hangs up.
#[test]
fn a_refused_device_review_gives_up_the_header_and_fetch() {
    use crate::repository::{
        RemoteRecord, RepositoryReply, RepositoryRequest, ReviewAnswer, ReviewFailure,
        ReviewOperation,
    };
    use std::sync::{Mutex, mpsc};

    let host = "refused-device-review.invalid";
    let mut target = target(1);
    target.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    Arc::make_mut(&mut target.pull_request).base_ref_oid = Some("b".repeat(40));
    let (sent, waiting) = mpsc::channel();
    let waiting = Mutex::new(waiting);
    let device = cagents_source_control::DeviceReview::with_transport(
        target.worktree.clone(),
        Some("refused-review".into()),
        Arc::new(move |request, cancel| {
            let RepositoryRequest::Review { operation, .. } = request else {
                panic!("expected a review request");
            };
            let wait = Duration::from_secs(10);
            match operation {
                ReviewOperation::Remotes => {
                    Ok(RepositoryReply::Review(Ok(ReviewAnswer::Remotes(vec![
                        RemoteRecord {
                            name: "origin".into(),
                            fetch_url: Some(format!("https://{host}/o/r.git")),
                            push_url: None,
                            gh_resolved: None,
                        },
                    ]))))
                }
                ReviewOperation::PullRequest(_) | ReviewOperation::FetchRange(_) => {
                    let cancel = cancel.expect("the window can hang up a read");
                    let (wake, woken) = mpsc::sync_channel(1);
                    let _guard = cancel.register_signal(wake);
                    sent.send(()).unwrap();
                    woken.recv_timeout(wait).expect("the read was abandoned");
                    Err("connection closed".into())
                }
                ReviewOperation::Refresh(_) => {
                    let waiting = waiting.lock().unwrap();
                    waiting.recv_timeout(wait).unwrap();
                    waiting.recv_timeout(wait).unwrap();
                    Ok(RepositoryReply::Review(Err(ReviewFailure::Refused(
                        "Could not resolve to a PullRequest".into(),
                    ))))
                }
                other => panic!("{other:?}"),
            }
        }),
    );

    let cancellation = CancellationToken::new();
    let result = load_review(&device, &device, &target, None, &cancellation);
    assert_eq!(result.err().as_deref(), Some(PULL_REQUEST_MISSING));
    assert!(!cancellation.is_cancelled());
    assert!(device.polling_ready(host, false));
}

/// A device too old to answer a review tells the pane so, in those
/// words, rather than as a gh that isn't installed.
#[test]
fn an_older_device_tells_the_pane_to_update_it() {
    use cosmic::iced::futures::StreamExt;

    // How a daemon from before reviews answers one of its requests.
    let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("studio".into()),
        Arc::new(|_, _| {
            Err(format!(
                "{}: unknown variant `Review`",
                cagents_source_control::UNREADABLE_REQUEST
            ))
        }),
    ));
    let host = "review-older-device-test.invalid";
    let mut state = State::with_git(device.clone(), device);
    let mut target = target(1);
    target.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let mut stream = iced::runtime::task::into_stream(state.open(target)).unwrap();
    // Read the pane only once the review has failed: its renderer
    // starts a runtime of its own.
    let actions = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut actions = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    actions.push(action);
                }
            }
            actions
        });
    for action in actions {
        drop(state.update_inner(action));
    }
    let update = "studio has an older cagents. Update studio to review pull requests here.";
    assert_eq!(state.load, LoadState::Failed(update.to_owned()));
    let texts = element_texts(state.notice(false));
    assert!(
        texts.contains(&format!("Couldn’t load this pull request. {update}")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .all(|text| !text.contains("GitHub CLI") && !text.contains("gh:")),
        "{texts:?}"
    );
}

/// Pull requests in project, on a device too old to list them, says to
/// update the device rather than that gh failed.
#[test]
fn an_older_device_tells_the_list_to_update_it() {
    use cosmic::iced::futures::StreamExt;

    let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("studio".into()),
        Arc::new(|_, _| {
            Err(format!(
                "{}: unknown variant `Review`",
                cagents_source_control::UNREADABLE_REQUEST
            ))
        }),
    ));
    let mut state = State::with_git(device.clone(), device);
    let task = state.set_source(Some(ReviewSource {
        repository: GitHubRepoKey::new("review-older-list-test.invalid", None, "o", "r").unwrap(),
        worktree: "/srv/demo".into(),
    }));
    let mut stream = iced::runtime::task::into_stream(task).unwrap();
    let actions = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut actions = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    actions.push(action);
                }
            }
            actions
        });
    for action in actions {
        drop(state.update_inner(action));
    }
    let update = "studio has an older cagents. Update studio to review pull requests here.";
    let texts = browser_texts(&state);
    assert!(
        texts.contains(&format!("Couldn’t list pull requests. {update}")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .all(|text| !text.contains("GitHub CLI") && !text.contains("gh:")),
        "{texts:?}"
    );
}

/// Runs `task` to its end and hands the pane what it answered.
pub(super) fn settle(state: &mut State, task: ActionTask) {
    use cosmic::iced::futures::StreamExt;

    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return;
    };
    let actions = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut actions = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Output(action) = action {
                    actions.push(action);
                }
            }
            actions
        });
    for action in actions {
        drop(state.update_inner(action));
    }
}

/// A rate limit a device's gh meets pauses that device window's pull
/// requests until it resets: polling and Try again stop asking the
/// device and show when it resets, while this computer's budget for the
/// host stays open.
#[test]
fn a_devices_rate_limit_pauses_its_pull_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let host = "review-device-rate-limit-test.invalid";
    let reset = crate::github::polling::now() + 600;
    let asked = Arc::new(AtomicUsize::new(0));
    let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("rate-limited-pane-studio".into()),
        Arc::new({
            let asked = asked.clone();
            move |_, _| {
                asked.fetch_add(1, Ordering::SeqCst);
                Ok(crate::repository::RepositoryReply::Review(Err(
                    crate::repository::ReviewFailure::RateLimited(
                        crate::github::polling::RateLimit::primary("graphql", reset),
                    ),
                )))
            }
        }),
    ));
    let mut state = State::with_git(device.clone(), device);
    let task = state.set_source(Some(ReviewSource {
        repository: GitHubRepoKey::new(host, None, "o", "r").unwrap(),
        worktree: "/srv/demo".into(),
    }));
    settle(&mut state, task);
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    let limit = crate::github::polling::RateLimit::primary("graphql", reset).to_string();

    let task = state.update(Action::RefreshIfDue(
        Instant::now() + Duration::from_secs(600),
    ));
    settle(&mut state, task);
    let task = state.update(Action::LoadList);
    settle(&mut state, task);
    assert_eq!(
        asked.load(Ordering::SeqCst),
        1,
        "the device isn't asked again"
    );
    assert!(state.list_request.error.is_none());
    let texts = browser_texts(&state);
    assert_eq!(
        texts.iter().filter(|text| text.contains(&limit)).count(),
        1,
        "{texts:?}"
    );
    assert!(crate::github::polling::ready(host, false));
}

#[test]
fn a_devices_rate_limit_replaces_the_selected_review_load_error_on_retry() {
    use crate::repository::{RepositoryReply, RepositoryRequest, ReviewFailure, ReviewOperation};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let reset = crate::github::polling::now() + 600;
    let limit = crate::github::polling::RateLimit::primary("graphql", reset);
    let load_error = "The device checkout is unavailable";
    let asked = Arc::new(AtomicUsize::new(0));
    let device = Arc::new(cagents_source_control::DeviceReview::with_transport(
        "/repo".into(),
        Some("rate-limited-selected-review".into()),
        Arc::new({
            let asked = asked.clone();
            let limit = limit.clone();
            move |request, _| {
                let RepositoryRequest::Review { operation, .. } = request else {
                    panic!("expected a review request");
                };
                if matches!(
                    operation,
                    ReviewOperation::Refresh(_) | ReviewOperation::Context(_)
                ) {
                    asked.fetch_add(1, Ordering::SeqCst);
                }
                let failure = match operation {
                    ReviewOperation::Refresh(_) => ReviewFailure::Failed(load_error.into()),
                    ReviewOperation::Context(_) => ReviewFailure::RateLimited(limit.clone()),
                    // What a review that opens asks for beside it.
                    _ => ReviewFailure::Failed("not this one".into()),
                };
                Ok(RepositoryReply::Review(Err(failure)))
            }
        }),
    ));
    let mut target = target(1);
    target.repository =
        GitHubRepoKey::new("selected-review-cooldown.invalid", None, "o", "r").unwrap();
    let key = PullRequestKey::new(target.repository.clone(), 2).unwrap();
    let mut state = State::with_git(device.clone(), device.clone());
    let task = state.open(target);
    settle(&mut state, task);
    assert_eq!(state.load, LoadState::Failed(load_error.into()));

    assert!(matches!(
        device.review_context(&key, &CancellationToken::new()),
        Err(crate::github::GitHubError::RateLimited { .. })
    ));
    let task = state.update(Action::Refresh);
    settle(&mut state, task);
    let texts = element_texts(state.notice(false));
    assert!(
        texts.contains(&format!("Couldn’t load this pull request. {limit}")),
        "{texts:?}"
    );
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

/// A pane whose repository nothing watches for review requests, as in a
/// device window, doesn't say it is checking for them.
#[test]
fn an_untracked_pane_does_not_wait_for_review_requests() {
    let (mut state, _) = state();
    state.source = Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    });
    let checking = "Checking review requests…".to_owned();
    // Another list doesn't wait for them, and isn't moved by saying so.
    assert!(!browser_texts(&state).contains(&checking));
    state.browser_filter = BrowserFilter::NeedsReview;
    let texts = browser_texts(&state);
    assert!(texts.contains(&checking), "{texts:?}");
    state.set_review_requests_tracked(false);
    let texts = browser_texts(&state);
    assert!(!texts.contains(&checking), "{texts:?}");
    state.set_review_requests_tracked(true);
    let texts = browser_texts(&state);
    assert!(texts.contains(&checking), "{texts:?}");
}

#[test]
fn request_only_rows_count_toward_the_matching_caption() {
    use crate::github::review_requests::{
        Current, Entry,
        scan::{History, Requested},
    };

    let (mut state, _) = state();
    let key = target(1).repository;
    state.source = Some(ReviewSource {
        repository: key.clone(),
        worktree: "/repo".into(),
    });
    state.list = ListState::Ready(vec![listed(1)]);
    let requested = [(3, History::ReRequested), (2, History::First)]
        .into_iter()
        .map(|(number, history)| {
            let current = Current {
                id: format!("request-{number}"),
                as_code_owner: false,
                requested_reviewer: None,
            };
            (
                number,
                Requested {
                    entry: Entry {
                        number,
                        title: format!("Requested change {number}"),
                        url: format!("https://github.com/o/r/pull/{number}")
                            .parse()
                            .unwrap(),
                        author: Some(crate::github::GitHubActor {
                            login: format!("writer-{number}"),
                            name: None,
                            is_bot: false,
                        }),
                        is_draft: number == 3,
                        viewer_latest_review_request: Some(current.clone()),
                    },
                    current,
                    history,
                },
            )
        })
        .collect();
    state.sync_review_requests([(
        &key,
        &Arc::new(request_ui::Snapshot {
            viewer: None,
            requested,
            error: None,
            confirmed_at_unix_ms: Some(browser_unix_ms()),
        }),
    )]);

    state.browser_filter = BrowserFilter::NeedsReview;
    assert!(state.browser_matches().is_empty());
    assert_eq!(state.request_only_rows().len(), 2);
    // The caption the reader sees counts the two request rows it shows.
    assert!(
        browser_texts(&state)
            .iter()
            .any(|text| text.starts_with("2 matching · 1 loaded")),
        "{:?}",
        browser_texts(&state)
    );
    assert_eq!(
        state
            .request_only_rows()
            .iter()
            .map(|request| request.entry.number)
            .collect::<Vec<_>>(),
        vec![3, 2],
        "newest first, as the rest of the list"
    );
    let texts = browser_texts(&state);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("#3 · writer-3 · Draft · Review re-requested")),
        "{texts:?}"
    );
    let rows = state.request_only_rows();
    let row = request_row(&rows[0].entry, None, false, false);
    assert_eq!(
        crate::ui_controls::accessibility_probe::control_bounds(row, 320.0)[0].0,
        "Review pull request #3 Requested change 3, draft"
    );

    state.browser_filter = BrowserFilter::ReRequested;
    assert_eq!(state.request_only_rows().len(), 1);
    assert_eq!(state.request_only_rows()[0].entry.number, 3);
    state.browser_query = "no matching request".into();
    assert_eq!(state.request_only_rows().len(), 0);

    state.browser_filter = BrowserFilter::NeedsReview;
    assert_eq!(state.request_only_rows().len(), 0);
    state.browser_query = "  REQUESTED CHANGE 2  ".into();
    assert_eq!(state.request_only_rows().len(), 1);
    assert_eq!(state.request_only_rows()[0].entry.number, 2);
    state.browser_query = " #3 ".into();
    assert_eq!(state.request_only_rows().len(), 1);
    assert_eq!(state.request_only_rows()[0].entry.number, 3);

    state.browser_query = "@Writer-2".into();
    assert_eq!(state.request_only_rows().len(), 1);
    assert_eq!(state.request_only_rows()[0].entry.number, 2);

    state.browser_query.clear();
    state.list = ListState::Ready(vec![listed(1), listed(2)]);
    assert_eq!(state.request_only_rows().len(), 1);
    assert_eq!(state.request_only_rows()[0].entry.number, 3);
    assert_eq!(state.browser_matches().len(), 1);

    state.browser_filter = BrowserFilter::All;
    assert!(state.request_only_rows().is_empty());
}

#[test]
fn repository_search_adds_to_local_matches_and_clearing_keeps_loaded_depth() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let titled = |number, title: &str| {
        let mut pull_request = pull_request(number);
        pull_request.title = title.into();
        pull_request
    };
    drop(
        state.update(Action::ListLoaded {
            generation: state.list_request.generation,
            reader: None,
            result: Ok(PullRequestPage {
                pull_requests: (51..=150)
                    .rev()
                    .map(|number| titled(number, "Routine change"))
                    .chain([titled(50, "Calibrate capacitor")])
                    .collect(),
                next_cursor: Some("page-3".into()),
            }),
        }),
    );
    // GitHub matches whole words, so a partial word finds nothing remotely;
    // the loaded match must not disappear when that answer arrives.
    let visible = |state: &State| {
        state
            .browser_matches()
            .iter()
            .map(|row| row.pull_request().number)
            .collect::<Vec<_>>()
    };
    drop(state.update(Action::BrowserQuery("capac".into())));
    assert_eq!(
        visible(&state),
        vec![50],
        "loaded matches show while typing"
    );
    drop(state.update(Action::BrowserSearch("capac".into())));
    assert_eq!(state.search_request.query, "capac");
    drop(state.update(Action::ListLoaded {
        generation: state.search_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: Vec::new(),
            next_cursor: None,
        }),
    }));
    assert_eq!(visible(&state), vec![50]);
    assert_eq!(state.browser_query_status(), " · repository searched");
    // A server match whose title lacks the literal text is still shown.
    drop(state.update(Action::BrowserQuery("calibrate".into())));
    drop(state.update(Action::BrowserSearch("calibrate".into())));
    drop(state.update(Action::ListLoaded {
        generation: state.search_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![titled(7, "Calibrating sensors")],
            next_cursor: None,
        }),
    }));
    assert_eq!(
        visible(&state),
        vec![50, 7],
        "newest first, as in the open list"
    );
    assert!(state.listed_target(7).is_some());
    // Clearing returns to the open list at its depth, without a reload.
    let generation = state.browser_generation;
    drop(state.update(Action::BrowserQuery(String::new())));
    drop(state.update(Action::BrowserSearch(String::new())));
    assert_eq!(state.browser_generation, generation);
    assert!(!state.list_request.loading);
    assert!(matches!(&state.list, ListState::Ready(rows) if rows.len() == 101));
    assert_eq!(state.list_cursor.as_deref(), Some("page-3"));
    assert_eq!(visible(&state).len(), 101);
    assert!(state.listed_target(7).is_none());
    // Whitespace does not restart a search or move the viewport.
    state.browser_viewport.scroll_to(300.0);
    drop(state.update(Action::BrowserQuery("  ".into())));
    assert_eq!(state.browser_viewport.offset(), 300.0);
}

#[test]
fn a_pull_request_search_with_text_can_be_cleared_in_its_field() {
    use crate::ui_controls::accessibility_probe::press_field_end;
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let press = |state: &State, modal_open: bool| {
        press_field_end(|| state.browser(modal_open), "Search title, #123, @author")
    };
    assert!(press(&state, false).is_empty(), "there is nothing to clear");

    drop(state.update(Action::BrowserQuery("login".into())));
    assert!(press(&state, true).is_empty());
    let pressed = press(&state, false);
    assert!(
        matches!(pressed.as_slice(), [Action::BrowserQuery(query)] if query.is_empty()),
        "{pressed:?}"
    );
}

#[test]
fn browser_pages_are_lazy_deduplicated_and_retryable() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1)],
            next_cursor: Some("page-2".into()),
        }),
    }));
    assert!(!state.list_request.loading);
    assert!(state.listed_target(1).is_some());
    drop(state.update(Action::LoadMore));
    let page_generation = state.browser_generation;
    drop(state.update(Action::LoadMore));
    assert_eq!(
        state.browser_generation, page_generation,
        "one page at a time"
    );
    drop(state.update(Action::ListLoaded {
        generation: page_generation,
        reader: None,
        result: Err("offline".into()),
    }));
    assert!(
        state.listed_target(1).is_some(),
        "failed next page retains loaded rows"
    );
    assert_eq!(state.list_cursor.as_deref(), Some("page-2"));
    drop(state.update(Action::LoadMore));
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1), pull_request(2)],
            next_cursor: None,
        }),
    }));
    let ListState::Ready(rows) = &state.list else {
        panic!("missing rows");
    };
    assert_eq!(
        rows.iter()
            .map(|row| row.pull_request().number)
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(state.list_request.error.is_none());
    let completed = state.browser_generation;
    drop(state.update(Action::LoadMore));
    assert_eq!(state.browser_generation, completed);
}

#[test]
fn browser_append_renews_only_rows_the_page_returned() {
    for search in [false, true] {
        let (mut state, _) = state();
        drop(state.set_source(Some(ReviewSource {
            repository: target(1).repository,
            worktree: "/repo".into(),
        })));
        if search {
            drop(state.update(Action::BrowserQuery("needle".into())));
            drop(state.update(Action::BrowserSearch("needle".into())));
        }
        let complete = |state: &mut State, read_at, result| {
            let request = if search {
                &mut state.search_request
            } else {
                &mut state.list_request
            };
            request.started_at = read_at;
            let generation = request.generation;
            drop(state.update(Action::ListLoaded {
                generation,
                reader: None,
                result,
            }));
        };
        let first = browser_unix_ms();
        let next = first + 1_000;
        complete(
            &mut state,
            first,
            Ok(PullRequestPage {
                pull_requests: vec![pull_request(1), pull_request(2)],
                next_cursor: Some("page-2".into()),
            }),
        );
        drop(state.update(Action::LoadMore));
        complete(&mut state, next, Err("offline".into()));
        drop(state.update(Action::LoadMore));
        let mut reread = pull_request(2);
        reread.title = "Updated title".into();
        complete(
            &mut state,
            next,
            Ok(PullRequestPage {
                pull_requests: vec![reread, pull_request(3)],
                next_cursor: None,
            }),
        );

        use WorktreePullRequestState::Open;
        let first_lapse = Open.holds_until(Some(first));
        assert_eq!(
            state.browser_lapse.as_ref().map(|(at, _)| *at),
            Some(first_lapse)
        );
        drop(state.update(Action::BrowserLapsed(first_lapse)));
        let rows = if search {
            &state.current_search().unwrap().rows
        } else {
            let ListState::Ready(rows) = &state.list else {
                panic!("expected open pull requests");
            };
            rows
        };
        assert_eq!(
            rows.iter()
                .map(|row| (row.pull_request().number, row.read_at()))
                .collect::<Vec<_>>(),
            vec![(1, first), (2, next), (3, next)]
        );
        assert_eq!(rows[1].pull_request().title, "Updated title");
        let shown = |row: &ListedPullRequest| {
            Holds::at(state.browser_held_at, Some(row.read_at())).shows(Open)
        };
        assert!(!shown(&rows[0]));
        assert!(shown(&rows[1]));
        assert!(state.listed_target(1).is_some());
        assert_eq!(
            state.browser_lapse.as_ref().map(|(at, _)| *at),
            Some(Open.holds_until(Some(next)))
        );
    }
}

#[test]
fn browser_checks_lapse_by_their_own_read() {
    let mut dated = pull_request(1);
    dated.status_check_rollup = Some(
        serde_json::from_value(serde_json::json!([
            {"__typename": "StatusContext", "context": "ci", "state": "SUCCESS"},
        ]))
        .unwrap(),
    );
    let open = WorktreePullRequestState::Open;
    let lapses = |checks_read_at| {
        let mut row = dated.clone();
        row.checks_read_at = checks_read_at;
        ListedPullRequest::new(row, 60_000, None).lapses_at(60_000)
    };
    assert_eq!(lapses(None), Some(open.holds_until(Some(60_000))));
    assert_eq!(lapses(Some(1_000)), Some(open.holds_until(Some(1_000))));
}

#[test]
fn browser_search_prefers_its_newer_duplicate_with_its_own_evidence() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let mut old = pull_request(1);
    old.title = "Needle".into();
    state.list = ListState::Ready(vec![ListedPullRequest::new(old, 1_000, None)]);
    state.browser_query = "needle".into();
    let fresh = ListedPullRequest::new(pull_request(1), 2_000, None);
    state.search = Some(RepositorySearch {
        query: "needle".into(),
        rows: vec![fresh.clone()],
        cursor: None,
    });
    assert_eq!(state.browser_matches(), vec![&fresh]);
    assert_eq!(
        &state.listed_target(1).unwrap().pull_request,
        fresh.pull_request_arc()
    );

    state.browser_query.clear();
    assert_eq!(state.browser_matches()[0].read_at(), 1_000);
    assert_eq!(state.listed_target(1).unwrap().pull_request.title, "Needle");
}

#[test]
fn browser_search_keeps_the_newer_lifecycle_visible_and_selectable() {
    let (mut state, _) = state();
    let mut open = pull_request(1);
    open.title = "Renamed change".into();
    open.updated_at = "2026-01-02T00:00:00Z".into();
    let open = ListedPullRequest::new(open, 1_000, None);
    state.list = ListState::Ready(vec![open.clone()]);
    state.browser_query = "needle".into();
    state.search = Some(RepositorySearch {
        query: "needle".into(),
        rows: vec![ListedPullRequest::new(pull_request(1), 2_000, None)],
        cursor: None,
    });

    assert_eq!(state.browser_matches(), vec![&open]);
    assert_eq!(state.listed_pull_request(1), Some(open.pull_request_arc()));
}

#[tokio::test]
async fn browser_deadline_wakes_without_another_github_read() {
    use crate::ui_controls::OPEN_HOLDS_FOR_MS;
    use cosmic::iced::futures::StreamExt;

    let (mut state, _) = state();
    let deadline = browser_unix_ms() - 1_000;
    state.list = ListState::Ready(vec![ListedPullRequest::new(
        pull_request(1),
        deadline - OPEN_HOLDS_FOR_MS,
        None,
    )]);
    let wake = state.hold_browser_pull_requests(deadline - 1);
    let mut stream = iced::runtime::task::into_stream(wake).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("expiry task must wake");
    let Some(iced::runtime::Action::Output(action @ Action::BrowserLapsed(at))) = event else {
        panic!("expected browser expiry message");
    };
    assert_eq!(at, deadline);
    drop(state.update(action));
    assert!(state.browser_held_at >= deadline);
    assert!(state.browser_lapse.is_none());
    assert_eq!(state.browser_matches()[0].pull_request().number, 1);
}

#[test]
fn browser_rows_keep_the_destination_when_their_indicators_expire() {
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{
        Layout, layout,
        widget::{Id, Operation, Tree},
    };

    #[derive(Default)]
    struct Text(Vec<String>);
    impl Operation for Text {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }

        fn text(&mut self, _: Option<&Id>, _: iced::Rectangle, text: &str) {
            self.0.push(text.to_owned());
        }
    }

    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut pr = pull_request(20);
    pr.status_check_rollup = Some(vec![crate::github::PullRequestCheckRollup::StatusContext {
        context: "CI".into(),
        state: RemoteValue("SUCCESS".into()),
        target_url: None,
        created_at: None,
    }]);
    let read_at = 1_000;
    let at = WorktreePullRequestState::Open.holds_until(Some(read_at));
    let words = |now| {
        let holds = Holds::at(now, Some(read_at));
        let mut row = browser_row(
            &pr,
            RowHolds {
                state: holds,
                evidence: holds,
                checks: holds,
                request: holds,
            },
            Some("Needs your review"),
            false,
            false,
        );
        let mut tree = Tree::new(row.as_widget());
        let node = row.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(320.0, 140.0)),
        );
        let mut text = Text::default();
        row.as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut text);
        text.0
    };
    let current = words(at - 1).join(" ");
    assert!(current.contains("Checks passing"), "{current}");
    assert!(current.contains("Needs your review"), "{current}");
    let lapsed = words(at).join(" ");
    assert!(lapsed.contains("Change 20"), "{lapsed}");
    assert!(lapsed.contains("#20"), "{lapsed}");
    assert!(!lapsed.contains("Checks passing"), "{lapsed}");
    assert!(!lapsed.contains("Needs your review"), "{lapsed}");
}

#[test]
fn browser_review_request_evidence_expires_independently_of_pr_rows() {
    use crate::github::review_requests::{
        Current, Entry,
        scan::{History, Requested},
    };
    let (mut state, _) = state();
    let key = target(20).repository;
    drop(state.set_source(Some(ReviewSource {
        repository: key.clone(),
        worktree: "/repo".into(),
    })));
    let review_at = 1_000;
    let pr_at = 10_000;
    let review_lapse = WorktreePullRequestState::Open.holds_until(Some(review_at));
    state.list = ListState::Ready(vec![ListedPullRequest::new(pull_request(20), pr_at, None)]);
    let current = Current {
        id: "req-20".into(),
        as_code_owner: false,
        requested_reviewer: None,
    };
    let requested = BTreeMap::from([(
        20,
        Requested {
            entry: Entry {
                number: 20,
                title: "Change 20".into(),
                url: "https://github.com/o/r/pull/20".parse().unwrap(),
                author: None,
                is_draft: false,
                viewer_latest_review_request: Some(current.clone()),
            },
            current,
            history: History::First,
        },
    )]);
    state.sync_review_requests([(
        &key,
        &Arc::new(request_ui::Snapshot {
            viewer: None,
            requested,
            error: None,
            confirmed_at_unix_ms: Some(review_at),
        }),
    )]);

    // Before review-request expiry, the review label shows and next lapse is review_lapse.
    assert_eq!(state.hold_pull_requests(pr_at + 100), Some(review_lapse));
    assert!(
        browser_texts(&state)
            .iter()
            .any(|text| text.contains("Needs your review")),
        "{:?}",
        browser_texts(&state)
    );

    // At review_lapse, PR #20 is still fresh (confirmed at pr_at), but the
    // review-request indicator disappears independently.
    let pr_lapse = WorktreePullRequestState::Open.holds_until(Some(pr_at));
    assert_eq!(state.hold_pull_requests(review_lapse), Some(pr_lapse));
    let texts = browser_texts(&state);
    assert!(
        !texts.iter().any(|text| text.contains("Needs your review")),
        "lapsed review-request evidence must not show on a fresh row: {texts:?}"
    );
    state.browser_filter = BrowserFilter::NeedsReview;
    assert!(state.browser_matches().is_empty());
    assert!(state.request_only_rows().is_empty());
}

#[test]
fn browser_credential_scoped_observation_extends_state_without_extending_checks() {
    use crate::pull_request_observations::Observations;
    use crate::work::Read;

    let (mut state, _) = state();
    let key = target(20).repository;
    drop(state.set_source(Some(ReviewSource {
        repository: key,
        worktree: "/repo".into(),
    })));
    let mut pr = pull_request(20);
    pr.status_check_rollup = Some(vec![crate::github::PullRequestCheckRollup::StatusContext {
        context: "CI".into(),
        state: RemoteValue("SUCCESS".into()),
        target_url: None,
        created_at: None,
    }]);
    let base = browser_unix_ms();
    let browser_read = Read::new("me", base);
    let later_read = Read::new("me", base + 10_000);
    let other_read = Read::new("other", base + 20_000);
    let action = browser_reply_as(
        &mut state,
        Some(browser_read),
        Ok(PullRequestPage {
            pull_requests: vec![pr.clone()],
            next_cursor: None,
        }),
    );
    drop(state.update(action));
    assert_eq!(state.take_observed_reads().len(), 1);

    // A newer read under different credentials does not extend the row.
    let mut seen = Observations::default();
    assert!(seen.take_listed([(&pr, Some(other_read))]));
    state.show_pull_requests(&Arc::new(seen.clone()));
    let browser_lapse = WorktreePullRequestState::Open.holds_until(Some(browser_read.at_unix_ms));
    assert_eq!(state.hold_pull_requests(browser_lapse), None);

    // A newer read under the same credentials with an unchanged lifecycle
    // extends the row's state hold while its checks expire at browser_lapse.
    assert!(seen.take_listed([(&pr, Some(later_read))]));
    state.show_pull_requests(&Arc::new(seen));
    let later_lapse = WorktreePullRequestState::Open.holds_until(Some(later_read.at_unix_ms));
    assert_eq!(state.hold_pull_requests(browser_lapse), Some(later_lapse));
    let texts = browser_texts(&state);
    assert!(
        !texts.iter().any(|text| text.contains("Checks passing")),
        "browser checks must expire on the browser's own read_at: {texts:?}"
    );
    assert_eq!(
        state.browser_matches()[0].confirmed_at(),
        later_read.at_unix_ms
    );
    assert_eq!(
        state.browser_matches()[0].read_at(),
        browser_read.at_unix_ms
    );
}

#[test]
fn review_load_publishes_observed_read_when_reader_is_known() {
    use crate::work::Read;

    let (mut state, _) = state();
    drop(state.update(Action::Open(target(7))));

    // Without a known local credential digest (e.g., remote device or
    // credential switch), Action::Loaded does not publish an observation.
    let mut remote = loaded(Vec::new(), Vec::new());
    remote.pull_request = pull_request(7);
    remote.reader = None;
    state.load_asked_ms = 1_000;
    finish_load(&mut state, remote);
    assert!(state.take_observed_reads().is_empty());

    // A local credential-scoped load publishes the fresh PR metadata (such as
    // a new head or MERGED state) so the shell can propagate it across panes.
    let expected = Read::new("me", 2_500);
    drop(state.update(Action::Refresh));
    state.load_asked_ms = expected.at_unix_ms;
    let mut fresh = loaded(Vec::new(), Vec::new());
    fresh.pull_request = pull_request(7);
    fresh.pull_request.state = RemoteValue("MERGED".into());
    fresh.pull_request.head_ref_oid = "d".repeat(40);
    fresh.pull_request.updated_at = "2026-01-01T00:05:00Z".into();
    fresh.reader = Some(expected.reader);
    finish_load(&mut state, fresh);

    let observed = state.take_observed_reads();
    assert_eq!(observed.len(), 1);
    let (pr, read) = &observed[0];
    assert_eq!(pr.number, 7);
    assert_eq!(pr.state.0, "MERGED");
    assert_eq!(pr.head_ref_oid, "d".repeat(40));
    assert_eq!(
        *read,
        Some(Read {
            at_unix_ms: expected.at_unix_ms,
            reader: expected.reader,
            checks_at_unix_ms: 0,
        })
    );
    assert!(state.take_observed_reads().is_empty());
}

#[test]
fn show_pull_requests_updates_open_target_lifecycle_without_moving_head_or_unmerging() {
    use crate::pull_request_observations::Observations;
    use crate::work::Read;

    let mut state = state().0.with_merging();
    drop(state.update(Action::Open(target(7))));
    let mine = Read::new("me", 1_000);
    let other = Read::new("other", 5_000);
    state.load_asked_ms = mine.at_unix_ms;
    let mut initial = loaded(Vec::new(), Vec::new());
    initial.pull_request = pull_request(7);
    initial.reader = Some(mine.reader);
    finish_load(&mut state, initial);
    drop(state.take_observed_reads());
    state.cache_dirty = false;
    assert_eq!(state.target().unwrap().pull_request.state.0, "OPEN");
    assert!(state.merge_control(false).is_some());

    // Different credentials cannot update the open review target.
    let mut other_pr = pull_request(7);
    other_pr.state = RemoteValue("CLOSED".into());
    other_pr.updated_at = "2026-01-01T00:10:00Z".into();
    let mut other_seen = Observations::default();
    assert!(other_seen.take_listed([(&other_pr, Some(other))]));
    state.show_pull_requests(&Arc::new(other_seen));
    assert_eq!(state.target().unwrap().pull_request.state.0, "OPEN");
    assert!(state.merge_control(false).is_some());
    assert!(!state.cache_dirty);

    // Same credentials with newer lifecycle metadata update title, draft, and
    // state, while keeping head_ref_oid anchored to the loaded diff.
    let mut newer_pr = pull_request(7);
    newer_pr.title = "Renamed elsewhere".into();
    newer_pr.state = RemoteValue("MERGED".into());
    newer_pr.is_draft = true;
    newer_pr.head_ref_oid = "e".repeat(40);
    newer_pr.updated_at = "2026-01-01T00:05:00Z".into();
    let mut seen = Observations::default();
    assert!(seen.take_listed([(&newer_pr, Some(Read::new("me", 3_000)))]));
    state.show_pull_requests(&Arc::new(seen));
    let shown = &state.target().unwrap().pull_request;
    assert_eq!(shown.title, "Renamed elsewhere");
    assert_eq!(shown.state.0, "MERGED");
    assert!(shown.is_draft);
    assert_eq!(
        shown.head_ref_oid,
        "a".repeat(40),
        "head_ref_oid stays tied to the loaded diff until refreshed"
    );
    assert!(state.merge_control(false).is_none());
    assert!(state.cache_dirty);

    // A stale same-second OPEN observation must never un-merge a MERGED target.
    let mut stale_open = pull_request(7);
    stale_open.state = RemoteValue("OPEN".into());
    stale_open.updated_at = "2026-01-01T00:05:00Z".into();
    let mut stale_seen = Observations::default();
    assert!(stale_seen.take_listed([(&stale_open, Some(Read::new("me", 9_000)))]));
    state.show_pull_requests(&Arc::new(stale_seen));
    assert_eq!(state.target().unwrap().pull_request.state.0, "MERGED");
}

/// A pull request opened by its number has the pane from the moment it is
/// asked for: its number shows while it is looked up, not the list it may
/// not be on. Asked for again it keeps its place, and is read again if it
/// couldn't be. One that can't be found, or is closed first, gives the list
/// back.
#[test]
fn a_pull_request_opened_by_number_has_the_pane_while_it_is_looked_up() {
    let (mut state, _) = state();
    let repository = target(35).repository;
    drop(state.set_source(Some(ReviewSource {
        repository: repository.clone(),
        worktree: "/repo".into(),
    })));
    assert!(!state.is_open());

    drop(state.update(Action::OpenNumber(35)));
    assert!(state.shows(&repository, 35) && state.target().is_none());
    assert!(!state.shows(&repository, 36));
    let header = element_texts(state.header(false, false));
    assert!(header.iter().any(|text| text == "#35"), "{header:?}");
    assert_eq!(
        element_texts(state.summary(false)),
        ["Loading pull request"]
    );
    let back = press_named(|| state.header(false, false), "Back to pull requests").unwrap();
    assert!(matches!(back.as_slice(), [Action::Close]), "{back:?}");

    let asked = state.generation;
    drop(state.update(Action::OpenNumber(35)));
    assert_eq!(state.generation, asked, "the lookup under way goes on");
    drop(state.update(Action::TargetLoaded {
        generation: asked,
        number: 35,
        result: Ok(target(35)),
    }));
    assert!(state.shows(&repository, 35) && state.target().is_some());
    let read = state.generation;
    drop(state.update(Action::OpenNumber(35)));
    assert_eq!(state.generation, read, "the open review keeps its place");
    state.load = LoadState::Failed("Offline.".into());
    state.force_conversation = false;
    drop(state.update(Action::OpenNumber(35)));
    assert_eq!(state.load, LoadState::Loading);
    assert!(state.force_conversation, "a retry waits for no backoff");
    assert!(state.target().is_some(), "what is known of it stays");

    drop(state.update(Action::OpenNumber(36)));
    assert!(state.shows(&repository, 36) && state.target().is_none());
    drop(state.update(Action::TargetLoaded {
        generation: state.generation,
        number: 36,
        result: Err("Not found.".into()),
    }));
    assert!(!state.is_open());
    drop(state.update(Action::OpenNumber(36)));
    drop(state.update(Action::Close));
    assert!(!state.is_open());
}

/// A list's copy of a pull request says less than the review's own, once it
/// has loaded. Pressing its row again still keeps the reader's place, and
/// reads it anew only when it couldn't be read.
#[test]
fn a_listed_pull_request_opened_again_keeps_its_place() {
    let (mut state, _) = state();
    drop(state.update(Action::Open(target(35))));
    let mut read = target(35);
    Arc::make_mut(&mut read.pull_request).body = Some("Why it changed.".into());
    state.target = Some(read.clone());
    state.load = LoadState::Ready;

    drop(state.update(Action::Open(target(35))));
    assert_eq!(state.target(), Some(&read));
    assert_eq!(state.load, LoadState::Ready);
    assert!(!state.refreshing);

    // What it read before stays, and is read again once that failed.
    state.read_error = Some("Offline.".into());
    drop(state.update(Action::Open(target(35))));
    assert_eq!(state.load, LoadState::Ready);
    assert!(state.refreshing);
    state.refreshing = false;

    state.load = LoadState::Failed("Offline.".into());
    drop(state.update(Action::Open(target(35))));
    assert_eq!(state.target(), Some(&read));
    assert_eq!(state.load, LoadState::Loading);

    let elsewhere = ReviewTarget {
        worktree: "/elsewhere".into(),
        ..target(35)
    };
    drop(state.update(Action::Open(elsewhere.clone())));
    assert_eq!(state.target(), Some(&elsewhere));
}

/// A remote can name a repository in another case than GitHub, whose own
/// spelling comes later. The review and the lookup under way stay.
#[test]
fn github_spelling_the_repository_differently_closes_nothing() {
    let (mut state, _) = state();
    let named = target(35).repository;
    let spelled = GitHubRepoKey::new(
        named.host.clone(),
        named.port,
        named.owner.to_uppercase(),
        named.name.to_uppercase(),
    )
    .unwrap();
    assert_ne!(named, spelled);
    let source = |repository: &GitHubRepoKey, worktree: &str| {
        Some(ReviewSource {
            repository: repository.clone(),
            worktree: worktree.into(),
        })
    };
    let worktree = target(35).worktree.display().to_string();
    drop(state.set_source(source(&spelled, &worktree)));
    drop(state.update(Action::OpenNumber(35)));
    drop(state.set_source(source(&named, &worktree)));
    assert_eq!(state.opening, Some(35));
    assert_eq!(state.source(), source(&named, &worktree).as_ref());

    drop(state.update(Action::Open(target(35))));
    drop(state.set_source(source(&spelled, &worktree)));
    assert!(state.shows(&named, 35));
    drop(state.set_source(source(&spelled, "/elsewhere")));
    assert!(!state.is_open());
}

/// GitHub's words for a pull request it doesn't have mean nothing to a
/// person, and what never loaded can't be counted or reviewed.
#[test]
fn a_missing_pull_request_says_so_and_offers_no_review() {
    assert_eq!(
        read_failure(
            "gh: gh: Could not resolve to a PullRequest with the number of 143. (repository.pullRequest)"
        ),
        PULL_REQUEST_MISSING
    );
    assert_eq!(read_failure("Offline."), "Offline.");

    let (mut state, _) = state();
    drop(state.update(Action::Open(target(143))));
    let summary = |state: &State| element_texts(state.summary(false));
    assert!(summary(&state).iter().any(|text| text == "Review"));
    state.load = LoadState::Failed(PULL_REQUEST_MISSING.into());
    assert!(!summary(&state).iter().any(|text| text == "Review"));
    let notice = element_texts(state.notice(false)).join(" ");
    assert!(notice.contains(PULL_REQUEST_MISSING), "{notice}");
    assert!(!notice.contains("Couldn’t load"), "{notice}");
}

/// While one is looked up the pane says which, and why it didn't open.
#[test]
fn the_pane_says_what_is_opening_and_why_it_failed() {
    let (mut state, _) = state();
    let repository = target(35).repository;
    drop(state.set_source(Some(ReviewSource {
        repository: repository.clone(),
        worktree: "/repo".into(),
    })));
    let on_github = Url::parse(&repository.pull_request_url(35)).unwrap();
    assert!(state.opening_page().is_none());

    drop(state.update(Action::OpenNumber(35)));
    let page = element_texts(state.opening_page().unwrap());
    assert_eq!(page, ["Loading #35"]);
    let header = press_named(|| state.page_header(900.0, false, false), "Open on GitHub").unwrap();
    assert!(
        matches!(header.as_slice(), [Action::OpenUrl(url)] if *url == on_github),
        "{header:?}"
    );
    drop(state.update(Action::TargetLoaded {
        generation: state.generation,
        number: 35,
        result: Err("Not found.".into()),
    }));
    assert!(state.opening_page().is_none() && !state.is_open());
    let failed = element_texts(state.browser(false)).join(" ");
    assert!(
        failed.contains("Couldn’t open #35") && failed.contains("Not found."),
        "{failed}"
    );
    let elsewhere = press_named(|| state.browser(false), "Open on GitHub").unwrap();
    assert!(
        matches!(elsewhere.as_slice(), [Action::OpenUrl(url)] if *url == on_github),
        "{elsewhere:?}"
    );
}

#[test]
fn a_new_source_or_closed_lookup_rejects_old_browser_results() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    let previous_list = state.list_request.generation;
    drop(state.set_source(None));
    drop(state.update(Action::ListLoaded {
        generation: previous_list,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1)],
            next_cursor: None,
        }),
    }));
    assert_eq!(state.list, ListState::Idle);
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    drop(state.update(Action::OpenNumber(99)));
    let first = state.generation;
    drop(state.update(Action::OpenNumber(100)));
    assert_ne!(state.generation, first);
    drop(state.update(Action::TargetLoaded {
        generation: first,
        number: 99,
        result: Ok(target(99)),
    }));
    assert!(state.target.is_none());
    let second = state.generation;
    drop(state.update(Action::Close));
    drop(state.update(Action::TargetLoaded {
        generation: second,
        number: 100,
        result: Ok(target(100)),
    }));
    assert!(state.target.is_none());
}

#[test]
fn git_entries_lead_and_github_marks_join_by_path() {
    let files = join_files(
        &[
            entry("src/lib.rs", ChangeKind::Modified),
            entry("docs/new.md", ChangeKind::Added),
        ],
        &PullRequestFiles {
            files: vec![
                remote_file("src/lib.rs", true),
                remote_file("only-on-github.txt", false),
            ],
            truncated: false,
        },
    );
    assert_eq!(
        files
            .iter()
            .map(|file| (file.entry.path.display().into_owned(), file.viewed))
            .collect::<Vec<_>>(),
        vec![
            ("src/lib.rs".to_owned(), true),
            ("docs/new.md".to_owned(), false),
            ("only-on-github.txt".to_owned(), false),
        ]
    );
    assert_eq!(files[2].entry.kind, ChangeKind::Modified);
}

#[test]
fn folded_review_folder_hides_only_its_descendants_and_keeps_marks() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("src/nested/a.rs", ChangeKind::Modified),
                entry("src/other.rs", ChangeKind::Modified),
                entry("top.rs", ChangeKind::Modified),
            ],
            vec![remote_file("src/nested/a.rs", true)],
        ),
    );
    let paths = |state: &State| {
        visible_review_rows(&state.rows, &state.collapsed_directories)
            .map(|(_, row)| row.path.display().into_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        paths(&state),
        [
            "src",
            "src/nested",
            "src/nested/a.rs",
            "src/other.rs",
            "top.rs"
        ]
    );
    drop(state.update(Action::ToggleDirectory(
        RepoPath::parse("src/nested").unwrap(),
    )));
    assert_eq!(
        paths(&state),
        ["src", "src/nested", "src/other.rs", "top.rs"]
    );
    drop(state.update(Action::ToggleDirectory(RepoPath::parse("src").unwrap())));
    assert_eq!(paths(&state), ["src", "top.rs"]);
    drop(state.update(Action::ToggleDirectory(RepoPath::parse("src").unwrap())));
    assert_eq!(
        paths(&state),
        ["src", "src/nested", "src/other.rs", "top.rs"]
    );
    let tallies = directory_tallies(&state.rows, &state.files);
    let src = state
        .rows
        .iter()
        .position(|row| row.path == RepoPath::parse("src").unwrap())
        .unwrap();
    let tally = Tally {
        viewed: 1,
        total: 2,
        ..Tally::default()
    };
    assert_eq!(tallies[src], tally);
}

#[test]
fn directory_marks_tally_their_files() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("src/a.rs", ChangeKind::Modified),
                entry("src/b.rs", ChangeKind::Modified),
                entry("top.rs", ChangeKind::Modified),
            ],
            vec![remote_file("src/a.rs", true)],
        ),
    );
    let tallies = directory_tallies(&state.rows, &state.files);
    let src = state
        .rows
        .iter()
        .position(|row| row.file.is_none() && row.path == path("src"))
        .unwrap();
    let tally = Tally {
        viewed: 1,
        total: 2,
        ..Tally::default()
    };
    assert_eq!(tallies[src], tally);
    assert_eq!(CheckState::of(1, 2), CheckState::Mixed);
    assert_eq!(state.files_under(&path("src")).len(), 2);
    assert_eq!(state.progress(), (1, 3));
    assert_eq!(state.progress_label(), "1 of 3 viewed");
}

/// A file that changed after it was marked viewed says so until it is marked
/// again, on whichever page of marks GitHub lists it.
#[test]
fn a_file_changed_since_it_was_viewed_says_so_until_marked_again() {
    let changed = |name| crate::github::PullRequestFile {
        viewer_viewed_state: FileViewedState::Dismissed,
        ..remote_file(name, false)
    };
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            ["a.rs", "b.rs", "c.rs"]
                .map(|name| entry(name, ChangeKind::Modified))
                .into(),
            vec![
                remote_file("a.rs", true),
                changed("b.rs"),
                remote_file("c.rs", false),
            ],
        ),
    );
    let marked = |state: &State| {
        crate::ui_controls::accessibility_probe::control_bounds(
            state.file_scrollable(false, 600.0, None),
            320.0,
        )
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name.contains("changed since"))
        .collect::<Vec<_>>()
    };
    let one = Some("1 file changed since you viewed it".to_owned());
    assert_eq!(state.updated_notice(), one);
    assert_eq!(
        marked(&state),
        ["Review b.rs, modified, 1 line added, changed since you viewed it"]
    );

    // Refused, it is still to be looked at again.
    for (outcome, notice) in [
        (
            ViewedOutcome::NotApplied("GitHub refused.".into()),
            one.clone(),
        ),
        (ViewedOutcome::Applied, None),
    ] {
        drop(state.update(Action::ToggleViewed(path("b.rs"))));
        assert_eq!(state.updated_notice(), None);
        assert!(marked(&state).is_empty());
        let answer = viewed_answer(&state, vec![(path("b.rs"), true, outcome)]);
        drop(state.update(answer));
        assert_eq!(state.updated_notice(), notice);
    }
    drop(state.update(Action::ToggleViewed(path("b.rs"))));
    assert_eq!(state.updated_notice(), one, "taken back by hand");

    let range = state.range.clone().unwrap();
    state.read_marks(&[changed("b.rs"), changed("c.rs")], &range);
    assert_eq!(
        state.updated_notice().as_deref(),
        Some("2 files changed since you viewed them")
    );
}

#[test]
fn a_viewed_mark_says_what_it_is_of_and_how_much_of_it_was_viewed() {
    use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
    use iced_accessibility::accesskit::{Role, Toggled};

    let (mut state, _) = state();
    let names = ["docs/later.md", "src/a.rs", "src/b.rs", "top.rs"];
    open_with(
        &mut state,
        loaded(
            names.map(|name| entry(name, ChangeKind::Modified)).into(),
            vec![remote_file("src/a.rs", true), remote_file("top.rs", true)],
        ),
    );
    for file in &mut state.files {
        if file.entry.path == path("docs/later.md") {
            file.sync = ViewedSync::Unknown;
        }
    }

    let mut list = state.file_scrollable(false, 600.0, None);
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(list.as_widget());
    let node = list.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(320.0, 600.0)),
    );
    let nodes = list
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    let mut marks: Vec<_> = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node())
        .filter(|node| node.role() == Role::CheckBox)
        .map(|node| (node.label(), node.toggled(), node.description()))
        .collect();
    marks.sort_by_key(|(name, ..)| *name);
    let mixed = Some(Toggled::Mixed);
    assert_eq!(
        marks,
        [
            // Not loaded yet, which pressing the file's own mark explains.
            (Some("docs viewed"), mixed, None),
            (
                Some("docs/later.md viewed"),
                mixed,
                Some("Viewed state not loaded")
            ),
            (Some("src viewed"), mixed, Some("Mark folder viewed")),
            (
                Some("src/a.rs viewed"),
                Some(Toggled::True),
                Some("Mark not viewed")
            ),
            (
                Some("src/b.rs viewed"),
                Some(Toggled::False),
                Some("Mark viewed")
            ),
            (
                Some("top.rs viewed"),
                Some(Toggled::True),
                Some("Mark not viewed")
            ),
        ]
    );
}

/// Up and Down go from row to row, past the marks inside them, and Enter
/// answers for the row reached.
#[test]
fn arrows_move_between_the_files_of_a_pull_request() {
    use cosmic::iced::{
        Event, Rectangle, Size,
        advanced::{
            Layout, Shell, clipboard, layout, mouse,
            widget::{Tree, operation::Outcome},
        },
        futures::{FutureExt, StreamExt},
        keyboard::{self, key::Named},
        runtime,
    };

    let (mut state, _) = state();
    let names = ["src/a.rs", "src/b.rs", "top.rs"];
    open_with(
        &mut state,
        loaded(
            names.map(|name| entry(name, ChangeKind::Modified)).into(),
            Vec::new(),
        ),
    );
    drop(state.update(Action::SelectFile(path("src/a.rs"))));
    let focus = state.focus_file_row::<()>().expect("its row is listed");

    let mut list = state.file_scrollable(false, 600.0, None);
    let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(list.as_widget());
    let bounds = Rectangle::with_size(Size::new(320.0, 600.0));
    let node = list.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, bounds.size()),
    );
    let asked = runtime::task::into_stream(focus)
        .and_then(|mut actions| actions.next().now_or_never().flatten());
    let Some(runtime::Action::Widget(mut operation)) = asked else {
        panic!("the row takes the keyboard at once");
    };
    loop {
        list.as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut *operation);
        match operation.finish() {
            Outcome::Chain(next) => operation = next,
            _ => break,
        }
    }

    let mut press = |named: Named| {
        let key = keyboard::Key::Named(named);
        let event = Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        });
        let mut published = Vec::new();
        list.as_widget_mut().update(
            &mut tree,
            &event,
            Layout::new(&node),
            mouse::Cursor::Unavailable,
            &renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut published),
            &bounds,
        );
        published.into_iter().find_map(|action| match action {
            Action::SelectFile(path) => Some(format!("open {}", path.display())),
            Action::ToggleDirectory(path) => Some(format!("fold {}", path.display())),
            _ => None,
        })
    };
    assert_eq!(press(Named::Enter).as_deref(), Some("open src/a.rs"));
    assert_eq!(press(Named::ArrowDown), None);
    assert_eq!(press(Named::Enter).as_deref(), Some("open src/b.rs"));
    assert_eq!(press(Named::Home), None);
    assert_eq!(press(Named::Enter).as_deref(), Some("fold src"));
}

#[test]
fn a_file_toggle_is_optimistic_and_settles_on_success() {
    let (mut state, api) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    assert!(state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Pending);
    let answer = viewed_answer(&state, vec![(path("a.rs"), true, ViewedOutcome::Applied)]);
    drop(state.update(answer));
    assert_eq!(state.files[0].sync, ViewedSync::Settled);
    assert!(state.notice.is_none());
    assert!(api.viewed.lock().unwrap().is_empty(), "the task never ran");
}

/// A press while the last mark is on its way changes the mark, and is sent
/// once GitHub has answered, unless GitHub already has it that way.
#[test]
fn a_mark_changed_while_it_is_sent_ends_as_last_pressed() {
    let applied = || ViewedOutcome::Applied;
    let refused = || ViewedOutcome::NotApplied("GitHub refused.".into());
    let unknown = || ViewedOutcome::Unknown("Connection lost.".into());
    for (presses, outcome, sync) in [
        (2, applied(), ViewedSync::Pending),
        (2, unknown(), ViewedSync::Pending),
        (2, refused(), ViewedSync::Settled),
        (3, applied(), ViewedSync::Settled),
    ] {
        let (mut state, _) = state();
        open_with(
            &mut state,
            loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
        );
        for press in 1..=presses {
            drop(state.update(Action::ToggleViewed(path("a.rs"))));
            assert_eq!(state.files[0].viewed, press % 2 == 1);
            assert_eq!(state.files[0].sync, ViewedSync::Pending);
        }
        let case = format!("{presses} presses, {outcome:?}");
        let answer = |state: &State, viewed, outcome| {
            viewed_answer(state, vec![(path("a.rs"), viewed, outcome)])
        };
        let first = answer(&state, true, outcome);
        drop(state.update(first));
        assert_eq!(state.files[0].viewed, presses % 2 == 1, "{case}");
        assert_eq!(state.files[0].sync, sync, "{case}");
        assert!(state.notice.is_none(), "{case}");
        if sync == ViewedSync::Pending {
            let second = answer(&state, false, applied());
            drop(state.update(second));
            assert!(!state.files[0].viewed, "{case}");
            assert_eq!(state.files[0].sync, ViewedSync::Settled, "{case}");
        }
    }
}

#[test]
fn viewed_marks_and_queued_toggles_do_not_cross_a_refreshed_head() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    let queued = state.fenced(Action::ToggleViewed(path("a.rs")));
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    assert_eq!(state.files[0].sync, ViewedSync::Pending);
    let answer = viewed_answer(&state, vec![(path("a.rs"), true, ViewedOutcome::Applied)]);
    let mut next = loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]);
    next.context.head_oid = "d".repeat(40);
    next.range.head = Oid::parse("d".repeat(40)).unwrap();
    state.adopt(&next);
    assert!(!state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Settled);
    drop(state.update(queued));
    drop(state.update(answer));
    assert!(!state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Settled);
}

#[test]
fn a_refused_mark_reverts_and_an_unknown_one_stands_unverified() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("a.rs", ChangeKind::Modified),
                entry("b.rs", ChangeKind::Modified),
            ],
            vec![],
        ),
    );
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    drop(state.update(Action::ToggleViewed(path("b.rs"))));
    let answer = viewed_answer(
        &state,
        vec![
            (
                path("a.rs"),
                true,
                ViewedOutcome::NotApplied("GitHub refused.".into()),
            ),
            (
                path("b.rs"),
                true,
                ViewedOutcome::Unknown("Connection lost.".into()),
            ),
        ],
    );
    drop(state.update(answer));
    assert!(!state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Settled);
    assert!(state.files[1].viewed);
    assert_eq!(state.files[1].sync, ViewedSync::Unverified);
    assert_eq!(
        state.notice.as_deref(),
        Some(
            "1 of 2 files could not be marked. GitHub refused. 1 of 2 marks could not be confirmed yet and are checked again shortly. Connection lost."
        )
    );
    // A refresh that reports GitHub's truth reconciles the unverified mark.
    drop(state.update(Action::Refresh));
    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(loaded(
            vec![
                entry("a.rs", ChangeKind::Modified),
                entry("b.rs", ChangeKind::Modified),
            ],
            vec![remote_file("b.rs", false)],
        ))),
    }));
    assert!(!state.files[1].viewed);
    assert_eq!(state.files[1].sync, ViewedSync::Settled);
}

#[test]
fn refresh_started_before_a_viewed_ack_cannot_undo_that_outcome() {
    for (initial, requested, outcome, expected, sync) in [
        (
            false,
            true,
            ViewedOutcome::Applied,
            true,
            ViewedSync::Settled,
        ),
        (
            true,
            false,
            ViewedOutcome::Applied,
            false,
            ViewedSync::Settled,
        ),
        (
            false,
            true,
            ViewedOutcome::NotApplied("refused".into()),
            false,
            ViewedSync::Settled,
        ),
        (
            false,
            true,
            ViewedOutcome::Unknown("lost receipt".into()),
            true,
            ViewedSync::Unverified,
        ),
    ] {
        let (mut state, _) = state();
        let snapshot = loaded(
            vec![entry("a.rs", ChangeKind::Modified)],
            vec![remote_file("a.rs", initial)],
        );
        open_with(&mut state, snapshot.clone());
        drop(state.update(Action::Refresh));
        drop(state.update(Action::ToggleViewed(path("a.rs"))));
        let answer = viewed_answer(&state, vec![(path("a.rs"), requested, outcome)]);
        drop(state.update(answer));
        finish_load(&mut state, snapshot.clone());
        assert_eq!(
            (state.files[0].viewed, state.files[0].sync),
            (expected, sync),
            "an older refresh cannot undo the newer mutation outcome"
        );
        // A genuinely subsequent read still accepts a change from another
        // GitHub window, instead of pinning this local mark indefinitely.
        drop(state.update(Action::Refresh));
        finish_load(&mut state, snapshot);
        assert_eq!(state.files[0].viewed, initial);
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
    }
}

#[test]
fn a_refresh_keeps_a_pending_mark_over_the_older_answer() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    drop(state.update(Action::Refresh));
    assert!(state.refreshing);
    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(loaded(
            vec![entry("a.rs", ChangeKind::Modified)],
            vec![remote_file("a.rs", false)],
        ))),
    }));
    assert!(!state.refreshing);
    assert!(state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Pending);
}

#[test]
fn file_navigation_skips_hidden_viewed_rows_and_reveals_collapsed_ancestors() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("a.rs", ChangeKind::Modified),
                entry("b.rs", ChangeKind::Modified),
                entry("src/c.rs", ChangeKind::Modified),
            ],
            vec![],
        ),
    );
    drop(state.update(Action::SetFileListMode(FileListMode::Flat)));
    state.files[1].viewed = true;
    state.hide_viewed = true;
    state.select_file(path("a.rs"));
    state.collapsed_directories.insert(path("src"));
    drop(state.update(Action::NextFile));
    assert_eq!(state.selected, Some(path("src/c.rs")));
    assert!(!state.collapsed_directories.contains(&path("src")));
    drop(state.update(Action::PreviousFile));
    assert_eq!(state.selected, Some(path("a.rs")));
    // An optimistic mark hides the current file before advancing; retain
    // its position so navigation does not jump back to the first file.
    state.select_file(path("b.rs"));
    drop(state.update(Action::NextFile));
    assert_eq!(state.selected, Some(path("src/c.rs")));
}

#[test]
fn next_unviewed_wraps_past_viewed_and_collapsed_files_in_both_layouts() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("a.rs", ChangeKind::Modified),
                entry("src/b.rs", ChangeKind::Modified),
                entry("z.rs", ChangeKind::Modified),
            ],
            vec![],
        ),
    );
    state.files[0].viewed = true;
    state.collapsed_directories.insert(path("src"));
    state.select_file(path("z.rs"));
    drop(state.update(Action::NextUnviewed));
    assert_eq!(state.selected, Some(path("src/b.rs")));
    assert!(!state.collapsed_directories.contains(&path("src")));
    state.collapsed_directories.insert(path("src"));
    drop(state.update(Action::SetFileListMode(FileListMode::Flat)));
    assert!(
        state
            .rows
            .iter()
            .all(|row| row.file.is_some() && row.depth == 0)
    );
    assert_eq!(&*state.rows[1].label, "src/b.rs");
    drop(state.update(Action::NextUnviewed));
    assert_eq!(state.selected, Some(path("z.rs")));
    state.files.iter_mut().for_each(|file| file.viewed = true);
    drop(state.update(Action::NextUnviewed));
    assert_eq!(state.selected, Some(path("z.rs")));
    drop(state.update(Action::SetFileListMode(FileListMode::Tree)));
    assert!(state.collapsed_directories.contains(&path("src")));
    assert!(state.rows.iter().any(|row| row.file.is_none()));
    state.files.clear();
    state.rebuild_rows();
    drop(state.update(Action::NextUnviewed));
}

#[test]
fn selection_opens_files_against_the_fetched_range_and_walks_the_tree() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("z.rs", ChangeKind::Modified),
                entry("src/a.rs", ChangeKind::Modified),
            ],
            vec![],
        ),
    );
    assert_eq!(
        state.take_effects(),
        vec![Effect::SelectionChanged(Some(1))]
    );
    drop(state.update(Action::NextFile));
    // Tree order puts the directory first.
    assert_eq!(state.selected, Some(path("src/a.rs")));
    let effects = state.take_effects();
    assert!(matches!(
        &effects[..],
        [Effect::OpenFile { path, basis: DiffBasis::PullRequest { number: 1, .. }, .. }]
            if *path == self::path("src/a.rs")
    ));
    drop(state.update(Action::NextFile));
    assert_eq!(state.selected, Some(path("z.rs")));
    drop(state.update(Action::NextFile));
    assert_eq!(state.selected, Some(path("z.rs")));
    assert_eq!(state.take_effects().len(), 1);
    drop(state.update(Action::PreviousFile));
    assert_eq!(state.selected, Some(path("src/a.rs")));
    drop(state.update(Action::MarkViewedAndAdvance));
    assert!(state.files[1].viewed);
    assert_eq!(state.selected, Some(path("z.rs")));
}

#[test]
fn a_stale_load_or_mark_for_another_target_is_dropped() {
    let (mut state, _) = state();
    drop(state.update(Action::Open(target(1))));
    let generation = state.generation;
    let load = state.load_generation;
    let answer = viewed_answer(&state, vec![(path("a.rs"), true, ViewedOutcome::Applied)]);
    drop(state.update(Action::Close));
    assert_eq!(
        state.take_effects().last(),
        Some(&Effect::SelectionChanged(None))
    );
    drop(state.update(Action::Loaded {
        generation,
        load,
        result: Ok(Arc::new(loaded(
            vec![entry("a.rs", ChangeKind::Modified)],
            vec![],
        ))),
    }));
    assert!(state.files.is_empty());
    assert_eq!(state.load, LoadState::Idle);
    drop(state.update(Action::Open(target(2))));
    drop(state.update(answer));
    assert!(state.viewed_after_load.is_empty());
    assert_eq!(state.load, LoadState::Loading);
}

/// Neither opening another pull request nor closing the card keeps the last
/// press from reaching GitHub.
#[tokio::test]
async fn the_last_viewed_press_is_sent_after_leaving() {
    use cosmic::iced::futures::StreamExt;
    for closed in [false, true] {
        let (_dir, mut state, api) = viewed_folder_fixture(true);
        let name = "folder/file-000.rs";
        let sending = state.update(Action::ToggleViewed(path(name)));
        drop(state.update(Action::ToggleViewed(path(name))));
        if closed {
            drop(state);
        } else {
            drop(state.update(Action::Open(target(2))));
        }
        let mut stream = iced::runtime::task::into_stream(sending).unwrap();
        while stream.next().await.is_some() {}
        assert_eq!(
            *api.viewed.lock().unwrap(),
            [(name.to_owned(), true), (name.to_owned(), false)],
            "closed: {closed}"
        );
    }
}

/// A review of its own host, whose pacing no other test changes, with a read
/// under way.
fn reading(host: &str, files: &[&str]) -> (State, Loaded) {
    let (mut state, _) = state();
    let mut target = target(1);
    target.repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let answer = loaded(
        files
            .iter()
            .map(|name| entry(name, ChangeKind::Modified))
            .collect(),
        files.iter().map(|name| remote_file(name, false)).collect(),
    );
    drop(state.update(Action::Open(target)));
    (state, answer)
}

/// Reads the review again as the timer does, and has GitHub answer `answer`.
fn read_when_due(state: &mut State, answer: Loaded) {
    let due = state.last_refresh.unwrap() + REVIEW_REFRESH_INTERVAL;
    let load = state.load_generation;
    drop(state.update(Action::RefreshIfDue(due)));
    assert_eq!(state.load_generation, load + 1, "the timed read starts");
    finish_load(state, answer);
}

/// Fetching a large repository takes longer than GitHub's own answers may.
#[test]
fn a_review_that_takes_a_while_to_load_is_waited_for() {
    let (mut state, answer) = reading("slow-review-load.invalid", &["a.rs"]);
    let started = state.load_started.unwrap();
    let load = state.load_generation;
    let first = state.cancellation.clone();
    let late = started + crate::live_read::ABANDON_AFTER + Duration::from_secs(1);
    drop(state.update(Action::RefreshIfDue(late)));
    assert_eq!(state.load, LoadState::Loading);
    assert_eq!(state.load_generation, load);
    assert!(!first.is_cancelled());
    assert!(element_texts(state.notice(false)).is_empty());
    assert_eq!(state.progress_label(), "Loading files");
    finish_load(&mut state, answer);
    assert_eq!(state.load, LoadState::Ready);
    assert_eq!(state.files.len(), 1);

    // A read from before the computer slept is replaced, and leaving ends it.
    drop(state.update(Action::Refresh));
    let load = state.load_generation;
    let asleep = state.cancellation.clone();
    state.load_started = Some(Instant::now() - crate::live_read::ABANDON_AFTER);
    drop(state.update(Action::CatchUp));
    assert!(asleep.is_cancelled());
    assert!(state.refreshing);
    assert!(state.load_generation > load);
    let left = state.cancellation.clone();
    drop(state.update(Action::Close));
    assert!(left.is_cancelled());
}

/// The next read waits its turn from the end of a slow one.
#[test]
fn a_slow_read_is_not_followed_by_another_at_once() {
    let (mut state, answer) = reading("slow-read-turn.invalid", &["a.rs"]);
    let asked = Instant::now() - 2 * REVIEW_REFRESH_INTERVAL;
    state.last_refresh = Some(asked);
    state.load_started = Some(asked);
    assert!(state.is_reading());
    finish_load(&mut state, answer);
    assert!(!state.is_reading());
    assert!(!state.review_refresh_due(Instant::now()));
    assert!(state.review_refresh_due(Instant::now() + REVIEW_REFRESH_INTERVAL));
}

/// Why a press failed goes once what it asked for is so all the same, and a
/// read that fails in the background doesn't take its place.
#[test]
fn why_a_mark_failed_goes_once_github_has_it() {
    let (mut state, answer) = reading("kept-mark-answered.invalid", &["a.rs"]);
    finish_load(&mut state, answer.clone());
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    let refused = ViewedOutcome::NotApplied("GitHub refused.".into());
    let refused = viewed_answer(&state, vec![(path("a.rs"), true, refused)]);
    drop(state.update(refused));
    let failed = state.notice.clone();
    assert!(failed.is_some());
    read_when_due(&mut state, answer.clone());
    drop(
        state.update(Action::Discussion(discussion_ui::Action::Loaded {
            generation: state.generation,
            load: state.load_generation,
            result: Err("The connection was lost.".into()),
        })),
    );
    assert_eq!(state.notice, failed);

    let mut marked = answer;
    marked.files.files = vec![remote_file("a.rs", true)];
    read_when_due(&mut state, marked);
    assert_eq!(state.notice, None);
}

/// Reads in the background don't take away why something pressed failed.
#[test]
fn why_a_press_failed_stays_until_it_is_dismissed_or_pressed_again() {
    let (mut state, answer) = reading("kept-press-notice.invalid", &["a.rs", "b.rs"]);
    finish_load(&mut state, answer.clone());

    state.report_checkout_error("No space left.".into());
    let failed = "Could not prepare PR checkout. No space left.";
    for _ in 0..2 {
        read_when_due(&mut state, answer.clone());
        assert_eq!(state.notice.as_deref(), Some(failed));
    }
    drop(state.update(Action::ToggleViewed(path("b.rs"))));
    let applied = viewed_answer(&state, vec![(path("b.rs"), true, ViewedOutcome::Applied)]);
    drop(state.update(applied));
    assert_eq!(
        state.notice.as_deref(),
        Some(failed),
        "a mark is another matter"
    );
    drop(state.update(Action::DismissNotice));
    assert!(state.notice.is_none());
    state.report_checkout_error("No space left.".into());
    drop(state.update(Action::Checkout));
    assert!(state.notice.is_none(), "it is tried again");

    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    let refused = ViewedOutcome::NotApplied("GitHub refused.".into());
    let refused = viewed_answer(&state, vec![(path("a.rs"), true, refused)]);
    drop(state.update(refused));
    read_when_due(&mut state, answer.clone());
    assert_eq!(
        state.notice.as_deref(),
        Some("Could not mark a.rs as viewed. GitHub refused.")
    );
    drop(state.update(Action::ToggleViewed(path("b.rs"))));
    assert!(state.notice.is_some(), "another file's mark");
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    assert!(state.notice.is_none(), "marked again");

    // What a read does answer goes with it.
    let unconfirmed = ViewedOutcome::Unknown("Connection lost.".into());
    let lost = viewed_answer(&state, vec![(path("a.rs"), true, unconfirmed)]);
    drop(state.update(lost));
    assert!(state.notice.is_some());
    read_when_due(&mut state, answer);
    assert!(state.notice.is_none());
}

/// The base branch moving on by itself leaves what was compared as it was.
/// Another base for the pull request can compare something else.
#[tokio::test]
async fn marks_are_sent_unless_the_changes_start_from_another_commit() {
    use cosmic::iced::futures::StreamExt;
    for (merge_base, sent) in [("c", true), ("e", false)] {
        let (_dir, mut state, api) = viewed_folder_fixture(true);
        api.context.lock().unwrap().as_mut().unwrap().base_oid = "d".repeat(40);
        *api.merge_base.lock().unwrap() = Some(merge_base.repeat(40));
        let name = "folder/file-000.rs";
        let task = state.update(Action::ToggleViewed(path(name)));
        let mut stream = iced::runtime::task::into_stream(task).unwrap();
        while let Some(action) = stream.next().await {
            if let iced::runtime::Action::Output(action) = action {
                drop(state.update(action));
            }
        }
        assert_eq!(api.viewed.lock().unwrap().len(), usize::from(sent));
        assert_eq!(state.files[0].viewed, sent);
        assert_eq!(state.files[0].sync, ViewedSync::Settled);
        assert_eq!(state.notice.is_none(), sent, "{:?}", state.notice);
    }
}

#[test]
fn marks_on_their_way_outlast_the_base_branch_moving_on_but_not_another_revision() {
    let (mut state, mut answer) = reading("moved-base-marks.invalid", &["a.rs", "b.rs"]);
    finish_load(&mut state, answer.clone());
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    drop(state.take_effects());
    let sending = state.viewed.clone();

    answer.context.base_oid = "d".repeat(40);
    answer.range.base_tip = Oid::parse("d".repeat(40)).unwrap();
    finish_load(&mut state, answer.clone());
    assert_eq!(state.viewed.id(), sending.id());
    assert!(!sending.is_cancelled());
    assert!(state.files[0].viewed);
    assert_eq!(state.files[0].sync, ViewedSync::Pending);

    answer.range.merge_base = Oid::parse("e".repeat(40)).unwrap();
    finish_load(&mut state, answer);
    assert!(sending.is_cancelled());
    assert!(!state.files[0].viewed);
    drop(state.update(Action::ViewedApplied {
        sending: sending.id(),
        number: 1,
        results: vec![(
            path("a.rs"),
            true,
            ViewedOutcome::NotApplied("It changed.".into()),
        )],
    }));
    assert_eq!(
        state.notice.as_deref(),
        Some("Could not mark a.rs as viewed. It changed."),
        "the pull request is still open, so its pane says it"
    );
    assert!(state.take_effects().is_empty());

    let mut shortfall = ViewedShortfall::default();
    shortfall.record(&ViewedOutcome::NotApplied("It changed.".into()));
    drop(state.update(Action::ViewedBatchSummary {
        sending: sending.id(),
        number: 1,
        shortfall,
        total: 2,
    }));
    assert_eq!(
        state.notice.as_deref(),
        Some("1 of 2 files could not be marked. It changed.")
    );
}

/// Nothing shows a mark of a review that was left, so the shell says that it
/// was refused, once for a whole folder.
#[test]
fn marks_refused_after_leaving_are_said() {
    let (mut state, _) = state();
    let entries = ["a.rs", "b.rs"].map(|name| entry(name, ChangeKind::Modified));
    let read = ["a.rs", "b.rs"].map(|name| remote_file(name, false));
    open_with(&mut state, loaded(entries.into(), read.into()));
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    drop(state.update(Action::ToggleViewed(path("b.rs"))));
    let sending = state.viewed.id();
    let refused = ViewedOutcome::NotApplied("GitHub refused.".into());
    // The task takes GitHub's answers before the review hears of them.
    let answers = [
        (path("a.rs"), true, ViewedOutcome::Applied),
        (path("b.rs"), true, refused.clone()),
    ];
    assert!(state.viewed.settle(&answers).is_empty());
    drop(state.update(Action::Open(target(2))));
    drop(state.take_effects());
    let answered = |name: &str, outcome| Action::ViewedApplied {
        sending,
        number: 1,
        results: vec![(path(name), true, outcome)],
    };
    drop(state.update(answered("a.rs", ViewedOutcome::Applied)));
    assert!(state.take_effects().is_empty());
    drop(state.update(answered("b.rs", refused.clone())));
    let said = "Pull request #1: Could not mark b.rs as viewed. GitHub refused.";
    assert_eq!(state.take_effects(), [Effect::Refused(said.into())]);
    assert!(state.notice.is_none(), "it isn't about the one now open");

    let mut shortfall = ViewedShortfall::default();
    shortfall.record(&refused);
    shortfall.record(&ViewedOutcome::Applied);
    let total = 2;
    drop(state.update(Action::ViewedBatchSummary {
        sending,
        number: 1,
        shortfall,
        total,
    }));
    let said = "Pull request #1: 1 of 2 files could not be marked. GitHub refused.";
    assert_eq!(state.take_effects(), [Effect::Refused(said.into())]);
}

/// A read that started before GitHub answered doesn't undo a mark made before
/// leaving, and one still on its way shows as such.
#[test]
fn a_review_opened_again_shows_the_marks_still_on_their_way() {
    let (mut state, _) = state();
    let snapshot = loaded(
        vec![
            entry("a.rs", ChangeKind::Modified),
            entry("b.rs", ChangeKind::Modified),
        ],
        vec![remote_file("a.rs", false), remote_file("b.rs", false)],
    );
    open_with(&mut state, snapshot.clone());
    drop(state.update(Action::ToggleViewed(path("a.rs"))));
    drop(state.update(Action::ToggleViewed(path("b.rs"))));
    drop(state.update(Action::Open(target(2))));
    drop(state.update(Action::Open(target(1))));
    let answer = viewed_answer(&state, vec![(path("a.rs"), true, ViewedOutcome::Applied)]);
    drop(state.update(answer));
    finish_load(&mut state, snapshot);
    let marks = |state: &State| {
        state
            .files
            .iter()
            .map(|file| (file.viewed, file.sync))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        marks(&state),
        [(true, ViewedSync::Settled), (true, ViewedSync::Pending)]
    );
    let answer = viewed_answer(
        &state,
        vec![(
            path("b.rs"),
            true,
            ViewedOutcome::NotApplied("GitHub refused.".into()),
        )],
    );
    drop(state.update(answer));
    assert_eq!(
        marks(&state),
        [(true, ViewedSync::Settled), (false, ViewedSync::Settled)]
    );
    assert!(state.notice.is_some());
}

#[test]
fn a_selected_file_that_leaves_the_range_closes_the_viewer() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    drop(state.update(Action::SelectFile(path("a.rs"))));
    drop(state.take_effects());
    drop(state.update(Action::Refresh));
    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(loaded(
            vec![entry("b.rs", ChangeKind::Modified)],
            vec![],
        ))),
    }));
    assert_eq!(state.selected, None);
    assert_eq!(state.take_effects(), vec![Effect::CloseFile]);
}

#[test]
fn closing_with_a_file_open_closes_the_viewer_too() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    drop(state.update(Action::SelectFile(path("a.rs"))));
    drop(state.take_effects());
    drop(state.update(Action::Close));
    assert_eq!(
        state.take_effects(),
        vec![Effect::CloseFile, Effect::SelectionChanged(None)]
    );
    // Already closed: nothing to tell the shell.
    drop(state.update(Action::Close));
    assert_eq!(state.take_effects(), vec![]);
}

#[test]
fn checkout_uses_the_loaded_commit_and_refuses_stale_or_offline_authority() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    state.take_effects();
    let action = state.fenced(Action::Checkout);
    drop(state.update(action.clone()));
    let effects = state.take_effects();
    let [Effect::Checkout(target)] = effects.as_slice() else {
        panic!("checkout effect");
    };
    assert_eq!(target.repository, PathBuf::from("/repo"));
    assert_eq!(target.head.as_str(), "a".repeat(40));
    assert_eq!(target.suggested_branch(), "feature");
    state.context = None;
    drop(state.update(Action::Checkout));
    assert!(state.take_effects().is_empty());
    state.authority_revision += 1;
    drop(state.update(action));
    assert!(state.take_effects().is_empty());
}

/// A refresh after the head moved re-fetches the range; a file still in
/// it is reopened against the new head so the viewer is not left on
/// the old diff.
#[test]
fn a_refresh_that_moves_the_head_reopens_the_selected_file() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]),
    );
    drop(state.update(Action::SelectFile(path("a.rs"))));
    drop(state.take_effects());

    drop(state.update(Action::Refresh));
    let unchanged = loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]);
    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(unchanged)),
    }));
    assert_eq!(state.take_effects(), vec![], "same range, nothing to redo");

    drop(state.update(Action::Refresh));
    let mut moved = loaded(vec![entry("a.rs", ChangeKind::Modified)], vec![]);
    moved.range.head = Oid::parse("d".repeat(40)).unwrap();
    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Ok(Arc::new(moved)),
    }));
    assert_eq!(state.selected, Some(path("a.rs")));
    assert!(matches!(
        &state.take_effects()[..],
        [Effect::OpenFile { path, .. }] if *path == self::path("a.rs")
    ));
}

/// A refresh that inserts a pull request above a held row shifts every
/// row down one position. The press must stay with the pull request it
/// started on rather than selecting whichever number now occupies it.
#[test]
fn refresh_cannot_move_a_held_row_press_to_another_pull_request() {
    use crate::ui_controls::accessibility_probe::headless_renderer;
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Size, mouse};

    let mut renderer = headless_renderer();
    let mut cache = Cache::new();
    let mut frame = |numbers: &[u64], event: mouse::Event| {
        let pull_requests = numbers
            .iter()
            .copied()
            .map(pull_request)
            .collect::<Vec<_>>();
        let rows = pull_requests
            .iter()
            .map(|pull_request| browser_row(pull_request, RowHolds::default(), None, false, false))
            .collect::<Vec<_>>();
        let mut ui = UserInterface::build(
            widget::column::with_children(rows).width(Length::Fixed(320.0)),
            Size::new(320.0, 400.0),
            std::mem::replace(&mut cache, Cache::new()),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Mouse(event)],
            mouse::Cursor::Available(Point::new(160.0, 10.0)),
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        cache = ui.into_cache();
        messages
    };
    let press = mouse::Event::ButtonPressed(mouse::Button::Left);
    let release = mouse::Event::ButtonReleased(mouse::Button::Left);

    assert!(frame(&[7, 9], press).is_empty());
    assert!(frame(&[8, 7, 9], release).is_empty());
    assert!(frame(&[8, 7, 9], press).is_empty());
    assert!(matches!(
        frame(&[8, 7, 9], release).as_slice(),
        [Action::Select(8)]
    ));
}

#[test]
fn the_own_list_resolves_numbers_to_targets() {
    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
        worktree: PathBuf::from("/repo"),
    })));
    assert_eq!(state.list, ListState::Loading);
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(7)],
            next_cursor: None,
        }),
    }));
    assert!(state.listed_target(8).is_none());
    drop(state.update(Action::Select(7)));
    assert_eq!(
        state
            .target
            .as_ref()
            .map(|target| target.pull_request.number),
        Some(7)
    );
    drop(state.set_source(None));
    assert!(state.target.is_none());
    assert_eq!(state.list, ListState::Idle);
}

#[test]
fn apply_repository_effects_routes_runtime_and_shell_effects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut runtime =
        crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            selected_file: None,
            reveal: None,
        });
    let (mut state, _) = state();
    let url = Url::parse("https://github.com/org/repo/pull/42").unwrap();
    let checkout = CheckoutTarget::read_only(
        dir.path().to_path_buf(),
        42,
        Oid::parse("0123456789abcdef0123456789abcdef01234567").unwrap(),
    );
    state.effects = vec![
        Effect::NextChange,
        Effect::PreviousChange,
        Effect::CloseFile,
        Effect::RevealFileDiscussion,
        Effect::RevealLine {
            side: crate::github::ReviewDiffSide::Right,
            line: 7,
        },
        Effect::ReturnKeyboard(Some(widget::Id::unique())),
        Effect::OpenUrl(url.clone()),
        Effect::Checkout(checkout.clone()),
        Effect::OpenCheckout(dir.path().to_path_buf()),
        Effect::SelectionChanged(Some(42)),
    ];

    let applied = state.apply_repository_effects(crate::model::CardId::new(), &mut runtime);
    assert!(state.take_effects().is_empty());
    assert_eq!(applied.repository_tasks.len(), 6);
    assert_eq!(applied.open_urls, vec![url]);
    assert_eq!(applied.checkout, Some(checkout));
    assert_eq!(applied.open_checkout, Some(dir.path().to_path_buf()));
    assert_eq!(applied.selection_changed, Some(Some(42)));
}

#[test]
fn resolve_action_and_apply_action_drain_review_effects_together() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut runtime =
        crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            selected_file: None,
            reveal: None,
        });
    let (mut state, _) = state();
    assert!(
        state
            .resolve_action(Action::Select(999), |_| None)
            .is_none()
    );
    let fallback_target = target(77);
    let resolved = state.resolve_action(Action::Select(77), |number| {
        (number == 77).then(|| fallback_target.clone())
    });
    assert!(matches!(resolved, Some(Action::Open(ref target)) if target.pull_request.number == 77));

    let url = Url::parse("https://github.com/org/repo/pull/77").unwrap();
    let (_task, applied) = state.apply_action(
        crate::model::CardId::new(),
        Action::OpenUrl(url.clone()),
        &mut runtime,
    );
    assert!(state.take_effects().is_empty());
    assert_eq!(applied.open_urls, vec![url]);
}

/// A step between changes in the review `state` shows in `runtime`, and what
/// was refused of it. A file it opens is read at once: `a.rs` has two changes,
/// `b.rs` none to step to, and any other one.
fn step_change(
    state: &mut State,
    runtime: &mut crate::repository_widget::RepositoryRuntime,
    forward: bool,
) -> Option<String> {
    let action = if forward {
        Action::NextChange
    } else {
        Action::PreviousChange
    };
    let before = runtime.selected_path().map(Path::to_owned);
    let (_task, applied) = state.apply_action(crate::model::CardId::new(), action, runtime);
    if runtime.selected_path() != before.as_deref() {
        assert!(
            !state.goes_past_changes(runtime, forward),
            "one still loading may have more changes"
        );
        read_changes(runtime);
    }
    applied.refused
}

fn read_changes(runtime: &mut crate::repository_widget::RepositoryRuntime) {
    let now: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    let one = now.replace("line 10\n", "was 10\n");
    let two = one.replace("line 90\n", "was 90\n");
    let was = match runtime.selected_path().and_then(Path::to_str) {
        Some("a.rs") => &two,
        Some("b.rs") => &now,
        _ => &one,
    };
    crate::repository_widget::test_support::finish_comparison(runtime, was, &now);
}

/// Past the last change of a file is the first of the next, and before its
/// first the last of the one before. A file without changes to step to is
/// stopped at, one that is hidden isn't, and nothing moves at the list's ends.
#[test]
fn a_step_past_a_files_changes_goes_to_the_next_file() {
    use crate::repository_widget::test_support::current_change;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut runtime =
        crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            selected_file: None,
            reveal: None,
        });
    let (mut state, _) = state();
    let names = ["a.rs", "b.rs", "c.rs"];
    open_with(
        &mut state,
        loaded(
            names.map(|name| entry(name, ChangeKind::Modified)).into(),
            names.map(|name| remote_file(name, false)).into(),
        ),
    );
    drop(state.take_effects());
    let card = crate::model::CardId::new();
    let _ = state.apply_action(card, Action::SelectFile(path("a.rs")), &mut runtime);
    read_changes(&mut runtime);
    for (forward, shows, change) in [
        (false, "a.rs", 0),
        (true, "a.rs", 1),
        (true, "b.rs", 0),
        (true, "c.rs", 0),
        (true, "c.rs", 0),
        (false, "b.rs", 0),
        (false, "a.rs", 1),
        (false, "a.rs", 0),
    ] {
        assert_eq!(step_change(&mut state, &mut runtime, forward), None);
        assert_eq!(state.selected, Some(path(shows)));
        assert_eq!(runtime.selected_path(), Some(Path::new(shows)));
        assert_eq!(current_change(&runtime), change, "{shows} {forward}");
    }

    state.files[1].viewed = true;
    state.hide_viewed = true;
    for shows in ["a.rs", "c.rs"] {
        step_change(&mut state, &mut runtime, true);
        assert_eq!(state.selected, Some(path(shows)));
    }
}

/// The name tells the files apart, so at the list's usual width it is whole,
/// whatever else its row has to say. The words come back where there is room.
#[test]
fn a_file_name_stays_whole_beside_its_marks() {
    let (mut state, _) = state();
    let mut file = entry("src/cache.rs", ChangeKind::Modified);
    file.added_lines = Some(9);
    file.removed_lines = Some(7);
    open_with(
        &mut state,
        loaded(
            vec![file],
            vec![crate::github::PullRequestFile {
                viewer_viewed_state: FileViewedState::Dismissed,
                ..remote_file("src/cache.rs", false)
            }],
        ),
    );
    drop(state.update(Action::SelectFile(path("src/cache.rs"))));
    let whole = texts_within(crate::ui_controls::file_label("cache.rs").into(), 900.0)[0].1;
    let shown = |state: &State, width| {
        let texts = texts_within(state.file_scrollable(false, 600.0, None), width);
        let name = texts.iter().find(|(text, _)| text == "cache.rs");
        assert!(name.unwrap().1 >= whole - 0.5, "{width}: {texts:?}");
        let says = |word: &str| texts.iter().any(|(text, _)| text == word);
        [says("Draft"), says("Updated")]
    };
    assert_eq!(shown(&state, 600.0), [false, true]);
    shown(&state, 236.0);

    let write = state.review_action(discussion_ui::Action::BeginFile("src/cache.rs".into()));
    drop(state.update(write));
    assert_eq!(state.draft_path(), Some("src/cache.rs"));
    assert_eq!(shown(&state, 600.0), [true, true]);
    assert_eq!(shown(&state, 236.0), [false, false]);
    let names = crate::ui_controls::accessibility_probe::control_bounds(
        state.file_scrollable(false, 600.0, None),
        236.0,
    );
    let says = "Review src/cache.rs, modified, 9 lines added, 7 lines removed, \
                your comment here isn't sent yet, changed since you viewed it";
    assert!(names.iter().any(|(name, _)| name == says), "{names:?}");
}

/// A list row's path seldom fits, but the file's name at its end does, beside
/// the row's line counts.
#[test]
fn a_path_shortens_before_its_row_says_less() {
    let (mut state, _) = state();
    let long = "crates/a-long-package-name/src/a_long_module/cache.rs";
    let mut file = entry(long, ChangeKind::Modified);
    file.added_lines = Some(9);
    open_with(
        &mut state,
        loaded(vec![file], vec![remote_file(long, false)]),
    );
    drop(state.update(Action::SetFileListMode(FileListMode::Flat)));
    let shown = |width| texts_within(state.file_scrollable(false, 600.0, None), width);
    let has = |texts: &[(String, f32)], word: &str| texts.iter().any(|(text, _)| text == word);
    let whole = texts_within(crate::ui_controls::file_label(long).into(), 900.0)[0].1;
    let texts = shown(300.0);
    let (_, path) = texts.iter().find(|(text, _)| text == long).unwrap();
    assert!(*path < whole, "{texts:?}");
    assert!(has(&texts, "+9"), "{texts:?}");
    let texts = shown(110.0);
    assert!(!has(&texts, "+9") && has(&texts, "M"), "{texts:?}");
}

/// The diff learns how high a comment's box is once it is on screen, and may
/// move it then, so it is scrolled to again. That is once, and not while the
/// person types.
#[test]
fn a_comments_box_is_scrolled_to_again_once_it_is_measured() {
    use crate::diff_view::DiffMode;
    use cosmic::iced::widget::text_editor;
    use discussion_ui::Action as Discussion;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut runtime =
        crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            selected_file: None,
            reveal: None,
        });
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![entry("c.rs", ChangeKind::Modified)],
            vec![remote_file("c.rs", false)],
        ),
    );
    drop(state.take_effects());
    let card = crate::model::CardId::new();
    let _ = state.apply_action(card, Action::SelectFile(path("c.rs")), &mut runtime);
    read_changes(&mut runtime);
    type Runtime = crate::repository_widget::RepositoryRuntime;
    let discuss = |state: &mut State, runtime: &mut Runtime, action| {
        let action = state.review_action(action);
        let _ = state.apply_action(card, action, runtime);
    };
    let begin = Discussion::Begin(discussion::Anchor {
        path: "c.rs".into(),
        side: crate::github::ReviewDiffSide::Right,
        start_line: 10,
        line: 10,
    });
    let mut height = 0.0;
    let mut measured = |state: &mut State, runtime: &mut Runtime, since| {
        height += 10.0;
        state.scrolled_to_at(since);
        drop(runtime.set_diff_annotation_heights(DiffMode::Inline, height, &[]));
        state.changes_read(card, runtime).units() > 0
    };
    discuss(&mut state, &mut runtime, begin);
    assert_eq!(
        state.changes_read(card, &runtime).units(),
        0,
        "nothing is measured"
    );
    // A time still to come is no time ago, however slow the test.
    let now = std::time::Instant::now() + std::time::Duration::from_secs(3600);
    assert!(measured(&mut state, &mut runtime, now));
    assert!(!measured(&mut state, &mut runtime, now), "once");

    discuss(&mut state, &mut runtime, Discussion::Preview);
    assert!(measured(&mut state, &mut runtime, now));
    discuss(&mut state, &mut runtime, Discussion::Preview);
    runtime.scrolled_by_hand();
    assert!(
        !measured(&mut state, &mut runtime, now),
        "someone scrolls on"
    );
    if let Some(long_ago) =
        std::time::Instant::now().checked_sub(std::time::Duration::from_secs(60))
    {
        discuss(&mut state, &mut runtime, Discussion::Preview);
        assert!(!measured(&mut state, &mut runtime, long_ago), "too late");
    }
    discuss(&mut state, &mut runtime, Discussion::Preview);
    let write = text_editor::Action::Edit(text_editor::Edit::Insert('?'));
    discuss(&mut state, &mut runtime, Discussion::Composer(write));
    assert!(!measured(&mut state, &mut runtime, now), "someone types");
}

/// Every key goes on from a comment that has words in it. They stay with their
/// file, and the page leads back to them.
#[test]
fn going_on_from_a_half_written_comment_leads_back_to_it() {
    use cosmic::iced::widget::text_editor;
    use discussion_ui::Action as Discussion;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut runtime =
        crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            selected_file: None,
            reveal: None,
        });
    let (mut state, _) = state();
    let names = ["c.rs", "d.rs", "e.rs"];
    open_with(
        &mut state,
        loaded(
            names.map(|name| entry(name, ChangeKind::Modified)).into(),
            names.map(|name| remote_file(name, false)).into(),
        ),
    );
    drop(state.take_effects());
    let card = crate::model::CardId::new();
    let _ = state.apply_action(card, Action::SelectFile(path("c.rs")), &mut runtime);
    read_changes(&mut runtime);
    let mut discuss = |state: &mut State, action| {
        let action = state.review_action(action);
        let _ = state.apply_action(card, action, &mut runtime);
    };
    discuss(
        &mut state,
        Discussion::Begin(discussion::Anchor {
            path: "c.rs".into(),
            side: crate::github::ReviewDiffSide::Right,
            start_line: 10,
            line: 10,
        }),
    );
    let write = text_editor::Action::Edit(text_editor::Edit::Insert('?'));
    discuss(&mut state, Discussion::Composer(write));
    let leads_back = |state: &State, runtime: &_| {
        state
            .left_draft_notice(false, state.draft_room(runtime))
            .map(element_texts)
            .is_some_and(|texts| texts[0] == "Your comment on c.rs isn’t sent yet.")
    };
    assert!(!leads_back(&state, &runtime), "it is on screen");
    assert_eq!(step_change(&mut state, &mut runtime, true), None);
    for key in [
        None,
        Some(Action::NextFile),
        Some(Action::MarkViewedAndAdvance),
    ] {
        if let Some(key) = key {
            let _ = state.apply_action(card, key, &mut runtime);
        }
        assert_eq!(state.selected, Some(path("d.rs")));
        assert_eq!(state.draft_path(), Some("c.rs"));
        assert!(leads_back(&state, &runtime));

        let back = state.review_action(Discussion::ShowComposer);
        let _ = state.apply_action(card, back, &mut runtime);
        assert_eq!(state.selected, Some(path("c.rs")));
        assert_eq!(runtime.selected_path(), Some(Path::new("c.rs")));
        assert!(!leads_back(&state, &runtime));
        // The keyboard follows once there is a box to have it.
        assert!(state.discussion.focus_waits);
        drop(state.changes_read(card, &runtime));
        assert!(state.discussion.focus_waits);
        // Until then the keyboard isn't returned to a control that would
        // keep it from the comment.
        let returned =
            |state: &mut State, runtime: &mut crate::repository_widget::RepositoryRuntime| {
                state.effects.push(Effect::ReturnKeyboard(None));
                let applied = state.apply_repository_effects(card, runtime);
                applied.repository_tasks.len()
            };
        assert_eq!(returned(&mut state, &mut runtime), 0);
        read_changes(&mut runtime);
        drop(state.changes_read(card, &runtime));
        assert!(!state.discussion.focus_waits);
        assert_eq!(returned(&mut state, &mut runtime), 1);
    }

    // The pane can go from the file without the review knowing, as to one of
    // the worktree or to none, or not be able to show the comment.
    let back = |state: &State| state.review_action(Discussion::ShowComposer);
    let leave = crate::repository_widget::RepositoryAction::BackToFiles { card };
    drop(runtime.update(leave.clone()));
    assert_eq!(runtime.selected_path(), None);
    assert_eq!(state.selected, Some(path("c.rs")));
    assert!(leads_back(&state, &runtime));
    let action = back(&state);
    let _ = state.apply_action(card, action, &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("c.rs")));
    assert!(!leads_back(&state, &runtime));

    // So it does in a review shown from the cache.
    drop(runtime.update(leave.clone()));
    let context = state.context.take();
    assert!(leads_back(&state, &runtime));
    let action = back(&state);
    let _ = state.apply_action(card, action, &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("c.rs")));
    state.context = context;

    // The answer to "Find its line again" doesn't open the file over what the
    // person went on to.
    let answer = |state: &State| {
        Action::Discussion(Discussion::Reanchored {
            generation: state.generation,
            composer_revision: state.discussion.composer_revision(),
            context: Box::new(state.context.clone().unwrap()),
            result: Ok(discussion::Anchor {
                path: "c.rs".into(),
                side: crate::github::ReviewDiffSide::Right,
                start_line: 10,
                line: 10,
            }),
            away: false,
        })
    };
    drop(runtime.update(leave));
    let action = answer(&state);
    let _ = state.apply_action(card, action, &mut runtime);
    assert_eq!(runtime.selected_path(), None);
    assert!(leads_back(&state, &runtime));
    let action = back(&state);
    let _ = state.apply_action(card, action, &mut runtime);
    drop(state.update(Action::SelectFile(path("d.rs"))));
    let _ = state.apply_repository_effects(card, &mut runtime);
    let action = answer(&state);
    let _ = state.apply_action(card, action, &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("c.rs")));

    let current = state.range.as_ref().unwrap().basis();
    let mut earlier = current.clone();
    if let DiffBasis::PullRequest { head, .. } = &mut earlier {
        *head = Oid::parse("2".repeat(40)).unwrap();
    }
    assert_ne!(earlier, current);
    for (name, basis) in [("d.rs", current), ("c.rs", earlier)] {
        drop(runtime.update(
            crate::repository_widget::RepositoryAction::OpenCommittedFile {
                card,
                path: path(name),
                old_path: None,
                basis,
            },
        ));
        assert_eq!(leads_back(&state, &runtime), name == "d.rs");
        let action = back(&state);
        let _ = state.apply_action(card, action, &mut runtime);
        assert_eq!(runtime.selected_path(), Some(Path::new("c.rs")));
        assert!(state.is_current(runtime.selected_diff_basis()), "{name}");
    }

    // Without words there is nothing to lose, or to stand in the way of a
    // comment on the next file.
    let erase = text_editor::Action::Edit(text_editor::Edit::Backspace);
    let action = state.review_action(Discussion::Composer(erase));
    let _ = state.apply_action(card, action, &mut runtime);
    let _ = state.apply_action(card, Action::NextFile, &mut runtime);
    assert_eq!(state.selected, Some(path("d.rs")));
    assert_eq!(state.draft_path(), None);
    let action = state.review_action(Discussion::Begin(discussion::Anchor {
        path: "d.rs".into(),
        side: crate::github::ReviewDiffSide::Right,
        start_line: 10,
        line: 10,
    }));
    let _ = state.apply_action(card, action, &mut runtime);
    assert_eq!(state.draft_path(), Some("d.rs"));
    read_changes(&mut runtime);
    // Its own change can come first.
    for _ in 0..2 {
        if state.selected == Some(path("d.rs")) {
            step_change(&mut state, &mut runtime, true);
        }
    }
    assert_eq!(state.selected, Some(path("e.rs")));
    assert_eq!(state.draft_path(), None);
}

/// Going back can show another file, or this one as it was: neither is what
/// the shortcut would mark.
#[test]
fn the_shortcut_marks_only_the_file_on_screen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut runtime =
        crate::repository_widget::RepositoryRuntime::new(crate::model::RepositoryView {
            project: crate::model::ProjectId::new(),
            repository: dir.path().to_path_buf(),
            worktree: dir.path().to_path_buf(),
            selected_file: None,
            reveal: None,
        });
    let card = crate::model::CardId::new();
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("a.rs", ChangeKind::Modified),
                entry("b.rs", ChangeKind::Modified),
            ],
            vec![remote_file("a.rs", false), remote_file("b.rs", false)],
        ),
    );
    drop(state.take_effects());
    let _ = state.apply_action(card, Action::SelectFile(path("a.rs")), &mut runtime);
    assert_eq!(runtime.selected_path(), Some(Path::new("a.rs")));

    drop(state.update(Action::SelectFile(path("b.rs"))));
    drop(state.take_effects());
    let _ = state.apply_action(card, Action::MarkViewedAndAdvance, &mut runtime);
    assert!(state.files.iter().all(|file| !file.viewed));
    assert_eq!(state.selected, Some(path("b.rs")));
    assert_eq!(state.notice.as_deref(), Some(NOT_UNDER_REVIEW));
    drop(runtime.update(crate::repository_widget::RepositoryAction::BackToFiles { card }));
    let _ = state.apply_action(card, Action::MarkViewedAndAdvance, &mut runtime);
    assert!(state.files.iter().all(|file| !file.viewed));
    assert_eq!(state.notice.as_deref(), Some(NO_FILE_OPEN));

    let _ = state.apply_action(card, Action::SelectFile(path("b.rs")), &mut runtime);
    assert!(state.notice.is_none(), "it is on screen again");
    let _ = state.apply_action(card, Action::MarkViewedAndAdvance, &mut runtime);
    assert!(state.files[1].viewed);
}

#[test]
fn rate_limited_review_and_list_resume_on_cooldown_expiry_and_catch_up_respects_cooldown() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ToggleCooldownApi {
        inner: ScriptedApi,
        limited: AtomicBool,
    }

    impl GitHubReviewApi for ToggleCooldownApi {
        fn review_context(
            &self,
            key: &PullRequestKey,
            cancellation: &CancellationToken,
        ) -> Result<ReviewContext, crate::github::GitHubError> {
            self.inner.review_context(key, cancellation)
        }
        fn review_refresh(
            &self,
            key: &PullRequestKey,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::ReviewRefresh, crate::github::GitHubError> {
            self.inner.review_refresh(key, cancellation)
        }
        fn review_merge_base(
            &self,
            key: &PullRequestKey,
            base: &str,
            head: &str,
            cancellation: &CancellationToken,
        ) -> Result<String, crate::github::GitHubError> {
            self.inner.review_merge_base(key, base, head, cancellation)
        }
        fn pull_request_files(
            &self,
            key: &PullRequestKey,
            cancellation: &CancellationToken,
        ) -> Result<PullRequestFiles, crate::github::GitHubError> {
            self.inner.pull_request_files(key, cancellation)
        }
        fn pull_request_file_page(
            &self,
            key: &PullRequestKey,
            after: Option<&str>,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::PullRequestFilePage, crate::github::GitHubError> {
            self.inner.pull_request_file_page(key, after, cancellation)
        }
        fn conversation(
            &self,
            key: &PullRequestKey,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::PullRequestConversation, crate::github::GitHubError> {
            self.inner.conversation(key, cancellation)
        }
        fn set_file_viewed(
            &self,
            repository: &GitHubRepoKey,
            pull_request_id: &str,
            path: &str,
            viewed: bool,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::ReviewMutationOutcome<()>, crate::github::GitHubError> {
            self.inner
                .set_file_viewed(repository, pull_request_id, path, viewed, cancellation)
        }
        fn set_files_viewed(
            &self,
            repository: &GitHubRepoKey,
            pull_request_id: &str,
            paths: &[String],
            viewed: bool,
            cancellation: &CancellationToken,
        ) -> Vec<(
            String,
            Result<crate::github::ReviewMutationOutcome<()>, crate::github::GitHubError>,
        )> {
            self.inner
                .set_files_viewed(repository, pull_request_id, paths, viewed, cancellation)
        }
        fn add_review_thread(
            &self,
            repository: &GitHubRepoKey,
            request: &crate::github::AddReviewThreadRequest,
            cancellation: &CancellationToken,
        ) -> Result<
            crate::github::ReviewMutationOutcome<crate::github::PullRequestReviewThread>,
            crate::github::GitHubError,
        > {
            self.inner
                .add_review_thread(repository, request, cancellation)
        }
        fn add_single_review_thread(
            &self,
            key: &PullRequestKey,
            commit_oid: &str,
            request: &crate::github::AddReviewThreadRequest,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::ReviewMutationOutcome<()>, crate::github::GitHubError> {
            self.inner
                .add_single_review_thread(key, commit_oid, request, cancellation)
        }
        fn start_review(
            &self,
            repository: &GitHubRepoKey,
            pull_request_id: &str,
            commit_oid: &str,
            cancellation: &CancellationToken,
        ) -> Result<
            crate::github::ReviewMutationOutcome<crate::github::PendingReview>,
            crate::github::GitHubError,
        > {
            self.inner
                .start_review(repository, pull_request_id, commit_oid, cancellation)
        }
        fn submit_review(
            &self,
            repository: &GitHubRepoKey,
            request: &crate::github::SubmitReviewRequest,
            cancellation: &CancellationToken,
        ) -> Result<
            crate::github::ReviewMutationOutcome<crate::github::SubmittedReview>,
            crate::github::GitHubError,
        > {
            self.inner.submit_review(repository, request, cancellation)
        }
        fn reply_to_thread(
            &self,
            repository: &GitHubRepoKey,
            request: &crate::github::ReplyToThreadRequest,
            cancellation: &CancellationToken,
        ) -> Result<
            crate::github::ReviewMutationOutcome<crate::github::PullRequestComment>,
            crate::github::GitHubError,
        > {
            self.inner
                .reply_to_thread(repository, request, cancellation)
        }
        fn update_comment(
            &self,
            repository: &GitHubRepoKey,
            comment_id: &str,
            body: &str,
            cancellation: &CancellationToken,
        ) -> Result<
            crate::github::ReviewMutationOutcome<crate::github::PullRequestComment>,
            crate::github::GitHubError,
        > {
            self.inner
                .update_comment(repository, comment_id, body, cancellation)
        }
        fn delete_comment(
            &self,
            repository: &GitHubRepoKey,
            comment_id: &str,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::ReviewMutationOutcome<()>, crate::github::GitHubError> {
            self.inner
                .delete_comment(repository, comment_id, cancellation)
        }
        fn discard_review(
            &self,
            repository: &GitHubRepoKey,
            review_id: &str,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::ReviewMutationOutcome<()>, crate::github::GitHubError> {
            self.inner
                .discard_review(repository, review_id, cancellation)
        }
        fn set_thread_resolved(
            &self,
            repository: &GitHubRepoKey,
            thread_id: &str,
            resolved: bool,
            cancellation: &CancellationToken,
        ) -> Result<crate::github::ReviewMutationOutcome<()>, crate::github::GitHubError> {
            self.inner
                .set_thread_resolved(repository, thread_id, resolved, cancellation)
        }
        fn list_pull_requests(
            &self,
            request: &crate::github::ListPullRequestsRequest,
            cancellation: &CancellationToken,
        ) -> Result<Vec<PullRequest>, crate::github::GitHubError> {
            self.inner.list_pull_requests(request, cancellation)
        }
        fn pull_request_page(
            &self,
            repository: &GitHubRepoKey,
            after: Option<&str>,
            cancellation: &CancellationToken,
        ) -> Result<PullRequestPage, crate::github::GitHubError> {
            self.inner
                .pull_request_page(repository, after, cancellation)
        }
        fn search_pull_requests(
            &self,
            repository: &GitHubRepoKey,
            query: &str,
            after: Option<&str>,
            cancellation: &CancellationToken,
        ) -> Result<PullRequestPage, crate::github::GitHubError> {
            self.inner
                .search_pull_requests(repository, query, after, cancellation)
        }
        fn pull_request(
            &self,
            key: &PullRequestKey,
            cancellation: &CancellationToken,
        ) -> Result<PullRequest, crate::github::GitHubError> {
            self.inner.pull_request(key, cancellation)
        }
        fn polling_ready(&self, _host: &str, _manual: bool) -> bool {
            !self.limited.load(Ordering::SeqCst)
        }
        fn polling_rate_limit(&self, _host: &str) -> Option<crate::github::polling::RateLimit> {
            self.limited.load(Ordering::SeqCst).then(|| {
                crate::github::polling::RateLimit::secondary(crate::github::polling::now() + 600)
            })
        }
        fn polling_ready_at(&self, _host: &str) -> Option<u64> {
            self.limited
                .load(Ordering::SeqCst)
                .then(|| crate::github::polling::now() + 600)
        }
    }

    let host = "pr-cooldown-resume-test.invalid";
    let repo = GitHubRepoKey::new(host, None, "o", "r").unwrap();

    // 1. Selected review: fails under rate limit, avoids requests during
    // cooldown, then resumes immediately once cooldown lifts without waiting
    // a full 30s monotonic cadence.
    let api = Arc::new(ToggleCooldownApi {
        inner: ScriptedApi::new(),
        limited: AtomicBool::new(true),
    });
    let mut state = State::new(api.clone(), RepositoryService::system("git"));
    let mut selected = target(11);
    selected.repository = repo.clone();
    state.target = Some(selected);
    state.load = LoadState::Loading;
    state.last_refresh = Some(Instant::now());

    drop(state.update(Action::Loaded {
        generation: state.generation,
        load: state.load_generation,
        result: Err("GitHub rate limit reached".into()),
    }));
    assert!(matches!(state.load, LoadState::Failed(_)));
    assert!(state.review_catch_up_owed);

    let before = state.load_generation;
    drop(state.update(Action::RefreshIfDue(Instant::now())));
    drop(state.update(Action::CatchUp));
    assert_eq!(
        state.load_generation, before,
        "no requests while rate limit is active"
    );

    // Cooldown expires: RefreshIfDue reloads immediately with < 30s elapsed.
    api.limited.store(false, Ordering::SeqCst);
    drop(state.update(Action::RefreshIfDue(Instant::now())));
    assert_eq!(
        state.load_generation,
        before + 1,
        "selected review resumes immediately after cooldown expires"
    );
    assert_eq!(state.load, LoadState::Loading);
    assert!(!state.review_catch_up_owed);

    // 2. Open PR list & search: rate-limited failures and browser_paused arm
    // catch_up_owed, avoid requests during cooldown, then resume immediately
    // once cooldown lifts; editing/clearing the search query clears
    // search_request.catch_up_owed so no undebounced search fires mid-keystroke.
    let list_api = Arc::new(ToggleCooldownApi {
        inner: ScriptedApi::new(),
        limited: AtomicBool::new(true),
    });
    let mut list_state = State::new(list_api.clone(), RepositoryService::system("git"));
    list_state.source = Some(ReviewSource {
        repository: repo.clone(),
        worktree: "/repo".into(),
    });
    list_state.list = ListState::Ready(vec![listed(1)]);
    list_state.list_request.last_refresh = Some(Instant::now());
    list_state.browser_query = "fix".into();
    list_state.search_request.last_refresh = Some(Instant::now());

    // ListLoaded / search_loaded errors while rate-limited arm catch_up_owed.
    list_state.list_request.loading = true;
    let list_gen = list_state.list_request.generation;
    drop(list_state.update(Action::ListLoaded {
        generation: list_gen,
        reader: None,
        result: Err("rate limited".into()),
    }));
    assert!(list_state.list_request.catch_up_owed);
    list_state.search_request.loading = true;
    list_state.search_request.query = "fix".into();
    list_state.search_loaded(Err("rate limited".into()), None);
    assert!(list_state.search_request.catch_up_owed);

    let gen_before = list_state.browser_generation;
    drop(list_state.update(Action::CatchUp));
    assert_eq!(
        list_state.browser_generation, gen_before,
        "CatchUp never bypasses active rate limit"
    );
    assert!(list_state.list_request.catch_up_owed);
    assert!(list_state.search_request.catch_up_owed);

    // Clearing the search query cancels search_request and clears catch_up_owed.
    drop(list_state.update(Action::BrowserQuery(String::new())));
    assert!(
        !list_state.search_request.catch_up_owed,
        "clearing search query must clear search_request.catch_up_owed"
    );

    list_api.limited.store(false, Ordering::SeqCst);
    drop(list_state.update(Action::RefreshIfDue(Instant::now())));
    assert_eq!(
        list_state.browser_generation,
        gen_before + 1,
        "open PR list resumes immediately after cooldown expires"
    );
    assert!(!list_state.list_request.catch_up_owed);

    // 3. Loaded (LoadState::Ready) review catches up immediately via Action::CatchUp
    // even when < 30s monotonic elapsed (computer wake / device reconnect).
    let ready_api = Arc::new(ToggleCooldownApi {
        inner: ScriptedApi::new(),
        limited: AtomicBool::new(false),
    });
    let mut ready_state = State::new(ready_api, RepositoryService::system("git"));
    let mut ready_target = target(15);
    ready_target.repository = repo;
    ready_state.target = Some(ready_target);
    ready_state.load = LoadState::Ready;
    ready_state.last_refresh = Some(Instant::now());
    let ready_before = ready_state.load_generation;
    drop(ready_state.update(Action::RefreshIfDue(Instant::now())));
    assert_eq!(
        ready_state.load_generation, ready_before,
        "regular tick waits for 30s cadence"
    );
    drop(ready_state.update(Action::CatchUp));
    assert_eq!(
        ready_state.load_generation,
        ready_before + 1,
        "CatchUp refreshes a LoadState::Ready review immediately past monotonic sleep"
    );
    assert!(ready_state.refreshing);
}

#[test]
fn next_refresh_at_schedules_exact_cadence_cooldown_and_abandons_stuck_reads() {
    let host = "pr-exact-deadline-test.invalid";
    let repo = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let (mut state, _) = self::state();
    state.source = Some(ReviewSource {
        repository: repo.clone(),
        worktree: "/repo".into(),
    });
    state.list = ListState::Ready(vec![listed(1)]);
    let now = Instant::now();
    let wall_now = crate::github::polling::now();
    state.list_request.last_refresh = Some(now);

    // 1. Steady state: exact 30s cadence (not 10s), stable across repeated calls.
    let first_due = state.next_refresh_at(now, wall_now).expect("cadence due");
    assert_eq!(first_due, now + REVIEW_REFRESH_INTERVAL);
    assert_eq!(
        state.next_refresh_at(now + Duration::from_millis(50), wall_now),
        Some(first_due),
        "deadline identity stays stable across unrelated updates"
    );

    // 2. Rate-limited host: sleeps straight to reset instead of waking every 10s
    // or 30s, and keeps the translated Instant stable across unrelated updates.
    let reset = wall_now + 300;
    crate::github::polling::pause(host, crate::github::polling::RateLimit::secondary(reset));
    let paused_due = state
        .next_refresh_at(now, wall_now)
        .expect("cooldown wake scheduled");
    assert!(
        paused_due >= now + Duration::from_secs(299),
        "rate-limited pane waits until reset: {paused_due:?} vs {now:?}"
    );
    assert_eq!(
        state.next_refresh_at(now + Duration::from_secs(5), wall_now + 5),
        Some(paused_due),
        "cached host-ready translation preserves subscription identity during cooldown"
    );

    // 3. Stuck browser read is abandoned after ABANDON_AFTER (30s) and shows
    // stale-age caption + "Trying again…" while retrying vs "Try again" once abandoned.
    let stuck_host = "pr-stuck-abandon-test.invalid";
    let stuck_repo = GitHubRepoKey::new(stuck_host, None, "o", "r").unwrap();
    let (mut stuck, _) = self::state();
    drop(stuck.set_source(Some(ReviewSource {
        repository: stuck_repo.clone(),
        worktree: "/repo".into(),
    })));
    assert!(stuck.list_request.loading);
    let started = stuck
        .list_request
        .started_instant
        .expect("started_instant recorded");
    assert_eq!(
        stuck.next_refresh_at(started, wall_now),
        Some(started + crate::live_read::ABANDON_AFTER)
    );
    let abandoned_at = started + crate::live_read::ABANDON_AFTER;
    let old_gen = stuck.list_request.generation;
    drop(stuck.update(Action::RefreshIfDue(abandoned_at)));
    assert!(!stuck.list_request.loading);
    assert!(matches!(stuck.list, ListState::Failed(ref msg) if msg == TIMED_OUT));
    // A late answer from the abandoned worker is ignored.
    drop(stuck.update(Action::ListLoaded {
        generation: old_gen,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(99)],
            next_cursor: None,
        }),
    }));
    assert!(matches!(stuck.list, ListState::Failed(_)));

    // Browser stale-read retry keeps stale caption and switches button to "Trying again…".
    stuck.list = ListState::Ready(vec![listed(1)]);
    stuck.list_request.read_ms = Some(crate::live_read::now_ms().saturating_sub(120_000));
    stuck.list_request.error = Some(TIMED_OUT.into());
    stuck.list_request.paused = false;
    assert!(
        browser_texts(&stuck).iter().any(|text| text == "Try again"),
        "{:?}",
        browser_texts(&stuck)
    );
    drop(stuck.update(Action::RetryBrowser));
    assert!(stuck.list_request.loading);
    let retrying_texts = browser_texts(&stuck);
    assert!(
        retrying_texts.iter().any(|text| {
            text.contains("Showing pull requests last read") && text.contains(TIMED_OUT)
        }),
        "stale caption remains visible during retry: {retrying_texts:?}"
    );
    assert!(
        retrying_texts.iter().any(|text| text == "Trying again…"),
        "retry button shows Trying again… while in flight: {retrying_texts:?}"
    );

    // 4. Typing a new BrowserQuery after an older search does NOT preempt the
    // 350ms search debounce via next_refresh_at or RefreshIfDue.
    stuck.list_request.loading = false;
    stuck.list_request.last_refresh = Some(now);
    stuck.search_request.last_refresh = Some(now - REVIEW_REFRESH_INTERVAL);
    drop(stuck.update(Action::BrowserQuery("new-query".into())));
    assert!(
        stuck.search_request.last_refresh.is_none(),
        "BrowserQuery clears stale search cadence"
    );
    let due_during_debounce = stuck.next_refresh_at(now, wall_now);
    assert_eq!(
        due_during_debounce,
        Some(now + REVIEW_REFRESH_INTERVAL),
        "next_refresh_at must not fire a past search deadline during 350ms debounce"
    );
    let gen_before_debounce_tick = stuck.browser_generation;
    drop(stuck.update(Action::RefreshIfDue(now)));
    assert_eq!(
        stuck.browser_generation, gen_before_debounce_tick,
        "RefreshIfDue must not start search before 350ms debounce finishes"
    );

    // 5. Action::CatchUp abandons a stuck pre-sleep browser read and replaces
    // it immediately instead of dropping catch_up_owed and showing TIMED_OUT.
    stuck.list_request.loading = true;
    stuck.list_request.started_instant = Some(now - crate::live_read::ABANDON_AFTER);
    stuck.list_request.error = None;
    let list_gen_before_wake = stuck.list_request.generation;
    drop(stuck.update(Action::CatchUp));
    assert!(
        stuck.list_request.generation > list_gen_before_wake,
        "CatchUp replaces a stuck pre-sleep browser read immediately"
    );
    assert!(stuck.list_request.loading);
    assert!(
        stuck.list_request.error.is_none(),
        "CatchUp does not leave a spurious TIMED_OUT banner while replacing a pre-sleep read"
    );

    // 6. Stuck review refresh is abandoned after REVIEW_LOAD_LIMIT, preserves last
    // loaded data with stale-age wording, and shows "Trying again…" while
    // refreshing vs "Try again" once abandoned.
    let (mut review, _) = self::state();
    let mut selected = target(42);
    selected.repository = stuck_repo;
    review.target = Some(selected);
    review.load = LoadState::Ready;
    review.review_read_ms = Some(crate::live_read::now_ms().saturating_sub(120_000));
    review.last_refresh = Some(now - REVIEW_REFRESH_INTERVAL);
    drop(review.update(Action::RefreshIfDue(now)));
    assert!(review.refreshing);
    let load_started = review.load_started.expect("load_started recorded");
    let old_load_gen = review.load_generation;
    assert_eq!(
        review.next_refresh_at(load_started, wall_now),
        Some(load_started + REVIEW_LOAD_LIMIT)
    );
    drop(review.update(Action::RefreshIfDue(load_started + REVIEW_LOAD_LIMIT)));
    assert!(!review.refreshing);
    assert_eq!(review.load, LoadState::Ready);
    assert_ne!(review.load_generation, old_load_gen);
    assert_eq!(review.read_error.as_deref(), Some(TIMED_OUT));
    let notice_texts = element_texts(review.notice(false));
    assert!(
        notice_texts
            .iter()
            .any(|text| text.contains("Showing this pull request last read")
                && text.contains(TIMED_OUT)),
        "{notice_texts:?}"
    );
    assert!(
        notice_texts.iter().any(|text| text == "Try again"),
        "{notice_texts:?}"
    );
    // Retrying the review keeps the stale caption and changes button to "Trying again…".
    drop(review.update(Action::Refresh));
    assert!(review.refreshing);
    let retrying_notice = element_texts(review.notice(false));
    assert!(
        retrying_notice.iter().any(|text| text == "Trying again…"),
        "{retrying_notice:?}"
    );

    // 7. Hidden file-page revalidation deferred by host budget still wakes
    // with a stable deadline instead of returning None forever or churning.
    review.refreshing = false;
    review.load_started = None;
    review.pages.loading = false;
    review.pages.error = None;
    review.pages.hidden_reread = true;
    let hidden_path = RepoPath::parse("src/a.rs").unwrap();
    review.files = vec![ReviewFile {
        entry: entry("src/a.rs", ChangeKind::Modified),
        viewed: true,
        sync: ViewedSync::Settled,
    }];
    review
        .pages
        .revalidate
        .insert(hidden_path, "cursor-1".into());
    review.hide_viewed = true;
    assert!(review.hidden_revalidation_origin().is_some());
    let deferred_wake = review
        .next_refresh_at(now, wall_now)
        .expect("deferred hidden file-page revalidation must schedule a wake");
    assert_eq!(
        review.next_refresh_at(now + Duration::from_millis(50), wall_now),
        Some(deferred_wake),
        "deferred hidden file-page wake must keep stable subscription identity"
    );
    // When the host is rate-limited, deferred hidden revalidation sleeps to host_ready.
    crate::github::polling::pause(
        stuck_host,
        crate::github::polling::RateLimit::secondary(wall_now + 180),
    );
    let paused_reval = review
        .next_refresh_at(now, wall_now)
        .expect("rate-limited hidden revalidation wakes at host_ready");
    assert!(
        paused_reval >= now + Duration::from_secs(179),
        "paused hidden revalidation sleeps until host_ready: {paused_reval:?}"
    );
    review.pages.loading = true;
    assert!(
        review.next_refresh_at(now, wall_now).is_none(),
        "in-flight file-page read does not schedule a redundant wake"
    );
}

#[test]
fn escape_clears_pull_request_browser_search_when_non_empty_and_propagates_when_empty() {
    use cosmic::iced::advanced::{
        clipboard,
        widget::{Operation, operation},
    };
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Rectangle, Size, keyboard, mouse};

    #[derive(Debug, Clone)]
    enum Out {
        Review(Action),
        Outer,
    }

    #[derive(Default)]
    struct SearchId(Option<widget::Id>);
    impl Operation for SearchId {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn text_input(
            &mut self,
            id: Option<&widget::Id>,
            _: Rectangle,
            _: &mut dyn operation::TextInput,
        ) {
            if self.0.is_none() {
                self.0 = id.cloned();
            }
        }
    }

    #[derive(Default)]
    struct Focused(Option<widget::Id>);
    impl Operation for Focused {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _: Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }

    let escape = Event::Keyboard(keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    });

    let (mut state, _) = state();
    drop(state.set_source(Some(ReviewSource {
        repository: target(1).repository,
        worktree: "/repo".into(),
    })));
    drop(state.update(Action::ListLoaded {
        generation: state.list_request.generation,
        reader: None,
        result: Ok(PullRequestPage {
            pull_requests: vec![pull_request(1)],
            next_cursor: None,
        }),
    }));
    drop(state.update(Action::BrowserQuery("fix".into())));

    fn wrap(state: &State, modal_open: bool) -> Element<'_, Out> {
        crate::interaction::focused_unclaimed_key(
            state.browser(modal_open).map(Out::Review),
            |event| crate::ui_controls::is_escape(event).then_some(Out::Outer),
        )
    }
    let size = Size::new(420.0, 600.0);
    let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();

    let cache = {
        let mut ui = UserInterface::build(wrap(&state, false), size, Cache::new(), &mut renderer);
        let mut search = SearchId::default();
        ui.operate(&renderer, &mut search);
        let search_id = search.0.expect("pull request search input");
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(search_id.clone()),
        );
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&escape),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(
                messages.as_slice(),
                [Out::Review(Action::BrowserQuery(value))] if value.is_empty()
            ),
            "{messages:?}"
        );
        let mut focused = Focused::default();
        ui.operate(&renderer, &mut focused);
        assert_eq!(focused.0, Some(search_id));
        ui.into_cache()
    };

    drop(state.update(Action::BrowserQuery(String::new())));
    {
        let mut ui = UserInterface::build(wrap(&state, false), size, cache, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&escape),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Out::Outer]),
            "empty Escape should propagate: {messages:?}"
        );
    }

    // While a modal is open, Escape must not clear the search field beneath it.
    drop(state.update(Action::BrowserQuery("fix".into())));
    {
        let mut ui = UserInterface::build(wrap(&state, true), size, Cache::new(), &mut renderer);
        let mut search = SearchId::default();
        ui.operate(&renderer, &mut search);
        let search_id = search.0.expect("pull request search input");
        ui.operate(&renderer, &mut operation::focusable::focus::<()>(search_id));
        let mut messages = Vec::new();
        let _ = ui.update(
            std::slice::from_ref(&escape),
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Out::Outer]),
            "modal_open Escape should propagate: {messages:?}"
        );
    }
}

#[test]
fn file_list_singularizes_one_unloaded_viewed_state() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("src/a.rs", ChangeKind::Modified),
                entry("src/b.rs", ChangeKind::Modified),
            ],
            vec![remote_file("src/a.rs", true), remote_file("src/b.rs", true)],
        ),
    );
    let chords = crate::shortcut_hints::EditorChords::default();

    state.files[0].sync = ViewedSync::Unknown;
    let one = element_texts(state.file_list(
        false,
        crate::repository_widget::CommentRoom::Shown,
        &chords,
    ));
    assert!(
        one.iter().any(|text| text == "1 viewed state not loaded"),
        "{one:?}"
    );
    assert!(
        !one.iter().any(|text| text.contains("1 viewed states")),
        "{one:?}"
    );

    state.files[1].sync = ViewedSync::Unknown;
    let two = element_texts(state.file_list(
        false,
        crate::repository_widget::CommentRoom::Shown,
        &chords,
    ));
    assert!(
        two.iter().any(|text| text == "2 viewed states not loaded"),
        "{two:?}"
    );
}

#[test]
fn file_tree_tallies_and_displayed_rows_are_cached_until_inputs_change() {
    let (mut state, _) = state();
    open_with(
        &mut state,
        loaded(
            vec![
                entry("src/a.rs", ChangeKind::Modified),
                entry("src/b.rs", ChangeKind::Modified),
                entry("tests/c.rs", ChangeKind::Modified),
            ],
            vec![
                remote_file("src/a.rs", false),
                remote_file("src/b.rs", false),
                remote_file("tests/c.rs", false),
            ],
        ),
    );

    let (t1, d1) = state.cached_file_tree();
    let after_first = state.file_tree_cache.borrow().builds;
    let (t2, d2) = state.cached_file_tree();
    assert_eq!(state.file_tree_cache.borrow().builds, after_first);
    assert!(Arc::ptr_eq(&t1, &t2));
    assert!(Arc::ptr_eq(&d1, &d2));

    // Marking a file viewed invalidates the cache.
    state.files[0].viewed = true;
    let (t3, _) = state.cached_file_tree();
    assert_eq!(state.file_tree_cache.borrow().builds, after_first + 1);
    assert_eq!(t3[0].viewed, 1);

    // Toggling hide_viewed invalidates the cache.
    state.hide_viewed = true;
    let (_, d4) = state.cached_file_tree();
    assert_eq!(state.file_tree_cache.borrow().builds, after_first + 2);
    assert!(d4.len() < d1.len());

    // Collapsing a folder invalidates the cache.
    state.collapsed_directories.insert(path("src"));
    let (_, d5) = state.cached_file_tree();
    assert_eq!(state.file_tree_cache.borrow().builds, after_first + 3);
    assert!(d5.len() < d4.len());
}
