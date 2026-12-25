use super::*;
use cagents::repository::ChangeArea;
use cagents_ui_kit::{
    interaction::ListStep,
    lsp::{LspDiagnostic, LspRequestId, LspStatus},
    repository_widget::{AsyncIdentity, EditorAction},
    sidebar::{ChangeGesture, ChangeGroupCommand},
};

// Kept byte-identical to the separately pinned native Find fixture by its
// offline preflight. This is tracked test data, never an external include.
const NATIVE_FIND_FIXTURE_SETTINGS: &str =
    "schema_version = 3\neditor_auto_save = false\nlanguage_servers = []\n";

#[test]
fn native_find_fixture_settings_load_and_disable_runtime_autosave() {
    use std::os::unix::fs::PermissionsExt;

    assert_eq!(settings::SETTINGS_SCHEMA_VERSION, 3);
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.toml");
    let write = |document: &str| {
        std::fs::write(&settings_path, document).unwrap();
        std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    // Valid TOML alone did not qualify the original native fixture: the
    // actual loader requires its schema header before decoding settings.
    write("editor_auto_save = false\nlanguage_servers = []\n");
    assert!(settings::load(&settings_path).is_err());
    write(NATIVE_FIND_FIXTURE_SETTINGS);
    let loaded = settings::load(&settings_path).expect("native fixture must load, not fall back");
    assert_eq!(loaded.schema_version, settings::SETTINGS_SCHEMA_VERSION);
    assert!(!loaded.editor_auto_save);
    assert!(loaded.language_servers.is_empty());

    let root = directory.path().join("document");
    std::fs::create_dir(&root).unwrap();
    let path = root.join("find.rs");
    let original = "fn target() {}\n";
    std::fs::write(&path, original).unwrap();
    let mut app = editor();
    app.settings_path = settings_path;
    app.settings = loaded;
    // The local fixture keeps preference tasks disabled; all file load
    // and edit actions below use the actual Ceditor/runtime boundary.
    assert!(!app.settings_writable);
    let id = add(&mut app, root.to_str().unwrap(), Some("find.rs"));
    file_loaded(&mut app, id, &root, "find.rs");
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "changed".into(),
            ))),
        })),
    );
    let runtime = &mut app.tab_mut(id).unwrap().runtime;
    assert!(runtime.is_dirty());
    assert!(iced::runtime::task::into_stream(runtime.auto_save_task(id)).is_none());
    // A positive control distinguishes disabled scheduling from an editor
    // that could never schedule a save. Neither task is polled here.
    runtime.set_auto_save(true);
    assert!(iced::runtime::task::into_stream(runtime.auto_save_task(id)).is_some());
    assert_eq!(std::fs::read_to_string(path).unwrap(), original);
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn git_fixture() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    init_git_fixture(directory.path());
    directory
}

/// A repository with one committed file at `root`. A test that discards
/// untracked files must place `root` beneath its own temporary directory:
/// discard keeps them in the nearest usable ancestor on the same
/// filesystem, which for a bare temporary directory is the shared /tmp,
/// where they outlive the test.
fn init_git_fixture(root: &Path) {
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    git(root, &["config", "commit.gpgsign", "false"]);
    git(
        root,
        &[
            "config",
            "core.hooksPath",
            root.join("hooks").to_str().unwrap(),
        ],
    );
    std::fs::write(root.join("tracked.txt"), "original\n").unwrap();
    git(root, &["add", "tracked.txt"]);
    git(root, &["commit", "-m", "Initial"]);
}

#[test]
fn pr_checkout_confirms_a_pinned_commit_and_keeps_the_original_worktree() {
    use cagents_ui_kit::pull_request_review::CheckoutTarget;
    let repository = git_fixture();
    let root = repository.path();
    let data = tempfile::tempdir().unwrap();
    let destination = data.path().join("checkouts/review");
    let original = git(root, &["rev-parse", "HEAD"]);
    let mut app = editor();
    app.settings_path = data.path().join("editor/settings.toml");
    let task = app.load_checkout_journal();
    run_tasks(&mut app, task);
    assert!(app.checkout_journal.is_some(), "{:?}", app.notice);
    app.begin_checkout(CheckoutTarget::read_only(
        root.to_path_buf(),
        17,
        cagents::repository::Oid::parse(&original).unwrap(),
    ));
    drop(app.update(Message::Checkout(checkout::Action::Destination(
        destination.display().to_string(),
    ))));
    let task = app.update(Message::Checkout(checkout::Action::Resolve));
    run_tasks(&mut app, task);
    assert!(!destination.exists(), "confirmation is read-only");
    std::fs::write(root.join("tracked.txt"), "new head\n").unwrap();
    git(root, &["commit", "-am", "Move main after confirmation"]);
    let moved = git(root, &["rev-parse", "HEAD"]);
    let task = app.update(Message::Checkout(checkout::Action::Create));
    run_tasks(&mut app, task);
    assert_eq!(git(&destination, &["rev-parse", "HEAD"]), original);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), moved);
    assert_eq!(
        std::fs::read_to_string(destination.join("tracked.txt")).unwrap(),
        "original\n"
    );
    let task = app.update(Message::Checkout(checkout::Action::Create));
    run_tasks(&mut app, task);
    assert_eq!(git(&destination, &["rev-parse", "HEAD"]), original);
    // A crash can lose the completion UI after Git and the durable journal
    // have committed. Reopening exposes the existing result without replay.
    let mut reopened = editor();
    reopened.settings_path = app.settings_path.clone();
    let task = reopened.load_checkout_journal();
    run_tasks(&mut reopened, task);
    let report = reopened
        .checkout_history
        .iter()
        .find(|r| {
            r.state == cagents::repository::WorktreeOperationState::Created
                && r.request
                    .as_ref()
                    .is_some_and(|r| r.destination == destination)
        })
        .expect("completed checkout survives restart");
    let id = report.operation_id;
    drop(reopened.update(Message::Checkout(checkout::Action::History)));
    assert!(reopened.checkout_history_open);
    let task = reopened.update(Message::Checkout(checkout::Action::OpenRecorded(id)));
    run_tasks(&mut reopened, task);
    assert!(!reopened.checkout_history_open);
    assert!(
        reopened
            .tabs
            .iter()
            .any(|tab| tab.runtime.descriptor.worktree == destination)
    );
    assert_eq!(git(&destination, &["rev-parse", "HEAD"]), original);
}

// Like the shared checkout fixtures, isolate before Git/App state or a
// native operation lease exists. CLOEXEC does not stop a parallel fork
// from briefly inheriting that lease before its exec.
fn isolated_checkout_fixture_case(case: &str) -> bool {
    use cagents::repository::{CommandSpec, ProcessExecutor, SystemProcessExecutor};
    use std::os::unix::fs::PermissionsExt;
    if std::env::var("CAGENTS_CEDITOR_CHECKOUT_CASE").as_deref() == Ok(case) {
        assert!(
            std::env::vars_os().all(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_")),
            "the owning child must precede ambient Git configuration capture"
        );
        for marker in ["XDG_RUNTIME_DIR", "XDG_DATA_HOME"] {
            let path = std::env::var_os(marker).expect("owned checkout fixture directory");
            let metadata = std::fs::metadata(path).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        }
        return false;
    }
    let private = || {
        tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap()
    };
    let runtime = private();
    let data = private();
    let mut command = CommandSpec::new(std::env::current_exe().unwrap())
        .args([
            case,
            "--exact",
            "--nocapture",
            "--test-threads=1",
            "--color=never",
        ])
        .env("CAGENTS_CEDITOR_CHECKOUT_CASE", case)
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("XDG_DATA_HOME", data.path())
        .timeout(Duration::from_secs(90))
        .output_limits(1024 * 1024, 1024 * 1024);
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command = command.env_remove(name);
        }
    }
    let (success, stdout, stderr, status) =
        match SystemProcessExecutor.execute(&command, &CancellationToken::default()) {
            Ok(output) => (
                output.success,
                output.stdout,
                output.stderr,
                format!("exit {:?}, signal {:?}", output.exit_code, output.signal),
            ),
            Err(failure) => (
                false,
                failure.stdout,
                failure.stderr,
                format!("{:?}: {}", failure.kind, failure.message),
            ),
        };
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    assert!(success, "owning case {case}: {status}\n{stdout}\n{stderr}");
    assert!(
        stdout
            .lines()
            .any(|line| line.contains(&format!("test {case} ... ok"))),
        "actual named owning test did not pass: {stdout}\n{stderr}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed;")),
        "exact selector must run one owning case: {stdout}\n{stderr}"
    );
    print!("{stdout}");
    eprint!("{stderr}");
    true
}

#[test]
fn ceditor_checkout_rejects_inflight_same_head_review_identity_changes() {
    if isolated_checkout_fixture_case(
        "app::tests::ceditor_checkout_rejects_inflight_same_head_review_identity_changes",
    ) {
        return;
    }
    use cagents::{
        github::{GitHubRepoKey, PullRequestKey},
        repository::{
            ExistingPrCheckoutRequest, Oid, PrCheckoutTracking, PullRequestRange,
            ValidatedBranchName, ValidatedRefName,
        },
    };
    let directory = git_fixture();
    let root = directory.path().canonicalize().unwrap();
    git(
        &root,
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
    let head = Oid::parse(git(&root, &["rev-parse", "HEAD"])).unwrap();
    let repository = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
    let pr: cagents::github::PullRequest = serde_json::from_value(serde_json::json!({
        "id":"PR_7", "number":7, "title":"Change", "state":"OPEN",
        "headRefName":"main", "headRefOid":head.as_str(), "baseRefName":"main",
        "headRepository":{"name":"r"}, "headRepositoryOwner":{"login":"o"},
        "updatedAt":"2026-01-01T00:00:00Z", "url":"https://github.com/o/r/pull/7"
    }))
    .unwrap();
    let target = pull_request_review::CheckoutTarget {
        repository: root.clone(),
        number: 7,
        head: head.clone(),
        pull_request: Some(PullRequestKey::new(repository.clone(), 7).unwrap()),
        head_ref_name: "main".into(),
        head_repository: Some(repository.clone()),
    };
    let loaded = pull_request_review::Loaded {
        pull_request: pr.clone(),
        context: cagents::github::ReviewContext {
            pull_request_id: "PR_7".into(),
            head_oid: head.as_str().into(),
            base_oid: head.as_str().into(),
            viewer: "fixture".into(),
            viewer_is_author: false,
            pending: None,
        },
        files: Default::default(),
        next_file_cursor: None,
        range: PullRequestRange {
            number: 7,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            head_mirror: ValidatedRefName::parse("refs/cagents/pull/7/head").unwrap(),
            base_mirror: ValidatedRefName::parse("refs/cagents/pull/7/base").unwrap(),
            head: head.clone(),
            base_tip: head.clone(),
            merge_base: head.clone(),
        },
        entries: Vec::new(),
        discussion_stamp: None,
        merging: None,
    };
    let service = RepositoryService::system("git");
    let plan = service
        .prepare_existing_pr_checkout(
            &ExistingPrCheckoutRequest {
                repository: root.clone(),
                worktree: root.clone(),
                branch: ValidatedBranchName::parse("main").unwrap(),
                head_repository: repository.clone(),
                head_branch: ValidatedBranchName::parse("main").unwrap(),
                head_branch_deleted: false,
                expected_head: head.clone(),
                remote: "origin".into(),
                tracking: PrCheckoutTracking::ReadOnly,
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(
        plan.disposition(),
        cagents::repository::PrCheckoutDisposition::AlreadyCurrent
    );
    // Only GitHub preparation is replaced: the backend plan/receipt and all
    // owning-tab Loaded/confirm/open reducers below are their real paths.
    let mut prepared = pull_request_review::checkout::prepare(
        &pull_request_review::CheckoutTarget::read_only(root.clone(), 7, head.clone()),
        &CancellationToken::new(),
    )
    .unwrap();
    prepared.reconciliation = Some(plan.clone());
    prepared.existing_worktree = Some(root.clone());
    for changed_source in [false, true] {
        for phase in 0..5 {
            let mut app = editor();
            let card = add(&mut app, root.to_str().unwrap(), None);
            app.tab_mut(card).unwrap().review = pull_request_review::State::new(
                Arc::new(GitHubService::system("gh")),
                RepositoryService::system("git"),
            );
            let owner = pull_request_review::ReviewTarget {
                repository: repository.clone(),
                worktree: root.clone(),
                pull_request: Arc::new(pr.clone()),
            };
            drop(app.update(Message::PullRequestReview(
                card,
                pull_request_review::Action::Open(owner),
            )));
            let generation = app.tab(card).unwrap().review.selection_generation();
            drop(app.update(Message::PullRequestReview(
                card,
                pull_request_review::Action::Loaded {
                    generation,
                    load: 1,
                    result: Ok(Arc::new(loaded.clone())),
                },
            )));
            if phase == 3 {
                // This refresh is already in flight before the checkout modal.
                drop(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::Refresh,
                )));
            }
            app.begin_review_checkout(card, target.clone());
            let id = app
                .checkout_dialog
                .as_ref()
                .unwrap()
                .operation_id_for_test();
            let mut pending = None;
            let mut pending_ticket = None;
            if phase != 3 {
                // Deliver Prepared(ReconcileExisting) so ceditor closes the modal
                // and delegates the existing-checkout offer to tab.review.
                drop(app.update(Message::Checkout(checkout::Action::Prepared(
                    id,
                    Ok(Box::new(prepared.clone())),
                ))));
                assert!(
                    app.checkout_dialog.is_none(),
                    "existing-checkout preparation must hand off to inline review offer"
                );
                assert!(app.tab(card).unwrap().review.existing_checkout_offered());
            }
            if phase == 1 {
                pending = Some(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::ExistingCheckout(
                        pull_request_review::checkout_ui::Action::Confirm,
                    ),
                )));
            }
            if phase == 2 {
                let task = app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::ExistingCheckout(
                        pull_request_review::checkout_ui::Action::Confirm,
                    ),
                ));
                run_tasks(&mut app, task);
                assert_eq!(
                    app.tab(card)
                        .unwrap()
                        .review
                        .existing_checkout_completed()
                        .map(|receipt| receipt.path()),
                    Some(root.as_path()),
                    "phase={phase}, changed_source={changed_source}, error={:?}",
                    app.tab(card).unwrap().review.existing_checkout_error(),
                );
            }
            let completed_receipt = if phase == 4 {
                pending_ticket = Some(
                    app.tab_mut(card)
                        .unwrap()
                        .review
                        .fixture_existing_checkout_pending(),
                );
                Some(
                    service
                        .reconcile_existing_pr_checkout(&plan, &CancellationToken::new())
                        .unwrap(),
                )
            } else {
                None
            };
            if phase != 3 {
                // A review refresh starts while the offer/reconciliation is active.
                drop(app.update(Message::PullRequestReview(
                    card,
                    pull_request_review::Action::Refresh,
                )));
            }
            let token = if phase == 3 {
                None
            } else {
                app.tab(card)
                    .unwrap()
                    .review
                    .existing_checkout_cancellation()
            };
            let mut refreshed = loaded.clone();
            if changed_source {
                refreshed
                    .pull_request
                    .head_repository_owner
                    .as_mut()
                    .unwrap()
                    .login = "other".into();
            } else {
                refreshed.pull_request.head_ref_name = "renamed".into();
            }
            drop(app.update(Message::PullRequestReview(
                card,
                pull_request_review::Action::Loaded {
                    generation,
                    load: 2,
                    result: Ok(Arc::new(refreshed)),
                },
            )));
            let current = app.tab(card).unwrap().review.target().unwrap();
            assert_eq!(current.pull_request.head_ref_oid, head.as_str());
            assert!(
                if changed_source {
                    current
                        .pull_request
                        .head_repository_owner
                        .as_ref()
                        .unwrap()
                        .login
                        == "other"
                } else {
                    current.pull_request.head_ref_name == "renamed"
                },
                "in-flight Loaded must actually adopt metadata behind the review"
            );
            if let Some(token) = token {
                assert!(token.is_cancelled());
            }
            match phase {
                0 => {
                    let task = app.update(Message::PullRequestReview(
                        card,
                        pull_request_review::Action::ExistingCheckout(
                            pull_request_review::checkout_ui::Action::Confirm,
                        ),
                    ));
                    run_tasks(&mut app, task);
                }
                1 => run_tasks(&mut app, pending.take().unwrap()),
                2 => {
                    let task = app.update(Message::PullRequestReview(
                        card,
                        pull_request_review::Action::ExistingCheckout(
                            pull_request_review::checkout_ui::Action::Open,
                        ),
                    ));
                    run_tasks(&mut app, task);
                }
                3 => {
                    let task = app.update(Message::Checkout(checkout::Action::Prepared(
                        id,
                        Ok(Box::new(prepared.clone())),
                    )));
                    run_tasks(&mut app, task);
                }
                _ => {
                    let task = app.update(Message::PullRequestReview(
                        card,
                        pull_request_review::Action::ExistingCheckout(
                            pull_request_review::checkout_ui::Action::Finished {
                                generation,
                                ticket: pending_ticket.unwrap(),
                                result: Ok(completed_receipt.unwrap()),
                            },
                        ),
                    ));
                    run_tasks(&mut app, task);
                }
            }
            if phase == 3 {
                let dialog = app
                    .checkout_dialog
                    .as_ref()
                    .expect("stale Prepared must stay in dialog with an error");
                assert!(!dialog.busy());
                assert!(dialog.completed_for_test().is_none());
                assert!(dialog.error_for_test().is_some());
                assert!(!app.tab(card).unwrap().review.existing_checkout_offered());
            } else {
                let review = &app.tab(card).unwrap().review;
                assert!(review.restart_blocker().is_none());
                assert!(review.existing_checkout_completed().is_none());
                assert!(review.existing_checkout_error().is_some());
            }
            assert_eq!(app.tabs.len(), 1);
            assert_eq!(git(&root, &["rev-parse", "HEAD"]), head.as_str());
        }
    }
}

#[test]
fn ceditor_delegated_existing_checkout_blocks_close_and_dismisses_on_escape() {
    if isolated_checkout_fixture_case(
        "app::tests::ceditor_delegated_existing_checkout_blocks_close_and_dismisses_on_escape",
    ) {
        return;
    }
    let fixture = pull_request_review::checkout_ui::test_support::ExistingCheckout::new();
    let plan = fixture.plan();
    let mut app = editor();
    let card = add(&mut app, fixture.repository.to_str().unwrap(), None);
    app.tab_mut(card).unwrap().git = true;
    app.tab_mut(card).unwrap().review = pull_request_review::State::new(
        Arc::new(GitHubService::system("gh")),
        RepositoryService::system("git"),
    );
    fixture.open_review(&mut app.tab_mut(card).unwrap().review);
    app.sidebar_open = true;
    app.sidebar_panel = WorktreePanel::Files;
    app.begin_review_checkout(card, fixture.target());
    let id = app
        .checkout_dialog
        .as_ref()
        .unwrap()
        .operation_id_for_test();
    let prepared = pull_request_review::checkout::PreparedCheckout::reconciling(plan, "feature");
    drop(app.update(Message::Checkout(checkout::Action::Prepared(
        id,
        Ok(Box::new(prepared)),
    ))));
    assert!(app.checkout_dialog.is_none());
    assert!(app.tab(card).unwrap().review.existing_checkout_offered());

    // Escape does not dismiss an existing-checkout offer while the Pull requests
    // panel is hidden behind another sidebar panel.
    let escape = keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: None,
        repeat: false,
    };
    drop(app.update(Message::Key(escape.clone(), false)));
    assert!(
        app.tab(card).unwrap().review.existing_checkout_offered(),
        "Escape must not dismiss an offer on a hidden sidebar panel"
    );

    // While reconciliation is running, confirming a pending close modal,
    // closing the tab (directly or via close_or_prompt after an awaited save),
    // or closing the window is blocked without leaving `closing` stuck.
    let _ticket = app
        .tab_mut(card)
        .unwrap()
        .review
        .fixture_existing_checkout_pending();
    app.closing = Some(card);
    app.close_confirmed = false;
    drop(app.update(Message::ConfirmClose));
    assert_eq!(app.tabs.len(), 1);
    assert!(app.closing.is_none());
    assert!(!app.close_confirmed);
    assert!(app.notice.is_some());
    app.notice = None;
    drop(app.update(Message::CloseTab(card)));
    assert_eq!(app.tabs.len(), 1);
    assert!(app.notice.is_some());
    app.notice = None;
    drop(app.close_or_prompt(card));
    assert_eq!(app.tabs.len(), 1);
    assert!(app.notice.is_some());
    app.notice = None;
    drop(app.update(Message::CloseWindow));
    assert!(!app.exiting);
    assert!(app.notice.is_some());

    // Re-offer (not busy) with PullRequests panel visible: Escape dismisses it.
    let plan = fixture.plan();
    let generation = app.tab(card).unwrap().review.selection_generation();
    drop(
        app.tab_mut(card)
            .unwrap()
            .review
            .update(pull_request_review::Action::ExistingCheckout(
                pull_request_review::checkout_ui::Action::Finished {
                    generation,
                    ticket: _ticket,
                    result: Err("cancelled".into()),
                },
            )),
    );
    drop(app.tab_mut(card).unwrap().review.offer_existing_checkout(
        fixture.target(),
        plan,
        "Set upstream.".into(),
    ));
    app.sidebar_panel = WorktreePanel::PullRequests;
    assert!(app.tab(card).unwrap().review.existing_checkout_offered());
    drop(app.update(Message::Key(escape, false)));
    assert!(
        !app.tab(card).unwrap().review.existing_checkout_offered(),
        "Escape must dismiss the inline existing-checkout offer when visible"
    );
}

#[test]
fn checkout_journal_failure_remains_visible_in_the_dialog() {
    let mut app = editor();
    drop(
        app.update(Message::Checkout(checkout::Action::JournalLoaded(Err(
            "journal path is not writable".into(),
        )))),
    );
    app.begin_checkout(
        cagents_ui_kit::pull_request_review::CheckoutTarget::read_only(
            PathBuf::from("/review"),
            1,
            cagents::repository::Oid::parse("a".repeat(40)).unwrap(),
        ),
    );
    assert_eq!(
        app.checkout_error.as_deref(),
        Some("journal path is not writable")
    );
    assert!(app.checkout_view().is_some());
    assert!(app.checkout_journal.is_none());
}

/// Whether the open dialog's control named `name` is announced as
/// disabled, and its description.
fn dialog_control(app: &Editor, name: &str) -> (bool, Option<String>) {
    control_in(app.dialog().expect("a dialog is open"), name)
}

/// Whether the control named `name` in `view` is announced as disabled, and
/// its description.
fn control_in(mut view: Element<'_, Message>, name: &str) -> (bool, Option<String>) {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = cagents_ui_kit::ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(view.as_widget());
    let node = view.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 800.0)),
    );
    let nodes = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .map(|node| node.node())
        // The field's own label says the name too; the control is the
        // button.
        .find(|node| node.label() == Some(name) && format!("{:?}", node.role()) == "Button")
        .map(|node| (node.is_disabled(), node.description().map(str::to_owned)))
        .unwrap_or_else(|| panic!("no {name} control"))
}

/// Reset all settings writes the settings file, so while that file can't
/// be written it is disabled and says why, as saving a preference does.
#[test]
fn reset_all_settings_says_why_it_is_disabled_while_settings_are_unwritable() {
    let mut app = editor();
    app.settings_open = true;
    app.settings_category = SettingsCategory::General;
    assert!(!app.settings_writable);
    assert_eq!(
        dialog_control(&app, "Reset all settings"),
        (true, Some(SETTINGS_UNWRITABLE.to_owned()))
    );
    drop(app.update(Message::ResetSettings));
    assert!(!app.settings_reset_confirm);

    app.settings_writable = true;
    assert_eq!(dialog_control(&app, "Reset all settings"), (false, None));
}

/// The accessible names of the open dialog's controls.
fn dialog_names(app: &Editor) -> Vec<String> {
    use iced::advanced::{Layout, layout, mouse, widget::Tree};
    let renderer = cagents_ui_kit::ui_controls::accessibility_probe::headless_renderer();
    let mut view = app.dialog().expect("a dialog is open");
    let mut tree = Tree::new(view.as_widget());
    let node = view.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(1000.0, 800.0)),
    );
    let nodes = view
        .as_widget()
        .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| node.node().label().map(ToOwned::to_owned))
        .collect()
}

/// Each recorded worktree that can be opened has its own command, named
/// for its branch; one still being created has none.
#[test]
fn checkout_history_rows_name_the_worktree_they_open() {
    use cagents::repository::{
        BaseRevision, CreateWorktreeRequest, ValidatedBranchName, WorktreeOperationReport,
        WorktreeOperationState,
    };
    let report = |branch: &str, state| WorktreeOperationReport {
        operation_id: cagents::model::OperationId::new(),
        generation: 1,
        request: Some(CreateWorktreeRequest {
            repository: PathBuf::from("/review"),
            managed_root: PathBuf::from("/review/.worktrees"),
            managed_ignore_root: None,
            destination: PathBuf::from(format!("/review/.worktrees/{branch}")),
            branch: ValidatedBranchName::parse(branch).unwrap(),
            base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
            track: false,
            operation_id: cagents::model::OperationId::new(),
            setup_intent: None,
            resolution_warnings: Vec::new(),
            replaces_missing: false,
        }),
        state,
        outcome: None,
        detail: String::new(),
        created_at_unix_ms: 0,
    };
    let mut app = editor();
    app.checkout_history_open = true;
    app.checkout_history = vec![
        report("feature", WorktreeOperationState::Created),
        report("fix", WorktreeOperationState::Prepared),
    ];
    let names = dialog_names(&app);
    assert!(
        names.iter().any(|name| name == "Open worktree feature"),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "Open worktree fix"),
        "{names:?}"
    );
    assert!(names.iter().any(|name| name == "Close"), "{names:?}");
}

/// Reset all settings keeps its place while it asks for confirmation.
#[test]
fn reset_all_settings_asks_for_confirmation_in_place() {
    let mut app = editor();
    app.settings_open = true;
    app.settings_category = SettingsCategory::General;
    let names = dialog_names(&app);
    assert!(
        names.iter().any(|name| name == "Reset all settings"),
        "{names:?}"
    );
    app.settings_reset_confirm = true;
    let names = dialog_names(&app);
    assert!(
        names
            .iter()
            .any(|name| name == "Confirm reset all settings"),
        "{names:?}"
    );
}

/// Execute actual application tasks, including mutation completion and
/// subsequent snapshot/file refreshes, without a window or network remote.
fn run_tasks(app: &mut Editor, task: Task<Message>) {
    run_tasks_observing(app, task, |_| {});
}

/// Runs `task` and everything it leads to, showing `observe` each
/// message before the editor handles it.
fn run_tasks_observing(app: &mut Editor, task: Task<Message>, mut observe: impl FnMut(&Message)) {
    use cosmic::iced::futures::StreamExt;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut pending = vec![task];
            while let Some(task) = pending.pop() {
                if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                    while let Some(action) = stream.next().await {
                        if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                        {
                            observe(&message);
                            pending.push(app.update(message));
                        }
                    }
                }
            }
        });
}

fn open_real_git(app: &mut Editor, root: &Path, file: Option<&str>) -> CardId {
    let snapshot = RepositoryService::system("git")
        .snapshot(root, &CancellationToken::default())
        .unwrap();
    let task = app.add(
        Opened {
            root: root.to_path_buf(),
            file: file.map(PathBuf::from),
            snapshot: Some(Arc::new(snapshot)),
            language: None,
            symlinks: Vec::new(),
        },
        true,
    );
    run_tasks(app, task);
    app.active.unwrap()
}

/// A palette change drops the comparison styled the old way; the
/// handler must request it again, or Diff reads "Nothing to compare".
#[test]
fn a_syntax_theme_change_requests_the_diff_on_screen_again() {
    let directory = git_fixture();
    let root = directory.path();
    std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
    let mut app = editor();
    let id = open_real_git(&mut app, root, Some("tracked.txt"));
    let task = app.update(Message::Repository(RepositoryAction::ApplySourceSurface {
        card: id,
        diff: true,
    }));
    run_tasks(&mut app, task);
    assert!(app.tab(id).unwrap().runtime.shows_diff());

    let requests = |app: &mut Editor, message| {
        let task = app.update(message);
        let mut requested = false;
        run_tasks_observing(app, task, |message| {
            requested |= matches!(
                message,
                Message::Repository(
                    RepositoryAction::DiffLoaded { .. }
                        | RepositoryAction::WorkingDiffLoaded { .. }
                )
            );
        });
        requested
    };
    assert!(
        requests(
            &mut app,
            Message::SyntaxTheme(cagents::settings::EditorSyntaxTheme::Mocha)
        ),
        "the recoloured comparison is requested again"
    );
    // Under Match app, a named app theme's palette colours code, so
    // switching to one recolours the comparison too.
    requests(
        &mut app,
        Message::SyntaxTheme(cagents::settings::EditorSyntaxTheme::Auto),
    );
    assert!(
        requests(&mut app, Message::Theme(AppTheme::Dracula)),
        "a named app theme recolours code under Match app"
    );
}

fn sidebar_action(app: &mut Editor, action: SidebarAction) {
    let task = app.update(Message::Sidebar(action));
    run_tasks(app, task);
}

#[test]
fn a_command_on_several_files_reaches_git() {
    let directory = git_fixture();
    let root = directory.path();
    std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
    std::fs::write(root.join("new.txt"), "new\n").unwrap();
    let mut app = editor();
    let id = open_real_git(&mut app, root, None);
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let staged = || git(root, &["diff", "--cached", "--name-only"]);
    let group = |area, command| SidebarAction::ChangeGroup {
        key: key.clone(),
        area,
        command,
    };

    sidebar_action(
        &mut app,
        group(ChangeArea::Unstaged, ChangeGroupCommand::Stage),
    );
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(staged(), "tracked.txt");
    sidebar_action(
        &mut app,
        group(ChangeArea::Staged, ChangeGroupCommand::Unstage),
    );
    assert_eq!(staged(), "");

    for (area, path) in [
        (ChangeArea::Unstaged, "tracked.txt"),
        (ChangeArea::Untracked, "new.txt"),
    ] {
        sidebar_action(
            &mut app,
            SidebarAction::SelectChanges {
                key: key.clone(),
                area,
                path: RepoPath::parse(path).unwrap(),
                gesture: ChangeGesture::Toggle,
                open: None,
            },
        );
    }
    sidebar_action(
        &mut app,
        SidebarAction::ChangePicked {
            key: key.clone(),
            command: ChangeGroupCommand::Stage,
        },
    );
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(staged(), "new.txt\ntracked.txt");
}

#[test]
fn git_actions_commit_publish_and_push_through_the_sidebar() {
    let directory = git_fixture();
    let root = directory.path();
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--bare"]);
    git(
        root,
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    let mut app = editor();
    let id = open_real_git(&mut app, root, None);
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    sidebar_action(
        &mut app,
        SidebarAction::CommitMessageChanged {
            key: key.clone(),
            message: "Keep my message".into(),
        },
    );
    sidebar_action(
        &mut app,
        SidebarAction::Commit {
            key: key.clone(),
            message: "Keep my message".into(),
            amend: false,
        },
    );
    assert!(app.notices_text().unwrap().contains("Couldn't commit."));
    assert_eq!(
        app.tab(id).unwrap().navigation.commit_message(),
        "Keep my message"
    );

    std::fs::write(root.join("tracked.txt"), "committed\n").unwrap();
    sidebar_action(
        &mut app,
        SidebarAction::Stage {
            key: key.clone(),
            selection: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
        },
    );
    let task = app.update(Message::Sidebar(SidebarAction::Commit {
        key: key.clone(),
        message: "Keep my message".into(),
        amend: false,
    }));
    assert!(app.tab(id).unwrap().mutation.is_some());
    assert!(
        app.tab(id)
            .unwrap()
            .sidebar
            .source_control
            .as_ref()
            .unwrap()
            .busy()
    );
    run_tasks(&mut app, task);
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(git(root, &["log", "-1", "--format=%s"]), "Keep my message");
    assert!(app.tab(id).unwrap().navigation.commit_message().is_empty());
    assert!(app.tab(id).unwrap().mutation.is_none());

    let made = git(root, &["rev-parse", "HEAD"]);
    sidebar_action(
        &mut app,
        SidebarAction::AmendChanged {
            key: key.clone(),
            amend: true,
        },
    );
    assert_eq!(
        app.tab(id).unwrap().navigation.commit_message(),
        "Keep my message",
        "amending starts from the last commit's message"
    );
    sidebar_action(
        &mut app,
        SidebarAction::CommitMessageChanged {
            key: key.clone(),
            message: "Reworded".into(),
        },
    );
    sidebar_action(
        &mut app,
        SidebarAction::Commit {
            key: key.clone(),
            message: "Reworded".into(),
            amend: true,
        },
    );
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(
        git(root, &["log", "--format=%s"]),
        "Reworded\nInitial",
        "the last commit is replaced, not added to"
    );
    assert_ne!(git(root, &["rev-parse", "HEAD"]), made);
    assert!(app.tab(id).unwrap().navigation.commit_message().is_empty());

    let branch = cagents::repository::ValidatedBranchName::parse("main").unwrap();
    sidebar_action(
        &mut app,
        SidebarAction::OpenPublish {
            key: key.clone(),
            branch: branch.clone(),
            remotes: vec!["origin".into()],
        },
    );
    let publish = app
        .tab(id)
        .unwrap()
        .navigation
        .publish_draft()
        .unwrap()
        .push_action()
        .unwrap();
    sidebar_action(&mut app, publish);
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(
        git(remote.path(), &["rev-parse", "refs/heads/main"]),
        git(root, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(root, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/main"
    );

    std::fs::write(root.join("tracked.txt"), "pushed again\n").unwrap();
    sidebar_action(
        &mut app,
        SidebarAction::Stage {
            key: key.clone(),
            selection: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
        },
    );
    sidebar_action(
        &mut app,
        SidebarAction::Commit {
            key: key.clone(),
            message: "Second".into(),
            amend: false,
        },
    );
    let target = app
        .tab(id)
        .unwrap()
        .sidebar
        .source_control
        .as_ref()
        .unwrap()
        .upstream
        .clone()
        .unwrap();
    sidebar_action(
        &mut app,
        SidebarAction::Push {
            key,
            branch,
            target,
        },
    );
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(
        git(remote.path(), &["rev-parse", "refs/heads/main"]),
        git(root, &["rev-parse", "HEAD"])
    );
}

#[test]
fn git_actions_discard_requires_the_mounted_confirmation_and_escape_cancels() {
    let directory = tempfile::tempdir().unwrap();
    let root = &directory.path().join("checkout");
    std::fs::create_dir(root).unwrap();
    init_git_fixture(root);
    std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
    std::fs::write(root.join("new.txt"), "untracked\n").unwrap();
    let mut app = editor();
    let id = open_real_git(&mut app, root, None);
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let request = cagents::repository::DiscardRequest {
        worktree: root.to_path_buf(),
        tracked: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
        untracked: vec![RepoPath::parse("new.txt").unwrap()],
        confirmed: false,
    };
    sidebar_action(
        &mut app,
        SidebarAction::ConfirmDiscard {
            key: key.clone(),
            request: cagents::repository::DiscardRequest {
                confirmed: true,
                ..request.clone()
            },
        },
    );
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "changed\n"
    );
    sidebar_action(
        &mut app,
        SidebarAction::RequestDiscard {
            key: key.clone(),
            request: request.clone(),
        },
    );
    assert!(app.modal_open());
    assert!(app.dialog().is_some());
    drop(app.update(Message::NewTab));
    drop(app.update(Message::Settings));
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.settings_open);
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(!app.modal_open());
    assert!(root.join("new.txt").exists());

    sidebar_action(&mut app, SidebarAction::RequestDiscard { key, request });
    let confirm = app.pending_discard().unwrap().confirm_action();
    sidebar_action(&mut app, confirm);
    assert!(!app.modal_open());
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "original\n"
    );
    assert!(!root.join("new.txt").exists());
    assert!(
        !app.tab(id)
            .unwrap()
            .sidebar
            .source_control
            .as_ref()
            .unwrap()
            .has_changes()
    );
}

#[test]
fn git_actions_reject_stale_keys_and_dirty_buffers_in_other_tabs() {
    let directory = git_fixture();
    let root = directory.path();
    let mut app = editor();
    app.settings.editor_auto_save = false;
    let dirty = open_real_git(&mut app, root, Some("tracked.txt"));
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: dirty,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "unsaved".into(),
            ))),
        })),
    );
    assert!(app.tab(dirty).unwrap().runtime.is_dirty());
    let other = open_real_git(&mut app, root, None);
    assert_ne!(dirty, other);
    let stale = app
        .tab(dirty)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let key = app
        .tab(other)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    sidebar_action(
        &mut app,
        SidebarAction::CommitMessageChanged {
            key: stale,
            message: "wrong tab".into(),
        },
    );
    assert!(
        app.tab(other)
            .unwrap()
            .navigation
            .commit_message()
            .is_empty()
    );
    sidebar_action(
        &mut app,
        SidebarAction::Commit {
            key,
            message: "blocked".into(),
            amend: false,
        },
    );
    assert!(app.notices_text().unwrap().contains("Save open files"));
    assert!(app.tabs.iter().all(|tab| tab.mutation.is_none()));
    assert_eq!(git(root, &["log", "-1", "--format=%s"]), "Initial");
    assert!(app.tab(dirty).unwrap().runtime.is_dirty());
    let key = app
        .tab(other)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    sidebar_action(
        &mut app,
        SidebarAction::RequestDiscard {
            key,
            request: cagents::repository::DiscardRequest {
                worktree: root.to_path_buf(),
                tracked: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
                untracked: Vec::new(),
                confirmed: false,
            },
        },
    );
    let confirm = app.pending_discard().unwrap().confirm_action();
    sidebar_action(&mut app, confirm);
    assert!(app.notices_text().unwrap().contains("Save open files"));
    assert!(app.tab(dirty).unwrap().runtime.is_dirty());
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).unwrap(),
        "original\n"
    );
}

#[test]
fn git_actions_discard_serializes_sibling_tabs_and_refreshes_their_buffers() {
    let directory = git_fixture();
    let root = directory.path();
    std::fs::write(root.join("tracked.txt"), "changed\n").unwrap();
    let mut app = editor();
    app.settings.editor_auto_save = false;
    let file = open_real_git(&mut app, root, Some("tracked.txt"));
    let folder = open_real_git(&mut app, root, None);
    let key = app
        .tab(folder)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    sidebar_action(
        &mut app,
        SidebarAction::RequestDiscard {
            key: key.clone(),
            request: cagents::repository::DiscardRequest {
                worktree: root.to_path_buf(),
                tracked: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
                untracked: Vec::new(),
                confirmed: false,
            },
        },
    );
    let confirm = app.pending_discard().unwrap().confirm_action();
    let task = app.update(Message::Sidebar(confirm));
    assert!(
        app.tabs
            .iter()
            .all(|tab| tab.mutation == Some(MutationKind::Discard))
    );
    let racing_edit = |app: &mut Editor| {
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: file,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("racing edit".into()),
                )),
            })),
        );
        assert!(!app.tab(file).unwrap().runtime.is_dirty());
    };
    racing_edit(&mut app);
    sidebar_action(
        &mut app,
        SidebarAction::Stage {
            key: key.clone(),
            selection: vec![PathSelection::new(RepoPath::parse("tracked.txt").unwrap())],
        },
    );
    assert!(
        app.notices_text()
            .as_deref()
            .unwrap()
            .contains("pending Git operations")
    );
    let arriving = open_real_git(&mut app, root, None);
    assert_eq!(
        app.tab(arriving).unwrap().mutation,
        Some(MutationKind::Discard)
    );
    run_tasks(&mut app, task);
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert!(app.tabs.iter().all(|tab| tab.mutation.is_none()));
    assert_eq!(
        app.tab(file).unwrap().runtime.editor_text().as_deref(),
        Some("original\n")
    );
    assert!(
        app.tabs
            .iter()
            .all(|tab| !tab.sidebar.source_control.as_ref().unwrap().has_changes())
    );

    // Undoing it writes the file too.
    app.active = Some(folder);
    let undo = SidebarAction::UndoDiscard { key: key.clone() };
    let task = app.update(Message::Sidebar(undo));
    assert!(
        app.tabs
            .iter()
            .all(|tab| tab.mutation == Some(MutationKind::RestoreDiscarded))
    );
    racing_edit(&mut app);
    run_tasks(&mut app, task);
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert_eq!(
        app.tab(file).unwrap().runtime.editor_text().as_deref(),
        Some("changed\n")
    );
    let offered = &app.tab(folder).unwrap().navigation;
    assert!(offered.discard_undo(&key).is_none());
}

#[test]
fn marks_refused_after_their_tab_closed_are_said() {
    let mut app = editor();
    app.notice = Some("a.txt couldn't be saved.".into());
    let refused = pull_request_review::ViewedOutcome::NotApplied("GitHub refused.".into());
    drop(app.update(Message::PullRequestReview(
        CardId::new(),
        pull_request_review::Action::ViewedApplied {
            sending: 1,
            number: 7,
            results: vec![(
                cagents::repository::RepoPath::parse("a.rs").unwrap(),
                true,
                refused,
            )],
        },
    )));
    assert_eq!(
        app.notice.as_deref(),
        Some(
            "a.txt couldn't be saved.\n\
             Pull request #7: Could not mark a.rs as viewed. GitHub refused."
        ),
        "a notice nobody has read stays beside it"
    );
}

fn editor() -> Editor {
    Editor {
        core: Core::default(),
        tabs: Vec::new(),
        review_requests: Default::default(),
        notifications: Default::default(),
        active: None,
        selection_epoch: 0,
        settings: AppSettings::default(),
        shortcuts: crate::preferences::EditorShortcuts::default(),
        shortcut_draft: crate::preferences::EditorShortcuts::default(),
        settings_category: SettingsCategory::Editing,
        settings_search: String::new(),
        line_height_draft: AppSettings::default().terminal_line_height.to_string(),
        window_size: iced::Size::new(1200.0, 900.0),
        window_normal_size: DEFAULT_WINDOW_SIZE,
        window_maximized: false,
        chrome: Default::default(),
        history: History::default(),
        tab_history: cagents_ui_kit::tab_history::TabHistory::default(),
        closed_tabs: tabs::ClosedTabs::default(),
        last_tab: launched::LastTab::default(),
        settings_reset_confirm: false,
        settings_path: PathBuf::new(),
        settings_open: false,
        quick_open: None,
        settings_writable: false,
        quick_open_generation: 0,
        notice: None,
        sourced_notices: BTreeMap::new(),
        clipboard_read_failed: false,
        clipboard_copy: 0,
        notices_open: false,
        notices_answer: false,
        typed_since_asking: false,
        file_dialog: None,
        checkout_dialog: None,
        checkout_journal: None,
        checkout_history: Vec::new(),
        checkout_history_open: false,
        checkout_error: None,
        closing: None,
        close_confirmed: false,
        close_save_error: None,
        saved_copies: Vec::new(),
        exiting: false,
        window_focused: false,
        lsp: LspManager::new(Vec::new()),
        language_server_assistance: false,
        next_document: 1,
        next_location_generation: 0,
        location_edit_epoch: 0,
        path_edit_epochs: std::collections::BTreeMap::new(),
        operation_recovery: Default::default(),
        restoring_session: false,
        saved_session: crate::preferences::Session::default(),
        // A fixture has no session file to write; a test that saves tabs
        // sets this along with its settings path.
        owns_session: false,
        launch_requests: None,
        next_launch_id: 1,
        deferred_handoffs: Vec::new(),
        in_flight_launches: HashMap::new(),
        session_settling: false,
        deferred_launches: Vec::new(),
        notes_created: HashSet::new(),
        sidebar_open: true,
        tab_moves_focus: false,
        pending_save_as: HashMap::new(),
        opening_saved_notes: HashMap::new(),
        sidebar_transition: None,
        document_tone: cagents_ui_kit::theme::DocumentToneSync::default(),
        sidebar_panel: WorktreePanel::Files,
        preference_lane: Arc::new(std::sync::Mutex::new(PreferenceLanes {
            applied: [0; PreferenceFile::COUNT],
            settings_base: AppSettings::default(),
            resets_written: 0,
            shortcuts_base: crate::preferences::EditorShortcuts::default(),
            shortcut_resets_written: 0,
        })),
        preference_generation: 0,
        shortcuts_generation: 0,
        settings_resets: 0,
        system_url_opener: cagents_ui_kit::file_manager::SystemUrlOpener::default(),
    }
}

fn character_key(character: &str, code: keyboard::key::Code) -> keyboard::Event {
    let key = keyboard::Key::Character(character.into());
    keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::CTRL,
        text: None,
        repeat: false,
    }
}

fn named_key(named: keyboard::key::Named, modifiers: keyboard::Modifiers) -> keyboard::Event {
    let key = keyboard::Key::Named(named);
    keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    }
}

/// Opens `file` from `root` into tab `id` as an editable buffer.
fn file_loaded(app: &mut Editor, id: CardId, root: &Path, file: &str) {
    files_loaded(app, id);
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: root.to_path_buf(),
                path: file.into(),
                generation: 1,
            },
            result: cagents_ui_kit::editor::load_file(
                root,
                Path::new(file),
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
    assert!(
        app.tab(id).unwrap().runtime.editor_text().is_some(),
        "the buffer for {file} never opened",
    );
}

#[test]
fn only_the_main_window_sizes_the_editor() {
    let mut app = editor();
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    let size = iced::Size::new(1_600.0, 1_000.0);
    let opened = |size| window::Event::Opened {
        size,
        position: None,
    };
    // The first size comes as Opened, later ones as Resized.
    assert_eq!(window_geometry(&opened(size)), Some((size, false)));
    assert_eq!(
        window_geometry(&window::Event::Resized(size)),
        Some((size, true))
    );
    assert_eq!(window_geometry(&window::Event::Focused), None);
    drop(app.update(Message::WindowResized(main, size, true)));
    // A text field's context menu is a popup surface with its own size.
    let popup = window::Id::unique();
    let menu = iced::Size::new(240.0, 72.0);
    for event in [opened(menu), window::Event::Resized(menu)] {
        let (size, resized) = window_geometry(&event).expect("popup geometry");
        drop(app.update(Message::WindowResized(popup, size, resized)));
    }
    assert_eq!(app.window_size, size);
}

#[test]
fn review_discovery_catches_up_only_when_the_main_window_regains_focus() {
    let mut app = editor();
    let main = window::Id::RESERVED;
    let other = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    app.window_focused = true;
    let watch = |app: &mut Editor, root: &str, repository: &str| {
        let tab = add(app, root, None);
        drop(
            app.tab_mut(tab)
                .unwrap()
                .review
                .set_source(Some(pull_request_review::ReviewSource {
                    repository: cagents::github::GitHubRepoKey::new(
                        "github.com",
                        None,
                        "owner",
                        repository,
                    )
                    .unwrap(),
                    worktree: root.into(),
                })),
        );
    };
    watch(&mut app, "/first", "first");
    for (window, focused) in [(other, false), (other, true), (main, true)] {
        drop(app.update(Message::WindowFocused(window, focused)));
        assert!(app.window_focused);
        assert_eq!(app.review_requests.snapshots().count(), 0);
    }
    drop(app.update(Message::WindowFocused(main, false)));
    assert!(!app.window_focused);
    assert_eq!(app.review_requests.snapshots().count(), 0);
    drop(app.update(Message::WindowFocused(main, true)));
    assert!(app.window_focused);
    assert_eq!(app.review_requests.snapshots().count(), 1);

    // A newly bound repository exposes a second, observable catch-up
    // pass: duplicate focus events must not start discovery again.
    watch(&mut app, "/second", "second");
    let revision = app.review_requests.revision();
    for (window, focused) in [(main, true), (other, false), (other, true)] {
        drop(app.update(Message::WindowFocused(window, focused)));
        assert_eq!(app.review_requests.revision(), revision);
        assert_eq!(app.review_requests.snapshots().count(), 1);
    }
    drop(app.update(Message::WindowFocused(main, false)));
    drop(app.update(Message::WindowFocused(main, true)));
    assert_eq!(app.review_requests.snapshots().count(), 2);
    assert_ne!(app.review_requests.revision(), revision);
}

#[test]
fn control_tab_navigates_history_and_focus_loss_commits_it() {
    let mut app = editor();
    app.core.set_main_window_id(Some(window::Id::RESERVED));
    let first = add(&mut app, "/workspace", Some("a.rs"));
    let second = add(&mut app, "/workspace", Some("b.rs"));
    let third = add(&mut app, "/workspace", Some("c.rs"));
    for id in [first, second, third] {
        drop(app.update(Message::Select(id)));
    }
    let next = || {
        Message::Key(
            named_key(keyboard::key::Named::Tab, keyboard::Modifiers::CTRL),
            false,
        )
    };
    drop(app.update(next()));
    assert_eq!(app.active, Some(second));
    drop(app.update(next()));
    assert_eq!(app.active, Some(first));
    drop(app.update(Message::Key(
        named_key(
            keyboard::key::Named::Tab,
            keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
        ),
        false,
    )));
    assert_eq!(app.active, Some(second));
    drop(app.update(Message::WindowFocused(window::Id::RESERVED, false)));
    drop(app.update(next()));
    assert_eq!(app.active, Some(third));
    app.settings_open = true;
    drop(app.update(next()));
    assert_eq!(app.active, Some(third));
}

#[test]
fn navigation_branches_after_a_new_visit_and_skips_closed_tabs() {
    let mut app = editor();
    let first = add(&mut app, "/one", None);
    let second = add(&mut app, "/two", None);
    let third = add(&mut app, "/three", None);
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(second));
    drop(app.update(Message::QuickOpen));
    assert!(app.quick_open.is_some());
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(second));
    app.quick_open = None;
    drop(app.update(Message::Navigate(Direction::Forward)));
    assert_eq!(app.active, Some(third));
    drop(app.update(Message::Navigate(Direction::Back)));
    drop(app.update(Message::Select(first)));
    drop(app.update(Message::Navigate(Direction::Forward)));
    assert_eq!(app.active, Some(first));
    drop(app.update(Message::CloseTab(first)));
    assert_eq!(app.active, Some(second));
    drop(app.update(Message::Navigate(Direction::Forward)));
    assert_eq!(app.active, Some(second));
}

#[test]
fn closing_a_background_tab_collapses_visits_on_both_sides() {
    let mut app = editor();
    let a = add(&mut app, "/a", None);
    let b = add(&mut app, "/b", None);
    let c = add(&mut app, "/c", None);
    drop(app.update(Message::Select(b)));
    let d = add(&mut app, "/d", None);
    drop(app.update(Message::CloseTab(c)));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(b));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(a));
    drop(app.update(Message::Select(b)));
    drop(app.update(Message::Select(a)));
    drop(app.update(Message::CloseTab(b)));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(a));
    assert!(app.tab(d).is_some());
}

#[test]
fn navigation_restores_a_replaced_file_and_its_caret_without_losing_edits() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for file in ["a.txt", "b.txt"] {
        std::fs::write(root.join(file), "one\ntwo\n").unwrap();
    }
    let mut app = configured(&directory);
    app.settings.editor_auto_save = false;
    let id = add(&mut app, root.to_str().unwrap(), Some("a.txt"));
    load_selected(&mut app, id);
    let caret = LspPosition::new(1, 2);
    assert!(app.tab_mut(id).unwrap().runtime.move_cursor_to(caret));
    let open = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, open);
    assert_eq!(app.current().unwrap().title, "b.txt");
    let back = app.update(Message::Navigate(Direction::Back));
    run_tasks(&mut app, back);
    assert_eq!(app.current().unwrap().title, "a.txt");
    assert_eq!(
        app.current().unwrap().runtime.cursor_position(),
        Some(caret)
    );
    let forward = app.update(Message::Navigate(Direction::Forward));
    run_tasks(&mut app, forward);
    assert_eq!(app.current().unwrap().title, "b.txt");
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "unsaved".into(),
            ))),
        })),
    );
    let back = app.update(Message::Navigate(Direction::Back));
    run_tasks(&mut app, back);
    assert!(app.current().unwrap().runtime.is_dirty());
    assert_eq!(app.current().unwrap().title, "b.txt");
    assert!(app.current().unwrap().pending_file.is_none());
    let other = add(&mut app, "/other", None);
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(app.closing, Some(id));
    drop(app.update(Message::CancelClose));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(other));
    assert!(app.tab(id).unwrap().runtime.is_dirty());
}

/// A folder tab showing `file`, with other files beside it to go to.
fn navigable(file: &str) -> (tempfile::TempDir, PathBuf, Editor, CardId) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    for name in ["a.txt", "b.txt", "notes.md", "z.txt"] {
        std::fs::write(root.join(name), "one\ntwo\nthree\nfour\nfive\n").unwrap();
    }
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some(file));
    assert_eq!(caret(&app, id), Some((1, 1)));
    (directory, root, app, id)
}

fn go_to(app: &mut Editor, line: usize) {
    drop(app.update(Message::GoToLine));
    drop(app.update(Message::QuickOpenQueryChanged(format!(":{line}"))));
    drop(app.update(Message::QuickOpenActivate));
    assert!(app.quick_open.is_none());
}

fn show_preview(app: &mut Editor, id: CardId, preview: bool) {
    drop(
        app.update(Message::Repository(RepositoryAction::ApplyMarkdownMode {
            card: id,
            preview,
        })),
    );
}

/// Follows a link in the preview.
fn follow(app: &mut Editor, id: CardId, uri: &str) {
    let task = app.update(Message::Repository(RepositoryAction::MarkdownLink {
        card: id,
        uri: uri.into(),
    }));
    run_tasks(app, task);
}

/// Steps through the history, and answers with the file and line it led to.
fn step(app: &mut Editor, direction: Direction) -> (String, usize) {
    let task = app.update(Message::Navigate(direction));
    run_tasks(app, task);
    let id = app.active.unwrap();
    (
        app.tab(id).unwrap().title.clone(),
        caret(app, id).unwrap().0,
    )
}

#[test]
fn back_and_forward_undo_a_jump_within_an_edited_file() {
    let (_directory, _root, mut app, id) = navigable("a.txt");
    paste(&mut app, id, "typed ");
    let typed = caret(&app, id);
    assert_eq!(typed, Some((1, 7)));
    go_to(&mut app, 4);
    // Moving along the line is nothing to go back over.
    go_to(&mut app, 4);
    assert_eq!(step(&mut app, Direction::Back), ("a.txt".into(), 1));
    assert_eq!(caret(&app, id), typed);
    assert_eq!(step(&mut app, Direction::Forward), ("a.txt".into(), 4));

    // Moving the caret by hand leaves no place behind, and a new jump ends
    // what was forward.
    let runtime = &mut app.tab_mut(id).unwrap().runtime;
    assert!(runtime.move_cursor_to(LspPosition::new(1, 0)));
    go_to(&mut app, 5);
    assert_eq!(step(&mut app, Direction::Forward), ("a.txt".into(), 5));
    assert_eq!(step(&mut app, Direction::Back), ("a.txt".into(), 2));
    assert_eq!(step(&mut app, Direction::Back), ("a.txt".into(), 1));

    assert_eq!(app.tabs.len(), 1);
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
}

#[test]
fn back_undoes_a_definition_in_the_same_file() {
    use cagents_ui_kit::lsp::LspCoordinates;
    // One is gone to at once, the other after its file is found.
    for coordinates in [LspCoordinates::Scalar, LspCoordinates::Utf16] {
        let (_directory, root, mut app, id) = navigable("a.txt");
        paste(&mut app, id, "typed ");
        go_to(&mut app, 2);
        let mut definition = location_at(&root.join("a.txt"), 3, 1);
        definition.coordinates = coordinates;
        let open = app.update(Message::OpenLocation(id, definition));
        run_tasks(&mut app, open);
        assert_eq!(caret(&app, id), Some((4, 2)));
        assert_eq!(step(&mut app, Direction::Back), ("a.txt".into(), 2));
        assert_eq!(step(&mut app, Direction::Back), ("a.txt".into(), 1));
        assert_eq!(step(&mut app, Direction::Forward), ("a.txt".into(), 2));
        assert_eq!(step(&mut app, Direction::Forward), ("a.txt".into(), 4));
        assert_eq!(caret(&app, id), Some((4, 2)));
        assert!(app.tab(id).unwrap().runtime.is_dirty());
    }
}

#[test]
fn back_and_forward_pass_each_jump_across_files_and_tabs() {
    let (_directory, root, mut app, id) = navigable("a.txt");
    go_to(&mut app, 3);
    let open = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, open);
    go_to(&mut app, 2);
    let places = [("a.txt", 1), ("a.txt", 3), ("b.txt", 1), ("b.txt", 2)];
    let place = |index: usize| (places[index].0.to_owned(), places[index].1);
    for index in [2, 1, 0] {
        assert_eq!(step(&mut app, Direction::Back), place(index));
    }
    for index in [1, 2, 3] {
        assert_eq!(step(&mut app, Direction::Forward), place(index));
    }

    // Another tab, closed again, takes none of them along.
    let other = open_real_folder(&mut app, &root, Some("z.txt"));
    assert_ne!(other, id);
    go_to(&mut app, 5);
    drop(app.update(Message::CloseTab(other)));
    assert_eq!(app.active, Some(id));
    for index in [2, 1, 0] {
        assert_eq!(step(&mut app, Direction::Back), place(index));
    }
}

#[test]
fn back_returns_to_the_preview_a_line_was_gone_to_from() {
    let (_directory, _root, mut app, id) = navigable("notes.md");
    show_preview(&mut app, id, true);
    let previewed = |app: &Editor| app.tab(id).unwrap().runtime.preview_surface_visible();
    assert!(previewed(&app));
    go_to(&mut app, 3);
    assert!(!previewed(&app));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert!(previewed(&app));
    drop(app.update(Message::Navigate(Direction::Forward)));
    assert!(!previewed(&app));
    assert_eq!(caret(&app, id), Some((3, 1)));
}

/// A comparison with the disk covers the buffer and its preview, so Back
/// waits for it instead of being used up behind it.
#[test]
fn back_to_a_preview_waits_for_a_comparison_with_the_disk() {
    let (_directory, root, mut app, id) = navigable("notes.md");
    let previewed = |app: &Editor| app.tab(id).unwrap().runtime.preview_surface_visible();
    show_preview(&mut app, id, true);
    go_to(&mut app, 3);
    paste(&mut app, id, "typed ");
    std::fs::write(root.join("notes.md"), "written by an agent\n").unwrap();
    for action in [
        RepositoryAction::RetryDocumentWatch { card: id },
        RepositoryAction::CompareWithDisk { card: id },
    ] {
        let task = app.update(Message::Repository(action));
        run_tasks(&mut app, task);
    }
    drop(app.update(Message::Navigate(Direction::Back)));
    drop(
        app.update(Message::Repository(RepositoryAction::CompareWithDisk {
            card: id,
        })),
    );
    assert!(!previewed(&app));
    assert_eq!(caret(&app, id), Some((3, 7)));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert!(previewed(&app));
}

#[test]
fn back_to_a_preview_keeps_where_the_text_was_scrolled_to() {
    let (_directory, _root, mut app, id) = navigable("notes.md");
    let scrolled = |app: &Editor| {
        let navigation = app.tab(id).unwrap().runtime.navigation().unwrap();
        navigation.editor.unwrap().scroll_line
    };
    show_preview(&mut app, id, true);
    follow(&mut app, id, "#L4");
    assert_eq!(caret(&app, id), Some((4, 1)));
    assert_eq!(scrolled(&app), 3);
    drop(app.update(Message::Navigate(Direction::Back)));
    assert!(app.tab(id).unwrap().runtime.preview_surface_visible());
    show_preview(&mut app, id, false);
    assert_eq!(caret(&app, id), Some((4, 1)));
    assert_eq!(scrolled(&app), 3);
}

/// A file no longer shown as Markdown has no preview to return to.
#[test]
fn back_passes_over_a_preview_the_file_no_longer_has() {
    let (_directory, root) = plain_folder();
    // Markdown by its content, until the reader says otherwise.
    std::fs::write(root.join("plan"), "## Plan\n\n- **ship** it\n- **rest**\n").unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("plan"));
    go_to(&mut app, 4);
    show_preview(&mut app, id, true);
    assert!(app.tab(id).unwrap().runtime.preview_surface_visible());
    go_to(&mut app, 3);
    choose_language(&mut app, id, Some(DocumentLanguage::PlainText));
    assert_eq!(step(&mut app, Direction::Back), ("plan".into(), 1));
}

/// Whether the toolbar offers Back and Forward.
fn offered(app: &Editor) -> (bool, bool) {
    let enabled = |direction, name| !control_in(app.navigation_button(direction), name).0;
    (
        enabled(Direction::Back, "Go back"),
        enabled(Direction::Forward, "Go forward"),
    )
}

#[test]
fn a_link_to_where_the_reader_is_leaves_the_history_alone() {
    let (_directory, _root, mut app, id) = navigable("notes.md");
    show_preview(&mut app, id, true);
    follow(&mut app, id, "notes.md");
    assert_eq!(offered(&app), (false, false));

    go_to(&mut app, 3);
    assert_eq!(offered(&app), (true, false));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(offered(&app), (false, true));
    follow(&mut app, id, "notes.md");
    assert_eq!(offered(&app), (false, true));
    assert_eq!(step(&mut app, Direction::Forward), ("notes.md".into(), 3));
}

#[test]
fn back_is_not_offered_for_the_place_on_screen() {
    let (_directory, _root, mut app, id) = navigable("a.txt");
    go_to(&mut app, 4);
    assert_eq!(offered(&app), (true, false));
    // Moved back by hand, there is nowhere left to go back to.
    let runtime = &mut app.tab_mut(id).unwrap().runtime;
    assert!(runtime.move_cursor_to(LspPosition::new(0, 0)));
    assert_eq!(offered(&app), (false, false));
}

/// Where a heading is shows only once the window has scrolled to it.
#[test]
fn links_to_headings_count_as_jumps_only_when_they_move_the_reader() {
    use cosmic::iced::advanced::widget::operation::Outcome;
    use cosmic::iced::futures::StreamExt;
    use cosmic::iced::runtime::{Action, UserInterface, user_interface::Cache};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let sections: String = (1..=80)
        .map(|section| format!("## Section {section}\n\nparagraph {section}\n\n"))
        .collect();
    std::fs::write(root.join("notes.md"), sections).unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("notes.md"));
    show_preview(&mut app, id, true);

    // Updates the editor as the window does, scrolling what it draws.
    let mut renderer = cagents_ui_kit::ui_controls::accessibility_probe::headless_renderer();
    let mut cache = Some(Cache::new());
    let mut send = |app: &mut Editor, message: Message| -> f32 {
        let executor = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        executor.block_on(async {
            let mut pending = vec![app.update(message)];
            while let Some(task) = pending.pop() {
                let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = stream.next().await {
                    match action {
                        Action::Output(cosmic::Action::App(message)) => {
                            pending.push(app.update(message));
                        }
                        Action::Widget(operation) => {
                            let mut ui = UserInterface::build(
                                app.view(),
                                iced::Size::new(1200.0, 800.0),
                                cache.take().unwrap(),
                                &mut renderer,
                            );
                            let mut next = Some(operation);
                            while let Some(mut operation) = next.take() {
                                ui.operate(&renderer, operation.as_mut());
                                if let Outcome::Chain(chained) = operation.finish() {
                                    next = Some(chained);
                                }
                            }
                            cache = Some(ui.into_cache());
                        }
                        _ => {}
                    }
                }
            }
        });
        let runtime = &app.tab(id).unwrap().runtime;
        assert!(runtime.preview_surface_visible());
        runtime.preview_scroll().unwrap_or(0.0)
    };
    let link = |uri: &str| {
        Message::Repository(RepositoryAction::MarkdownLink {
            card: id,
            uri: uri.into(),
        })
    };

    let first = send(&mut app, link("#section-20"));
    let second = send(&mut app, link("#section-40"));
    assert!(0.0 < first && first < second, "{first} {second}");
    assert_eq!(send(&mut app, Message::Navigate(Direction::Back)), first);
    // Neither the heading already on top nor a missing one leads anywhere.
    for uri in ["#section-20", "#nowhere"] {
        assert_eq!(send(&mut app, link(uri)), first);
        assert_eq!(offered(&app), (true, true), "{uri}");
    }
    assert_eq!(
        send(&mut app, Message::Navigate(Direction::Forward)),
        second
    );
    assert_eq!(send(&mut app, Message::Navigate(Direction::Back)), first);
    assert_eq!(send(&mut app, Message::Navigate(Direction::Back)), 0.0);
    assert_eq!(offered(&app), (false, true));
}

#[test]
fn many_jumps_in_one_file_leave_the_others_among_the_recent() {
    let (_directory, _root, mut app, id) = navigable("z.txt");
    let open = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, open);
    for _ in 0..100 {
        go_to(&mut app, 5);
        go_to(&mut app, 1);
    }
    let listed = app.update(Message::QuickOpen);
    run_tasks(&mut app, listed);
    let palette = app.quick_open.as_ref().unwrap();
    assert_eq!(palette.path(0), Some(Path::new("z.txt")));
}

#[test]
fn navigation_round_trips_the_folder_listing() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    files_loaded(&mut app, id);
    drop(app.request_file(id, "a.txt".into()));
    drop(app.update(Message::FileResolved(id, 1, Ok("/workspace/a.txt".into()))));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.current().unwrap().title, "workspace");
    assert!(app.current().unwrap().owned_file.is_none());
    drop(app.update(Message::Navigate(Direction::Forward)));
    drop(app.update(Message::FileResolved(id, 2, Ok("/workspace/a.txt".into()))));
    assert_eq!(app.current().unwrap().title, "a.txt");
}

#[test]
fn navigation_drops_missing_files_and_ignores_superseded_resolutions() {
    let mut app = editor();
    let other = add(&mut app, "/other", None);
    let id = add(&mut app, "/workspace", Some("a.txt"));
    files_loaded(&mut app, id);
    drop(app.request_file(id, "b.txt".into()));
    drop(app.update(Message::FileResolved(id, 1, Ok("/workspace/b.txt".into()))));
    drop(app.update(Message::Navigate(Direction::Back)));
    drop(app.update(Message::Select(other)));
    drop(app.update(Message::FileResolved(id, 2, Ok("/workspace/a.txt".into()))));
    assert_eq!(app.active, Some(other));
    assert_eq!(app.tab(id).unwrap().title, "b.txt");
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(id));
    drop(app.update(Message::Navigate(Direction::Back)));
    drop(app.update(Message::FileResolved(id, 3, Err("missing".into()))));
    assert_eq!(app.notice.as_deref(), Some("missing"));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(other));
}

#[test]
fn reordered_tabs_preserve_dirty_documents_focus_and_saved_order() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let mut app = configured(&directory);
    app.owns_session = true;
    app.settings.editor_auto_save = false;
    let mut ids = Vec::new();
    for file in ["a.rs", "b.rs", "c.rs"] {
        std::fs::write(root.join(file), file).unwrap();
        let id = add(&mut app, root.to_str().unwrap(), Some(file));
        load_selected(&mut app, id);
        ids.push(id);
    }
    let active = ids[2];
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: active,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "unsaved".into(),
            ))),
        })),
    );
    let text = app.tab(active).unwrap().runtime.editor_text();
    drop(app.update(Message::ReorderTab {
        card: active,
        before: Some(ids[0]),
    }));
    assert_eq!(
        app.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
        [ids[2], ids[0], ids[1]]
    );
    assert_eq!(app.active, Some(active));
    assert_eq!(app.tab(active).unwrap().runtime.editor_text(), text);
    assert!(app.tab(active).unwrap().runtime.is_dirty());
    flush_session(&mut app);
    let restored = crate::preferences::load_session(&app.settings_path).unwrap();
    assert_eq!(
        restored.paths,
        [root.join("c.rs"), root.join("a.rs"), root.join("b.rs")]
    );
    assert_eq!(restored.active, Some(0));
    drop(app.update(Message::CloseTab(ids[0])));
    assert_eq!(
        app.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
        [ids[2], ids[1]]
    );
    let order = app.session();
    drop(app.update(Message::ReorderTab {
        card: ids[1],
        before: Some(ids[0]),
    }));
    assert_eq!(
        app.session(),
        order,
        "a removed destination cannot turn into an append"
    );
}

#[test]
fn a_tab_left_behind_while_find_was_open_still_accepts_edits() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
    std::fs::write(root.join("b.rs"), "beta\n").unwrap();
    let mut app = editor();
    let first = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, first, root, "a.rs");
    let second = add(&mut app, root.to_str().unwrap(), Some("b.rs"));
    file_loaded(&mut app, second, root, "b.rs");
    drop(app.update(Message::Select(first)));
    drop(app.update(Message::FindInFile));
    assert!(app.find_is_open());
    // Clicking another tab's title while find is open used to leave the
    // outgoing tab holding search mode, where it drops every edit.
    drop(app.update(Message::Select(second)));
    assert!(!app.find_is_open());
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    )));
    drop(app.update(Message::Select(first)));
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: first,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "typed".into(),
            ))),
        })),
    );
    assert!(
        app.tab(first)
            .unwrap()
            .runtime
            .editor_text()
            .unwrap()
            .contains("typed"),
        "the tab find was opened on silently discarded the edit",
    );
}

#[test]
fn find_previous_from_the_first_match_wraps_to_the_last() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for total in [3usize, 5, 7] {
        let file = format!("matches{total}.txt");
        std::fs::write(root.join(&file), "hit\n".repeat(total)).unwrap();
        let mut app = editor();
        let id = add(&mut app, root.to_str().unwrap(), Some(&file));
        file_loaded(&mut app, id, root, &file);
        drop(app.update(Message::FindInFile));
        drop(
            app.update(Message::Repository(RepositoryAction::FindQueryChanged {
                card: id,
                query: "hit".into(),
            })),
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, total))
        );
        drop(
            app.update(Message::Repository(RepositoryAction::FindPrevious {
                card: id,
            })),
        );
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((total - 1, total)),
            "previous from the first match did not wrap for {total} matches",
        );
        drop(app.update(Message::Repository(RepositoryAction::FindNext { card: id })));
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, total))
        );
    }
}

#[test]
fn ctrl_h_opens_find_with_its_replace_row() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, id, root, "a.rs");
    drop(app.update(Message::Key(
        character_key("h", keyboard::key::Code::KeyH),
        false,
    )));
    let runtime = &app.tab(id).unwrap().runtime;
    assert!(runtime.find_is_open());
    assert!(runtime.replace_is_open());
}

#[test]
fn the_find_bar_does_not_swallow_other_shortcuts() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, id, root, "a.rs");
    drop(app.update(Message::FindInFile));
    let save = character_key("s", keyboard::key::Code::KeyS);
    assert!(
        app.handle_find_key(&save, true).is_none(),
        "find claimed Ctrl+S, which reads as a data-loss risk",
    );
    // Left and Right belong to the query input's caret.
    for arrow in [
        keyboard::key::Named::ArrowLeft,
        keyboard::key::Named::ArrowRight,
    ] {
        assert!(
            app.handle_find_key(&named_key(arrow, keyboard::Modifiers::empty()), true)
                .is_none(),
        );
    }
    let sidebar_open = app.sidebar_open;
    drop(app.update(Message::Key(
        character_key("b", keyboard::key::Code::KeyB),
        false,
    )));
    assert_ne!(
        app.sidebar_open, sidebar_open,
        "no shortcut reached the shortcut table while the find bar was open",
    );
    assert!(app.find_is_open(), "an unrelated chord closed the find bar");
}

#[test]
fn standalone_find_tracks_real_edits_undo_redo_and_preserves_selection_on_close() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "hit hit\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, id, root, "a.rs");
    drop(app.update(Message::FindInFile));
    drop(
        app.update(Message::Repository(RepositoryAction::FindQueryChanged {
            card: id,
            query: "hit".into(),
        })),
    );
    assert_eq!(
        app.tab(id).unwrap().runtime.find_match_position(),
        Some((0, 2))
    );
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "changed".into(),
            ))),
        })),
    );
    assert_eq!(
        app.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("changed hit\n")
    );
    assert_eq!(
        app.tab(id).unwrap().runtime.find_match_position(),
        Some((0, 1))
    );
    drop(app.update(Message::Repository(RepositoryAction::Undo { card: id })));
    assert_eq!(
        app.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("hit hit\n")
    );
    assert_eq!(
        app.tab(id).unwrap().runtime.find_match_position(),
        Some((0, 2))
    );
    drop(app.update(Message::Repository(RepositoryAction::Redo { card: id })));
    assert_eq!(
        app.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("changed hit\n")
    );
    assert_eq!(
        app.tab(id).unwrap().runtime.find_match_position(),
        Some((0, 1))
    );
    assert!(app.find_is_open());
    drop(app.update(Message::Repository(RepositoryAction::FindNext { card: id })));
    let cursor = app.tab(id).unwrap().runtime.cursor_position();
    let selection = app.tab(id).unwrap().runtime.selected_text();
    assert_eq!(selection.as_deref(), Some("hit"));
    drop(app.update(Message::Repository(RepositoryAction::CloseFind {
        card: id,
    })));
    assert!(!app.find_is_open());
    assert_eq!(app.tab(id).unwrap().runtime.cursor_position(), cursor);
    assert_eq!(app.tab(id).unwrap().runtime.selected_text(), selection);
}

#[test]
fn standalone_f3_goes_on_with_a_closed_search_unless_it_is_bound() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "hit hit\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, id, root, "a.rs");
    drop(app.update(Message::FindInFile));
    drop(
        app.update(Message::Repository(RepositoryAction::FindQueryChanged {
            card: id,
            query: "hit".into(),
        })),
    );
    drop(app.update(Message::Repository(RepositoryAction::CloseFind {
        card: id,
    })));
    let bound = std::mem::replace(&mut app.shortcuts.toggle_sidebar, "F3".into());
    navigate_find_key(&mut app, false);
    assert!(!app.find_is_open());
    app.shortcuts.toggle_sidebar = bound;
    navigate_find_key(&mut app, false);
    assert!(app.find_is_open());
    assert_eq!(
        app.tab(id).unwrap().runtime.find_match_position(),
        Some((1, 2))
    );
}

#[test]
fn standalone_find_leaves_captured_buffer_keys_to_their_owner() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "hit\nhit\nhit\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, id, root, "a.rs");
    drop(app.update(Message::FindInFile));
    drop(
        app.update(Message::Repository(RepositoryAction::FindQueryChanged {
            card: id,
            query: "hit".into(),
        })),
    );
    for key in [
        keyboard::key::Named::Enter,
        keyboard::key::Named::ArrowUp,
        keyboard::key::Named::ArrowDown,
        keyboard::key::Named::Escape,
    ] {
        let event = named_key(key, keyboard::Modifiers::empty());
        assert!(
            app.handle_find_key(&event, true).is_none(),
            "captured buffer key was claimed: {key:?}"
        );
        let cursor = app.tab(id).unwrap().runtime.cursor_position();
        let selection = app.tab(id).unwrap().runtime.selected_text();
        drop(app.update(Message::Key(event, true)));
        assert_eq!(
            app.tab(id).unwrap().runtime.find_match_position(),
            Some((0, 3))
        );
        assert_eq!(app.tab(id).unwrap().runtime.cursor_position(), cursor);
        assert_eq!(app.tab(id).unwrap().runtime.selected_text(), selection);
        assert!(app.find_is_open());
    }
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(!app.find_is_open());
}

#[test]
fn digit_chords_fire_from_the_physical_digit_row() {
    let mut app = editor();
    app.shortcuts.toggle_sidebar = "Ctrl+1".into();
    let sidebar_open = app.sidebar_open;
    // Layouts that shift the digit row report a symbol as the logical key,
    // which is why the canonical matcher consults the physical digit.
    let key = keyboard::Key::Character("!".into());
    drop(app.update(Message::Key(
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Digit1),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        },
        false,
    )));
    assert_ne!(
        app.sidebar_open, sidebar_open,
        "the configured digit chord never fired",
    );
}

fn dialog_scroll_step(
    app: &Editor,
    tree: &mut iced::advanced::widget::Tree,
    id: widget::Id,
    task: Task<Message>,
) -> f32 {
    use iced::advanced::{Layout, layout, renderer::Headless, widget::Operation};
    use iced::{Size, futures::StreamExt};
    struct Probe(widget::Id, Option<f32>);
    impl Operation for Probe {
        fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
            visit(self);
        }
        fn scrollable(
            &mut self,
            id: Option<&widget::Id>,
            _: iced::Rectangle,
            _: iced::Rectangle,
            translation: iced::Vector,
            _: &mut dyn iced::advanced::widget::operation::Scrollable,
        ) {
            if id == Some(&self.0) {
                self.1 = Some(translation.y);
            }
        }
    }
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let renderer = executor
        .block_on(<cosmic::Renderer as Headless>::new(
            iced::Font::DEFAULT,
            iced::Pixels::from(16),
            Some("tiny-skia"),
        ))
        .unwrap();
    let mut view = app.dialog().unwrap();
    tree.diff(view.as_widget_mut());
    let node = view.as_widget_mut().layout(
        tree,
        &renderer,
        &layout::Limits::new(Size::ZERO, Size::new(1000.0, 800.0)),
    );
    executor.block_on(async {
        if let Some(mut stream) = iced::runtime::task::into_stream(task) {
            while let Some(action) = stream.next().await {
                if let iced::runtime::Action::Widget(mut operation) = action {
                    view.as_widget_mut().operate(
                        tree,
                        Layout::new(&node),
                        &renderer,
                        operation.as_mut(),
                    );
                }
            }
        }
    });
    let mut probe = Probe(id, None);
    view.as_widget_mut()
        .operate(tree, Layout::new(&node), &renderer, &mut probe);
    probe.1.expect("dialog result scrollable is mounted")
}

#[test]
fn quick_open_keyboard_selection_stays_visible_and_queries_reset_scroll() {
    use iced::advanced::widget::Tree;
    let mut app = editor();
    let directory = tempfile::tempdir().unwrap();
    add(&mut app, directory.path().to_str().unwrap(), None);
    drop(app.update(Message::QuickOpen));
    app.quick_open.as_mut().unwrap().list(
        (0..40)
            .map(|index| PathBuf::from(format!("file-{index}.rs")))
            .collect(),
    );
    let mut tree = Tree::new(app.dialog().unwrap().as_widget());
    let id = widget::Id::new("ceditor.quick-open.results");
    // Up wraps from the first to the last result, far beyond the viewport.
    let previous = app.update(Message::QuickOpenStep(ListStep::Previous));
    assert!(dialog_scroll_step(&app, &mut tree, id.clone(), previous) > 1000.0);
    let next = app.update(Message::QuickOpenStep(ListStep::Next));
    assert_eq!(dialog_scroll_step(&app, &mut tree, id.clone(), next), 0.0);
    let previous = app.update(Message::QuickOpenStep(ListStep::Previous));
    assert!(dialog_scroll_step(&app, &mut tree, id.clone(), previous) > 1000.0);
    // Every row still matches, so shorter content can't clamp the scroll
    // and disguise a missing reveal operation.
    let query = app.update(Message::QuickOpenQueryChanged("file".into()));
    assert_eq!(dialog_scroll_step(&app, &mut tree, id, query), 0.0);
}

#[test]
fn quick_open_pages_without_wrapping_and_leaves_typed_text_its_home_and_end() {
    use keyboard::{Modifiers, key::Named};
    let mut app = editor();
    let directory = tempfile::tempdir().unwrap();
    add(&mut app, directory.path().to_str().unwrap(), None);
    drop(app.update(Message::QuickOpen));
    app.quick_open.as_mut().unwrap().list(
        (0..40)
            .map(|index| PathBuf::from(format!("file-{index}.rs")))
            .collect(),
    );
    let press = |app: &mut Editor, key, modifiers| {
        drop(app.update(Message::Key(named_key(key, modifiers), true)));
        app.quick_open.as_ref().unwrap().selection()
    };
    let none = Modifiers::empty();
    // Twelve rows show, and one stays in view.
    assert_eq!(press(&mut app, Named::PageDown, none), 11);
    assert_eq!(press(&mut app, Named::PageDown, none), 22);
    assert_eq!(press(&mut app, Named::PageUp, none), 11);
    assert_eq!(press(&mut app, Named::End, none), 39);
    assert_eq!(press(&mut app, Named::PageDown, none), 39);
    drop(app.update(Message::QuickOpenQueryChanged("file".into())));
    assert_eq!(press(&mut app, Named::End, none), 0, "the caret's");
    assert_eq!(press(&mut app, Named::End, Modifiers::COMMAND), 39);
    assert_eq!(press(&mut app, Named::Home, Modifiers::COMMAND), 0);
}

/// Ctrl+F finds a setting on a layout of another script as well.
#[test]
fn ctrl_f_focuses_the_settings_search_on_a_cyrillic_layout() {
    let mut app = editor();
    app.settings_open = true;
    let key = keyboard::Key::Character("а".into());
    let find = app.update(Message::Key(
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyF),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::CTRL,
            text: None,
            repeat: false,
        },
        false,
    ));
    assert!(focuses(
        find,
        &cagents_ui_kit::settings_widgets::search_id()
    ));
}

#[test]
fn editor_settings_navigation_reveals_the_content_start() {
    use iced::advanced::widget::Tree;
    let mut app = editor();
    app.settings_open = true;
    app.settings_category = SettingsCategory::Keyboard;
    let mut tree = Tree::new(app.dialog().unwrap().as_widget());
    let id = cagents_ui_kit::settings_widgets::content_id();
    let scroll = || {
        iced::widget::operation::scroll_to(
            id.clone(),
            iced::widget::operation::AbsoluteOffset { x: 0.0, y: 300.0 },
        )
    };
    assert!(dialog_scroll_step(&app, &mut tree, id.clone(), scroll()) > 0.0);
    let category = app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard));
    assert_eq!(
        dialog_scroll_step(&app, &mut tree, id.clone(), category),
        0.0
    );
    assert!(dialog_scroll_step(&app, &mut tree, id.clone(), scroll()) > 0.0);
    let query = app.update(Message::SettingsSearchChanged("keyboard".into()));
    assert_eq!(dialog_scroll_step(&app, &mut tree, id, query), 0.0);
}

#[test]
fn quick_open_is_driveable_from_the_keyboard() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("a.rs"), "alpha\n").unwrap();
    std::fs::write(root.join("b.rs"), "beta\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), None);
    drop(
        app.update(Message::Repository(RepositoryAction::FilesLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: root.to_path_buf(),
                path: ".".into(),
                generation: 1,
            },
            result: repository_widget::load_directory_files(root),
        })),
    );
    drop(app.update(Message::QuickOpen));
    let selection = |app: &Editor| app.quick_open.as_ref().unwrap().selection();
    let palette = app.quick_open.as_ref().expect("quick open did not open");
    let results: Vec<_> = (0..)
        .map_while(|index| palette.path(index).map(Path::to_path_buf))
        .collect();
    assert_eq!(results.len(), 2, "quick open listed {results:?}");
    assert_eq!(selection(&app), 0);
    let down = named_key(
        keyboard::key::Named::ArrowDown,
        keyboard::Modifiers::empty(),
    );
    drop(app.update(Message::Key(down.clone(), false)));
    assert_eq!(selection(&app), 1);
    // Down from the last row wraps, and Up from the first row wraps back.
    drop(app.update(Message::Key(down, false)));
    assert_eq!(selection(&app), 0);
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::ArrowUp, keyboard::Modifiers::empty()),
        false,
    )));
    assert_eq!(selection(&app), 1);
    // Home and End are the list's while nothing is typed.
    for (key, reached) in [
        (keyboard::key::Named::Home, 0),
        (keyboard::key::Named::End, 1),
    ] {
        drop(app.update(Message::Key(
            named_key(key, keyboard::Modifiers::empty()),
            false,
        )));
        assert_eq!(selection(&app), reached);
    }
    let selected = results[1].clone();
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Enter, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(
        app.quick_open.is_none(),
        "Enter did not open the selected result"
    );
    assert_eq!(
        app.tab(id)
            .unwrap()
            .pending_file
            .as_ref()
            .map(|pending| pending.path.clone()),
        Some(selected),
    );
}

fn caret(app: &Editor, id: CardId) -> Option<(usize, usize)> {
    let status = app.tab(id)?.runtime.caret_status()?;
    Some((status.line, status.column))
}

#[test]
fn go_to_line_moves_the_caret_from_the_palette() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
    file_loaded(&mut app, id, root, "notes.txt");
    assert_eq!(caret(&app, id), Some((1, 1)));
    drop(app.update(Message::GoToLine));
    let palette = app.quick_open.as_ref().expect("Go to line opened nothing");
    assert_eq!(palette.query, ":");
    // Nothing to choose until a number is typed.
    assert!(palette.path(0).is_none());
    drop(app.update(Message::QuickOpenActivate));
    assert!(app.quick_open.is_some());
    drop(app.update(Message::QuickOpenQueryChanged(":3:2".into())));
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Enter, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(app.quick_open.is_none());
    assert_eq!(caret(&app, id), Some((3, 2)));
    // The chord closes the palette it opened, and Quick open's chord
    // turns it into a file search.
    drop(app.update(Message::GoToLine));
    drop(app.update(Message::GoToLine));
    assert!(app.quick_open.is_none());
    drop(app.update(Message::GoToLine));
    drop(app.update(Message::QuickOpen));
    let palette = app
        .quick_open
        .as_ref()
        .expect("Quick open closed Go to line");
    assert_eq!(palette.query, "");
    // And the other way round; then Quick open's chord closes its own.
    drop(app.update(Message::GoToLine));
    assert_eq!(app.quick_open.as_ref().map(|p| p.query.as_str()), Some(":"));
    drop(app.update(Message::QuickOpen));
    drop(app.update(Message::QuickOpen));
    assert!(app.quick_open.is_none());
}

#[test]
fn closing_quick_open_gives_the_keyboard_back_to_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "one\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
    file_loaded(&mut app, id, root, "notes.txt");
    let focus = app.focus_active_editor().units();
    assert!(focus > 0);
    drop(app.update(Message::QuickOpen));
    let escape = app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    ));
    assert!(app.quick_open.is_none());
    assert_eq!(escape.units(), focus);
    drop(app.update(Message::QuickOpen));
    assert_eq!(app.update(Message::CloseQuickOpen).units(), focus);
    // The chord that opened it closes it the same way.
    drop(app.update(Message::GoToLine));
    assert_eq!(app.update(Message::GoToLine).units(), focus);
    assert!(app.quick_open.is_none());
}

/// Answers the Git list `id` is reading, or one it no longer waits for.
fn git_files_loaded(app: &mut Editor, id: CardId, generation: u64, result: Result<&[&str], &str>) {
    let worktree = app.tab(id).unwrap().runtime.descriptor.worktree.clone();
    drop(
        app.update(Message::Repository(RepositoryAction::FilesLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree,
                path: ".".into(),
                generation,
            },
            result: result.map_err(str::to_owned).map(|paths| {
                paths
                    .iter()
                    .map(|path| RepositoryFile {
                        path: PathBuf::from(path),
                        ..RepositoryFile::default()
                    })
                    .collect()
            }),
        })),
    );
}

#[test]
fn quick_open_over_a_repository_still_listing_fills_when_the_list_arrives() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    let id = open_git(&mut app, directory.path(), None, Vec::new());
    drop(app.update(Message::QuickOpen));
    assert!(app.quick_open.as_ref().unwrap().listing);
    drop(app.update(Message::QuickOpenQueryChanged("b".into())));
    // A list the tab no longer waits for says nothing.
    git_files_loaded(&mut app, id, 9, Ok(&["stale-b.rs"]));
    let palette = app.quick_open.as_ref().unwrap();
    assert!(palette.listing);
    assert_eq!(palette.path(0), None);

    git_files_loaded(&mut app, id, 1, Ok(&["a.rs", "b.rs"]));
    let palette = app.quick_open.as_ref().unwrap();
    assert!(!palette.listing);
    assert_eq!(palette.query, "b");
    assert_eq!(palette.path(0), Some(Path::new("b.rs")));
    // Once listed, a palette opens with its files.
    drop(app.update(Message::CloseQuickOpen));
    drop(app.update(Message::QuickOpen));
    let palette = app.quick_open.as_ref().unwrap();
    assert!(!palette.listing);
    assert_eq!(palette.path(0), Some(Path::new("a.rs")));
}

#[test]
fn quick_open_says_when_a_repository_could_not_be_listed() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    let id = open_git(&mut app, directory.path(), None, Vec::new());
    drop(app.update(Message::QuickOpen));
    git_files_loaded(&mut app, id, 1, Err("status failed"));
    let palette = app.quick_open.as_ref().unwrap();
    assert!(!palette.listing);
    assert_eq!(
        palette.trouble.as_deref(),
        Some("Couldn't list this repository's files (status failed).")
    );
}

#[test]
fn a_finished_walk_keeps_the_chosen_file_and_ignores_an_earlier_palette() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    add(&mut app, directory.path().to_str().unwrap(), None);
    drop(app.update(Message::QuickOpen));
    let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
    let palette = app.quick_open.as_mut().unwrap();
    palette.list(paths(&["b.rs", "d.rs"]));
    let stale = palette.listed(paths(&["stale.rs"]));
    drop(app.update(Message::QuickOpenStep(ListStep::Next)));
    let palette = app.quick_open.as_ref().unwrap();
    let chosen = palette.path(palette.selection()).unwrap().to_path_buf();
    // The full listing puts other files around the one the reader moved
    // to; the selection follows it rather than its old row.
    let listed = palette.listed(paths(&["a.rs", "b.rs", "c.rs", "d.rs"]));
    drop(app.update(listed));
    let palette = app.quick_open.as_ref().unwrap();
    assert_eq!(palette.path(palette.selection()), Some(chosen.as_path()));
    assert_eq!(palette.path(3), Some(Path::new("d.rs")));
    // So does the file a typed query showed first, which Enter would
    // have opened, even when a better match arrives.
    drop(app.update(Message::QuickOpenQueryChanged("b".into())));
    let listed = app
        .quick_open
        .as_ref()
        .unwrap()
        .listed(paths(&["a/b.rs", "b", "b.rs"]));
    drop(app.update(listed));
    let palette = app.quick_open.as_ref().unwrap();
    assert_eq!(palette.path(0), Some(Path::new("b")));
    assert_eq!(palette.path(palette.selection()), Some(Path::new("b.rs")));
    // A click names its file, so it opens that file whatever row it
    // now sits on.
    drop(app.update(Message::QuickOpenPick(Some(PathBuf::from("a/b.rs")))));
    assert!(app.quick_open.is_none());
    // A reader who hasn't moved or typed stays at the top of the fuller
    // list.
    drop(app.update(Message::QuickOpen));
    let palette = app.quick_open.as_mut().unwrap();
    palette.list(paths(&["b.rs"]));
    let listed = palette.listed(paths(&["a.rs", "b.rs"]));
    drop(app.update(listed));
    let palette = app.quick_open.as_ref().unwrap();
    assert_eq!(palette.selection(), 0);
    assert_eq!(palette.path(0), Some(Path::new("a.rs")));
    // The first palette's walk finishing late changes nothing.
    drop(app.update(stale));
    let palette = app.quick_open.as_ref().unwrap();
    assert_eq!(palette.path(0), Some(Path::new("a.rs")));
    assert_eq!(palette.path(1), Some(Path::new("b.rs")));
    assert_eq!(palette.path(2), None);
}

#[test]
fn go_to_line_waits_for_a_file_still_opening() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
    files_loaded(&mut app, id);
    assert!(app.tab(id).unwrap().runtime.document_opening());
    drop(app.update(Message::GoToLine));
    drop(app.update(Message::QuickOpenQueryChanged(":3:2".into())));
    drop(app.update(Message::QuickOpenActivate));
    assert!(app.quick_open.is_none(), "Go to line waited in the palette");
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: root.to_path_buf(),
                path: "notes.txt".into(),
                generation: 1,
            },
            result: cagents_ui_kit::editor::load_file(
                root,
                Path::new("notes.txt"),
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
    assert_eq!(caret(&app, id), Some((3, 2)));
}

#[test]
fn a_path_with_a_line_moves_to_the_tab_that_has_the_file_open() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "one\n").unwrap();
    std::fs::write(root.join("other.txt"), "a\nb\nc\nd\n").unwrap();
    let mut app = editor();
    let owner = add(&mut app, root.to_str().unwrap(), Some("other.txt"));
    file_loaded(&mut app, owner, &root, "other.txt");
    let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
    assert_ne!(owner, id);
    file_loaded(&mut app, id, &root, "notes.txt");
    drop(app.update(Message::QuickOpen));
    app.quick_open
        .as_mut()
        .unwrap()
        .list(vec![PathBuf::from("notes.txt"), PathBuf::from("other.txt")]);
    drop(app.update(Message::QuickOpenQueryChanged("other:3".into())));
    drop(app.update(Message::QuickOpenActivate));
    let request = app.tab(id).unwrap().pending_file.as_ref().unwrap().request;
    drop(app.update(Message::FileResolved(
        id,
        request,
        Ok(root.join("other.txt").into()),
    )));
    assert_eq!(app.active, Some(owner));
    assert_eq!(caret(&app, owner), Some((3, 1)));
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("notes.txt"))
    );
}

#[test]
fn a_path_with_a_line_opens_the_file_at_that_line() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "one\n").unwrap();
    std::fs::write(root.join("other.txt"), "a\nb\nc\nd\n").unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("notes.txt"));
    file_loaded(&mut app, id, &root, "notes.txt");
    drop(app.update(Message::QuickOpen));
    app.quick_open
        .as_mut()
        .unwrap()
        .list(vec![PathBuf::from("notes.txt"), PathBuf::from("other.txt")]);
    drop(app.update(Message::QuickOpenQueryChanged("oth:3".into())));
    drop(app.update(Message::QuickOpenActivate));
    let pending = app.tab(id).unwrap().pending_file.as_ref().unwrap();
    assert_eq!(pending.path, Path::new("other.txt"));
    assert_eq!(
        pending.line,
        Some(LineTarget {
            line: 3,
            column: None
        })
    );
    let request = pending.request;
    drop(app.update(Message::FileResolved(
        id,
        request,
        Ok(root.join("other.txt").into()),
    )));
    // The second open is the tab's second load.
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: root.clone(),
                path: "other.txt".into(),
                generation: 2,
            },
            result: cagents_ui_kit::editor::load_file(
                &root,
                Path::new("other.txt"),
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
    assert_eq!(caret(&app, id), Some((3, 1)));
    // A line of the file already open moves there without reopening it.
    drop(app.update(Message::QuickOpen));
    app.quick_open
        .as_mut()
        .unwrap()
        .list(vec![PathBuf::from("other.txt")]);
    drop(app.update(Message::QuickOpenQueryChanged("other.txt:2".into())));
    drop(app.update(Message::QuickOpenActivate));
    assert!(app.tab(id).unwrap().pending_file.is_none());
    assert_eq!(caret(&app, id), Some((2, 1)));
}

fn completion_find_fixture() -> (Editor, tempfile::TempDir, CardId, LspDocumentId) {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("code.rs"), "tail tail\n").unwrap();
    let mut app = editor();
    let card = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("code.rs"),
    );
    load_selected(&mut app, card);
    app.lsp = LspManager::new(AppSettings::default().language_servers);
    app.language_server_assistance = true;
    app.tab_mut(card).unwrap().runtime.resync_lsp();
    drop(app.drain(card));
    let doc = app.tab(card).unwrap().runtime.lsp_document().unwrap();
    assert!(app.lsp.document_version(doc).is_some());
    (app, directory, card, doc)
}

/// #7795: completion and symbol information ask about the caret, which
/// Preview does not show, so they wait for Edit; a diagnostic clicked
/// from Preview shows the buffer with the caret on its line.
#[test]
fn language_actions_wait_for_the_buffer_and_a_diagnostic_click_shows_it() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, _directory, card, doc) = completion_find_fixture();
    drop(
        app.tab_mut(card)
            .unwrap()
            .runtime
            .update(RepositoryAction::ApplyMarkdownMode {
                card,
                preview: true,
            }),
    );
    drop(app.update(Message::Complete));
    drop(app.update(Message::Hover));
    let tab = app.tab_mut(card).unwrap();
    assert!(tab.attachment.completion_request().is_none());
    assert!(tab.attachment.take_hover_request().is_none());

    let version = app.lsp.document_version(doc).unwrap();
    assert!(app.tab_mut(card).unwrap().attachment.accept_diagnostics(
        Vec::new(),
        version,
        Some(version)
    ));
    let at = LspPosition::new(0, 5);
    drop(app.update(Message::Jump(card, at)));
    let runtime = &app.tab(card).unwrap().runtime;
    assert!(runtime.editable_surface_visible());
    assert_eq!(runtime.cursor_position(), Some(at));

    drop(app.update(Message::Complete));
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .completion_request()
            .is_some()
    );
}

/// The completion popup's choice of row `index`, as the editor sends it.
fn choose(card: CardId, index: usize, target: CompletionTarget) -> Message {
    Message::Repository(RepositoryAction::Language {
        card,
        action: cagents_ui_kit::repository_widget::EditorLspAction::Choose { index, target },
    })
}

fn completion_item_for_find(label: &str) -> cagents_ui_kit::lsp::LspCompletionItem {
    cagents_ui_kit::lsp::LspCompletionItem {
        label: label.into(),
        kind: None,
        detail: None,
        documentation: None,
        sort_text: None,
        filter_text: None,
        preselect: false,
        deprecated: false,
        edit: cagents_ui_kit::lsp::LspCompletionEdit {
            range: cagents_ui_kit::lsp::LspRange::new(
                LspPosition::new(0, 0),
                LspPosition::new(0, 0),
            ),
            replace_range: None,
            new_text: label.into(),
            snippet: None,
        },
        additional_edits: Vec::new(),
    }
}

fn request_completion_for_find(app: &mut Editor, card: CardId) -> (LspRequestId, LspPosition) {
    drop(app.update(Message::Complete));
    app.tab(card)
        .unwrap()
        .attachment
        .completion_request()
        .unwrap()
}

fn completion_reply_for_find(
    app: &mut Editor,
    doc: LspDocumentId,
    request: LspRequestId,
    label: &str,
) {
    drop(app.update(Message::Lsp(
        app.lsp.generation(),
        Some(LspEvent::Completion {
            request,
            doc,
            items: vec![completion_item_for_find(label)],
        }),
    )));
}

fn navigate_find_key(app: &mut Editor, backwards: bool) {
    let key = keyboard::Key::Named(keyboard::key::Named::F3);
    drop(app.update(Message::Key(
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::F3),
            location: keyboard::Location::Standard,
            modifiers: if backwards {
                keyboard::Modifiers::SHIFT
            } else {
                keyboard::Modifiers::empty()
            },
            text: None,
            repeat: false,
        },
        false,
    )));
}

fn language(card: CardId, action: cagents_ui_kit::repository_widget::EditorLspAction) -> Message {
    Message::Repository(RepositoryAction::Language { card, action })
}

/// One location in `path`, as a server's definition or references answer
/// names it once converted against the open buffer.
fn location_at(path: &Path, line: u32, character: u32) -> cagents_ui_kit::lsp::LspLocation {
    cagents_ui_kit::lsp::LspLocation {
        target: cagents_ui_kit::lsp::LspTarget::Workspace {
            path: path.to_path_buf(),
        },
        range: cagents_ui_kit::lsp::LspRange::new(
            LspPosition::new(line, character),
            LspPosition::new(line, character + 4),
        ),
        coordinates: cagents_ui_kit::lsp::LspCoordinates::Scalar,
    }
}

/// #7817: go to definition, Ctrl+click, references and the pointer's hover
/// reach the language server, and only the newest request of each kind can
/// change what is on screen.
#[test]
fn definition_references_and_hover_apply_only_the_current_reply() {
    use cagents_ui_kit::lsp::LocationKind;
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, _directory, card, doc) = completion_find_fixture();
    let path = app.tab(card).unwrap().lsp_path.clone().unwrap();
    let generation = app.lsp.generation();
    let locations = |request, kind, items| {
        Message::Lsp(
            generation,
            Some(LspEvent::Locations {
                request,
                doc,
                kind,
                items,
            }),
        )
    };
    assert_eq!(caret(&app, card), Some((1, 1)));

    // F12, then a Ctrl+click elsewhere, which supersedes it.
    drop(app.update(language(card, Action::Definition(None))));
    let first = app.tab(card).unwrap().attachment.pending_requests().0;
    let first = first.expect("F12 asks the server where the symbol is defined");
    drop(app.update(language(
        card,
        Action::Definition(Some(LspPosition::new(0, 6))),
    )));
    let second = app.tab(card).unwrap().attachment.pending_requests().0;
    let second = second.expect("Ctrl+click asks again");
    assert_ne!(first, second);
    drop(app.update(locations(
        first,
        LocationKind::Definition,
        vec![location_at(&path, 0, 7)],
    )));
    assert_eq!(
        caret(&app, card),
        Some((1, 1)),
        "a superseded answer moves nothing"
    );
    drop(app.update(locations(
        second,
        LocationKind::Definition,
        vec![location_at(&path, 0, 5)],
    )));
    assert_eq!(
        caret(&app, card),
        Some((1, 6)),
        "the definition is jumped to"
    );
    assert!(app.tab(card).unwrap().locations.is_none());

    // Shift+F12 lists every reference under the editor; Escape closes it.
    drop(app.update(language(card, Action::References(None))));
    let references = app.tab(card).unwrap().attachment.pending_requests().1;
    let references = references.expect("Shift+F12 asks for references");
    let items = vec![location_at(&path, 0, 0), location_at(&path, 0, 5)];
    drop(app.update(locations(
        references,
        LocationKind::References,
        items.clone(),
    )));
    let tab = app.tab(card).unwrap();
    assert_eq!(
        tab.locations.as_ref().map(|list| (
            list.kind,
            list.items
                .iter()
                .map(|item| item.location.clone())
                .collect::<Vec<_>>()
        )),
        Some((LocationKind::References, items.clone()))
    );
    assert_eq!(
        language::location_rows(tab).len(),
        3,
        "a heading and two rows"
    );
    drop(app.update(Message::OpenLocation(card, items[0].clone())));
    assert_eq!(caret(&app, card), Some((1, 1)));
    assert!(
        app.tab(card).unwrap().locations.is_some(),
        "the list stays to open the next"
    );
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(app.tab(card).unwrap().locations.is_none());

    // Resting the pointer asks about the symbol under it, not the caret.
    let pointer = LspPosition::new(0, 7);
    drop(app.update(language(card, Action::Hover(Some(pointer)))));
    let hover = app.tab(card).unwrap().attachment.pending_requests().2;
    let (hover, at) = hover.expect("a dwell asks for symbol information");
    assert_eq!(at, pointer);
    drop(app.update(Message::Lsp(
        generation,
        Some(LspEvent::Hover {
            request: hover,
            doc,
            markdown: Some("`tail`".into()),
            range: None,
        }),
    )));
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .pending_requests()
            .2
            .is_none()
    );
    assert!(app.tab(card).unwrap().lsp_error.is_none());
}

/// F12 and Shift+F12 without a server say why; completion stays silent.
#[test]
fn a_definition_or_references_request_without_a_server_says_why() {
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "abc\n").unwrap();
    let mut app = editor();
    let card = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("notes.txt"),
    );
    load_selected(&mut app, card);
    assert!(app.tab(card).unwrap().attachment.document.is_none());

    drop(app.update(language(card, Action::Complete)));
    assert_eq!(app.notices_text(), None);

    for (assistance, says) in [
        (false, "Language servers are off. Turn them on in Settings."),
        (true, "No language server is set up for notes.txt."),
    ] {
        app.language_server_assistance = assistance;
        for action in [Action::Definition(None), Action::References(None)] {
            app.set_notice(NoticeSource::LanguageServer, None);
            drop(app.update(language(card, action)));
            assert_eq!(app.notices_text().as_deref(), Some(says));
        }
    }
}

/// #7817: a reply superseded by a newer document version, or by a newer
/// request, is not an error; a real failure is, and clears once the server
/// reports it is answering again.
#[test]
fn only_real_request_failures_show_and_they_clear_when_the_server_recovers() {
    use cagents_ui_kit::lsp::LspError;
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (manager, fixture) =
        executor.block_on(cagents_ui_kit::lsp::test_support::progress_fixture());
    let _entered = executor.enter();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("code.rs"), "abc\n").unwrap();
    let mut app = editor();
    let card = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("code.rs"),
    );
    load_selected(&mut app, card);
    app.lsp = manager;
    app.tab_mut(card)
        .unwrap()
        .set_lsp_document(Some(fixture.doc));
    let doc = fixture.doc;
    let generation = app.lsp.generation();
    let failed = |request, error| {
        Message::Lsp(
            generation,
            Some(LspEvent::RequestFailed {
                request,
                doc,
                error,
            }),
        )
    };
    let pending = |app: &Editor| app.tab(card).unwrap().attachment.pending_requests();

    for error in [
        LspError::StaleVersion {
            result: 1,
            current: 2,
        },
        LspError::ContentModified,
        LspError::Cancelled,
    ] {
        drop(app.update(language(card, Action::Definition(None))));
        let request = pending(&app).0.unwrap();
        drop(app.update(failed(request, error)));
        assert!(app.tab(card).unwrap().lsp_error.is_none());
        assert!(pending(&app).0.is_none());
    }

    // A real failure of a request the user has moved past is not shown.
    drop(app.update(language(card, Action::References(None))));
    let older = pending(&app).1.unwrap();
    drop(app.update(language(card, Action::References(None))));
    let current = pending(&app).1.unwrap();
    drop(app.update(failed(older, LspError::Protocol("internal error".into()))));
    assert!(app.tab(card).unwrap().lsp_error.is_none());
    // ...but one of the request still waited on is.
    drop(app.update(failed(current, LspError::Protocol("internal error".into()))));
    assert!(
        app.tab(card)
            .unwrap()
            .lsp_error
            .as_deref()
            .is_some_and(|error| error.contains("internal error"))
    );

    // The next answer shows the server is serving the buffer again.
    drop(app.update(language(card, Action::Hover(Some(LspPosition::new(0, 1))))));
    let (hover, _) = pending(&app).2.unwrap();
    drop(app.update(Message::Lsp(
        generation,
        Some(LspEvent::Hover {
            request: hover,
            doc,
            markdown: None,
            range: None,
        }),
    )));
    assert!(app.tab(card).unwrap().lsp_error.is_none());

    drop(app.update(language(card, Action::References(None))));
    let current = pending(&app).1.unwrap();
    drop(app.update(failed(current, LspError::Protocol("internal error".into()))));
    assert!(app.tab(card).unwrap().lsp_error.is_some());
    drop(app.update(Message::Lsp(generation, Some(fixture.ready.clone()))));
    assert!(
        app.tab(card).unwrap().lsp_error.is_none(),
        "the server answering again clears its failure"
    );
    app.lsp.shutdown();
}

/// The messages `task` itself produces, without handling them.
fn task_messages(executor: &tokio::runtime::Runtime, task: Task<Message>) -> Vec<Message> {
    use cosmic::iced::futures::StreamExt;
    let Some(stream) = iced::runtime::task::into_stream(task) else {
        return Vec::new();
    };
    executor.block_on(
        stream
            .filter_map(|action| async move {
                match action {
                    iced::runtime::Action::Output(cosmic::Action::App(message)) => Some(message),
                    _ => None,
                }
            })
            .collect(),
    )
}

/// #7817: a definition that arrives once the reader has moved to another
/// tab does not pull them back; it waits in its tab's list. An older jump
/// still resolving cannot land after a newer one in the same file.
#[test]
fn a_late_definition_neither_changes_tabs_nor_overtakes_a_newer_jump() {
    use cagents_ui_kit::lsp::LocationKind;
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, directory, card, doc) = completion_find_fixture();
    let path = app.tab(card).unwrap().lsp_path.clone().unwrap();
    std::fs::write(directory.path().join("other.rs"), "other buffer\n").unwrap();
    let other = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("other.rs"),
    );
    load_selected(&mut app, other);
    drop(app.update(Message::Select(card)));

    drop(app.update(language(card, Action::Definition(None))));
    let request = app
        .tab(card)
        .unwrap()
        .attachment
        .pending_requests()
        .0
        .unwrap();
    drop(app.update(Message::Select(other)));
    drop(app.update(Message::Lsp(
        app.lsp.generation(),
        Some(LspEvent::Locations {
            request,
            doc,
            kind: LocationKind::Definition,
            items: vec![location_at(&path, 0, 5)],
        }),
    )));
    assert_eq!(app.active, Some(other), "the reader stays where they went");
    assert_eq!(caret(&app, card), Some((1, 1)));
    let tab = app.tab(card).unwrap();
    assert_eq!(
        tab.locations
            .as_ref()
            .map(|list| (list.kind, list.items.len())),
        Some((LocationKind::Definition, 1)),
        "the answer waits in the tab it was asked from"
    );
    assert_eq!(language::location_rows(tab).len(), 2);

    // A location in another file resolves off the UI thread; a jump within
    // the file on screen, made meanwhile, supersedes it.
    drop(app.update(Message::Select(card)));
    let elsewhere = directory.path().join("other.rs").canonicalize().unwrap();
    let mut far = location_at(&elsewhere, 0, 6);
    far.target = cagents_ui_kit::lsp::LspTarget::External { path: elsewhere };
    let pending = app.update(Message::OpenLocation(card, far));
    drop(app.update(Message::OpenLocation(card, location_at(&path, 0, 5))));
    assert_eq!(caret(&app, card), Some((1, 6)));
    for message in task_messages(&executor, pending) {
        drop(app.update(message));
    }
    assert_eq!(app.active, Some(card), "the older jump is dropped");
    assert_eq!(caret(&app, card), Some((1, 6)));
}

/// A server counts a file's first line without its byte order mark, as the
/// editor does, so a definition there opens at its name.
#[test]
fn a_location_after_a_byte_order_mark_opens_at_its_column() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, directory, card, _doc) = completion_find_fixture();
    let other = directory.path().join("other.rs");
    std::fs::write(&other, "\u{feff}\u{1f600}name\n").unwrap();
    // One character, two UTF-16 units, before the name.
    let mut location = location_at(&other, 0, 2);
    location.coordinates = cagents_ui_kit::lsp::LspCoordinates::Utf16;
    let task = app.update(Message::OpenLocation(card, location));
    for message in task_messages(&executor, task) {
        drop(app.update(message));
    }
    let pending = app.tab(card).unwrap().pending_file.as_ref().unwrap();
    assert_eq!(pending.path, Path::new("other.rs"));
    assert_eq!(pending.line.as_ref().unwrap().column, Some(2));
}

/// #7817: typing a word or one of the server's trigger characters opens
/// completions after a short pause, at the version and caret it was typed at.
#[test]
fn a_trigger_character_asks_for_completions_after_a_pause() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut capabilities = cagents_ui_kit::lsp::test_support::incremental_capabilities();
    capabilities["completionProvider"] = serde_json::json!({ "triggerCharacters": ["."] });
    let (manager, fixture) = executor.block_on(
        cagents_ui_kit::lsp::test_support::progress_fixture_with(capabilities),
    );
    let _entered = executor.enter();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("code.rs"), "abc\n").unwrap();
    let mut app = editor();
    let card = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("code.rs"),
    );
    load_selected(&mut app, card);
    app.lsp = manager;
    app.tab_mut(card)
        .unwrap()
        .set_lsp_document(Some(fixture.doc));
    let insert = |character| {
        Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Edit(widget::text_editor::Edit::Insert(character)),
        })
    };
    let deferred = |messages: Vec<Message>| {
        messages
            .into_iter()
            .filter(|message| {
                matches!(
                    message,
                    Message::Repository(RepositoryAction::Language {
                        action: cagents_ui_kit::repository_widget::EditorLspAction::CompleteAt {
                            ..
                        },
                        ..
                    })
                )
            })
            .collect::<Vec<_>>()
    };

    // A space neither continues a word nor is one of the server's triggers.
    let typed = app.update(insert(' '));
    assert!(deferred(task_messages(&executor, typed)).is_empty());
    let typed = app.update(insert('.'));
    let mut asks = deferred(task_messages(&executor, typed));
    assert_eq!(asks.len(), 1, "a trigger character asks once");
    let ask = asks.pop().unwrap();
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .completion_request()
            .is_none()
    );

    // Typing on before the pause ends makes that ask describe nothing.
    let typed = app.update(insert('y'));
    drop(task_messages(&executor, typed));
    drop(app.update(ask));
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .completion_request()
            .is_none()
    );

    let typed = app.update(insert('.'));
    let ask = deferred(task_messages(&executor, typed)).pop().unwrap();
    drop(app.update(ask));
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .completion_request()
            .is_some(),
        "an undisturbed pause asks the server"
    );
    app.lsp.shutdown();
}

/// #8632: context-menu references can target an explicit clicked position,
/// rows show line previews (from live open buffers and bounded disk reads),
/// and binary/long/stale-generation replies are handled safely.
#[test]
fn references_support_explicit_position_and_line_previews() {
    use cagents_ui_kit::lsp::{LocationKind, LspCoordinates, LspLocation, LspRange, LspTarget};
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, directory, card, doc) = completion_find_fixture();
    let path = app.tab(card).unwrap().lsp_path.clone().unwrap();
    let other_path = directory.path().join("other.rs");
    std::fs::write(
        &other_path,
        "fn header() {}\n    let matched = call_target(42);\nfn footer() {}\n",
    )
    .unwrap();
    let binary_path = directory.path().join("blob.bin");
    std::fs::write(&binary_path, b"\x00\x01binary\nline two\n").unwrap();
    let marked_path = directory.path().join("marked.rs");
    std::fs::write(&marked_path, "\u{feff}  use a::b;\n").unwrap();
    let generation = app.lsp.generation();

    // Context-menu Find references passes an explicit position distinct from the caret.
    assert_eq!(caret(&app, card), Some((1, 1)));
    drop(app.update(language(
        card,
        Action::References(Some(LspPosition::new(0, 5))),
    )));
    let request = app
        .tab(card)
        .unwrap()
        .attachment
        .pending_requests()
        .1
        .expect("explicit-position References asks the language server");

    let items = vec![
        location_at(&path, 0, 0),
        LspLocation {
            target: LspTarget::Workspace {
                path: other_path.clone(),
            },
            range: LspRange::new(LspPosition::new(1, 18), LspPosition::new(1, 29)),
            coordinates: LspCoordinates::Utf16,
        },
        LspLocation {
            target: LspTarget::Workspace {
                path: binary_path.clone(),
            },
            range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 4)),
            coordinates: LspCoordinates::Utf16,
        },
        location_at(&marked_path, 0, 3),
    ];
    let task = app.update(Message::Lsp(
        generation,
        Some(LspEvent::Locations {
            request,
            doc,
            kind: LocationKind::References,
            items,
        }),
    ));
    // Open-buffer preview is populated synchronously immediately.
    let list = app.tab(card).unwrap().locations.as_ref().unwrap();
    assert!(
        list.items[0].preview.is_some(),
        "open buffer row gets its preview synchronously"
    );
    assert_eq!(
        list.items[1].preview, None,
        "closed file waits for async read"
    );

    // Drive the background preview loader.
    let preview_messages: Vec<_> = task_messages(&executor, task)
        .into_iter()
        .filter(|msg| matches!(msg, Message::LocationPreviews(..)))
        .collect();
    assert_eq!(preview_messages.len(), 1);
    for msg in preview_messages {
        drop(app.update(msg));
    }
    let list = app.tab(card).unwrap().locations.as_ref().unwrap();
    assert_eq!(
        list.items[1].preview.as_deref(),
        Some("let matched = call_target(42);")
    );
    assert_eq!(
        list.items[2].preview, None,
        "binary files do not produce bogus line previews"
    );
    assert_eq!(
        list.items[3].preview.as_deref(),
        Some("use a::b;"),
        "the byte order mark is no part of the first line"
    );

    // Format helper trims whitespace, strips controls, and bounds huge lines.
    assert_eq!(
        language::format_line_preview("   \tlet x = 1;\r\n"),
        Some("let x = 1;".to_owned())
    );
    assert_eq!(language::format_line_preview("   \t  "), None);
    let long = "a".repeat(300);
    let formatted = language::format_line_preview(&long).unwrap();
    assert!(formatted.ends_with('\u{2026}'));
    assert!(formatted.chars().count() <= 161);

    app.lsp.shutdown();
}

/// #8632: edits above an open references list shift its line numbers and jump
/// targets cleanly; overlapping edits, reloads, and same-line UTF-16 edits mark
/// affected entries stale and refresh live previews.
#[test]
fn open_references_list_shifts_on_edits_and_marks_overlaps_and_reloads_stale() {
    use cagents_ui_kit::lsp::{LocationKind, LspCoordinates, LspLocation, LspRange, LspTarget};
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, directory, card, doc) = completion_find_fixture();
    let path = app.tab(card).unwrap().lsp_path.clone().unwrap();
    let generation = app.lsp.generation();

    // Put a multi-line file in the buffer and sync with LSP.
    let initial = "fn top() {}\nfn target() {}\nfn bottom() {}\n";
    std::fs::write(&path, initial).unwrap();
    load_selected(&mut app, card);
    app.tab_mut(card).unwrap().set_lsp_document(Some(doc));

    // Seed a references list pointing at line 1 ("fn target() {}") and line 2 ("fn bottom() {}").
    drop(app.update(language(card, Action::References(None))));
    let request = app
        .tab(card)
        .unwrap()
        .attachment
        .pending_requests()
        .1
        .unwrap();
    let items = vec![
        LspLocation {
            target: LspTarget::Workspace { path: path.clone() },
            range: LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 9)),
            coordinates: LspCoordinates::Scalar,
        },
        LspLocation {
            target: LspTarget::Workspace { path: path.clone() },
            range: LspRange::new(LspPosition::new(2, 3), LspPosition::new(2, 9)),
            coordinates: LspCoordinates::Utf16,
        },
    ];
    drop(app.update(Message::Lsp(
        generation,
        Some(LspEvent::Locations {
            request,
            doc,
            kind: LocationKind::References,
            items,
        }),
    )));
    let list = app.tab(card).unwrap().locations.as_ref().unwrap();
    assert_eq!(list.items[0].location.range.start.line, 1);
    assert_eq!(list.items[0].preview.as_deref(), Some("fn target() {}"));
    assert!(!list.items[0].stale);

    // Insert a newline at the start of line 0 (strictly above both references).
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Edit(widget::text_editor::Edit::Enter),
        })),
    );
    let list = app.tab(card).unwrap().locations.as_ref().unwrap();
    assert_eq!(
        list.items[0].location.range.start.line, 2,
        "scalar reference shifts down by one line"
    );
    assert_eq!(
        list.items[1].location.range.start.line, 3,
        "UTF-16 reference also shifts cleanly on above-line insert"
    );
    assert!(!list.items[0].stale);
    assert!(!list.items[1].stale);
    assert_eq!(list.items[0].preview.as_deref(), Some("fn target() {}"));

    // Clicking the shifted row jumps to the new 1-based line 3, not old line 2.
    let shifted_location = list.items[0].location.clone();
    drop(app.update(Message::OpenLocation(card, shifted_location)));
    assert_eq!(caret(&app, card), Some((3, 4)));

    // Typing inside the reference's span marks that entry stale and refreshes its preview.
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Edit(widget::text_editor::Edit::Insert('X')),
        })),
    );
    let list = app.tab(card).unwrap().locations.as_ref().unwrap();
    assert!(list.items[0].stale, "overlapping edit marks entry stale");
    assert!(
        !list.items[1].stale,
        "unrelated lower reference stays non-stale"
    );
    assert_eq!(
        list.items[0].preview.as_deref(),
        Some("fn Xtarget() {}"),
        "preview updates immediately from the live buffer"
    );

    // Deleting/renaming under the file's directory marks remaining entries stale.
    app.mark_locations_stale_under(directory.path());
    let list = app.tab(card).unwrap().locations.as_ref().unwrap();
    assert!(list.items[1].stale);
    assert_eq!(list.items[1].preview, None);

    app.lsp.shutdown();
}

/// #8632 Pass-2 regressions:
/// - edits track open references even when language_server_assistance is off;
/// - edits in tab B reconcile references held in tab A;
/// - same-line UTF-16 edits never corrupt columns with scalar deltas;
/// - UTF-8 multi-byte chars at the 4096-byte preview cap never inject U+FFFD;
/// - stale LocationPreviews generations are dropped.
#[test]
fn references_track_without_lsp_across_tabs_and_handle_utf8_preview_boundary() {
    use cagents_ui_kit::lsp::{LocationKind, LspCoordinates, LspLocation, LspRange, LspTarget};
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, directory, card, doc) = completion_find_fixture();
    let other_path = directory.path().join("other.rs");
    std::fs::write(&other_path, "fn first() {}\nfn target() {}\n").unwrap();
    let other_card = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("other.rs"),
    );
    load_selected(&mut app, other_card);
    drop(app.update(Message::Select(card)));
    let generation = app.lsp.generation();

    // Ask for references in tab A pointing into tab B (other.rs, line 1, UTF-16).
    drop(app.update(language(card, Action::References(None))));
    let request = app
        .tab(card)
        .unwrap()
        .attachment
        .pending_requests()
        .1
        .unwrap();
    let canonical_other = other_path.canonicalize().unwrap();
    drop(app.update(Message::Lsp(
        generation,
        Some(LspEvent::Locations {
            request,
            doc,
            kind: LocationKind::References,
            items: vec![LspLocation {
                target: LspTarget::Workspace {
                    path: canonical_other.clone(),
                },
                range: LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 9)),
                coordinates: LspCoordinates::Utf16,
            }],
        }),
    )));
    assert_eq!(
        app.tab(card).unwrap().locations.as_ref().unwrap().items[0]
            .preview
            .as_deref(),
        Some("fn target() {}")
    );

    // Turn off language-server assistance: edits in tab B still reconcile tab A's list.
    drop(app.update(Message::LanguageServerAssistance(false)));
    drop(app.update(Message::Select(other_card)));
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: other_card,
            action: EditorAction::Edit(widget::text_editor::Edit::Enter),
        })),
    );
    let item = &app.tab(card).unwrap().locations.as_ref().unwrap().items[0];
    assert_eq!(
        item.location.range.start.line, 2,
        "cross-tab edit without LSP shifts tab A's references list"
    );
    assert!(!item.stale);

    // Same-line non-BMP edit on a UTF-16 location marks it stale and switches
    // to Scalar col 0 instead of corrupting UTF-16 code units.
    // After Edit::Enter above, caret is on line 1 ("fn first() {}"); one Down
    // lands on line 2 ("fn target() {}").
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: other_card,
            action: EditorAction::Move(widget::text_editor::Motion::Down),
        })),
    );
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: other_card,
            action: EditorAction::Edit(widget::text_editor::Edit::Insert('🦀')),
        })),
    );
    let item = &app.tab(card).unwrap().locations.as_ref().unwrap().items[0];
    assert!(item.stale);
    assert_eq!(item.location.coordinates, LspCoordinates::Scalar);
    assert_eq!(item.location.range.start.character, 0);

    // UTF-8 boundary test: 4095 ASCII bytes + 4-byte emoji straddling 4096.
    let utf8_path = directory.path().join("utf8.rs");
    let mut long_line = String::from("    ");
    long_line.push_str(&"a".repeat(4095));
    long_line.push('🦀');
    long_line.push_str("tail\n");
    std::fs::write(&utf8_path, &long_line).unwrap();
    let (_, previews) = language::read_file_line_previews(&utf8_path, &[0]);
    let preview = previews
        .get(&0)
        .and_then(|value| value.as_deref())
        .expect("long UTF-8 line produces a preview");
    assert!(
        !preview.contains('\u{FFFD}'),
        "UTF-8 truncation must never inject U+FFFD"
    );
    assert!(preview.ends_with('\u{2026}'));

    // Stale LocationPreviews generation is ignored.
    let before = app.tab(card).unwrap().locations.clone();
    drop(app.update(Message::LocationPreviews(card, 999_999, Vec::new())));
    assert_eq!(app.tab(card).unwrap().locations, before);

    // Non-symlink closed file opened and edited strictly above a reference
    // while LocationPreviews is in flight must stay non-stale once previews arrive.
    let closed_path = directory.path().join("closed.rs");
    std::fs::write(&closed_path, "fn a() {}\nfn b() {}\n").unwrap();
    let canonical_closed = closed_path.canonicalize().unwrap();
    drop(app.update(Message::LanguageServerAssistance(true)));
    let doc2 = app.tab(card).unwrap().attachment.document.unwrap_or(doc);
    app.tab_mut(card).unwrap().set_lsp_document(Some(doc2));
    let generation2 = app.lsp.generation();
    drop(app.update(Message::Select(card)));
    drop(app.update(language(card, Action::References(None))));
    let req2 = app
        .tab(card)
        .unwrap()
        .attachment
        .pending_requests()
        .1
        .unwrap();
    let preview_task = app.update(Message::Lsp(
        generation2,
        Some(LspEvent::Locations {
            request: req2,
            doc: doc2,
            kind: LocationKind::References,
            items: vec![LspLocation {
                target: LspTarget::Workspace {
                    path: canonical_closed.clone(),
                },
                range: LspRange::new(LspPosition::new(1, 3), LspPosition::new(1, 4)),
                coordinates: LspCoordinates::Utf16,
            }],
        }),
    ));
    let preview_msgs: Vec<_> = task_messages(&executor, preview_task)
        .into_iter()
        .filter(|msg| matches!(msg, Message::LocationPreviews(..)))
        .collect();
    assert_eq!(preview_msgs.len(), 1);
    let closed_card = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("closed.rs"),
    );
    load_selected(&mut app, closed_card);
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: closed_card,
            action: EditorAction::Edit(widget::text_editor::Edit::Enter),
        })),
    );
    for msg in preview_msgs {
        drop(app.update(msg));
    }
    let closed_item = &app.tab(card).unwrap().locations.as_ref().unwrap().items[0];
    assert_eq!(closed_item.location.range.start.line, 2);
    assert!(
        !closed_item.stale,
        "non-symlink closed file shifted cleanly before LocationPreviews must not be falsely marked stale"
    );
    assert_eq!(closed_item.preview.as_deref(), Some("fn b() {}"));

    app.lsp.shutdown();
}

/// #8632: when the editor is unfocused and both a hover card and a references
/// list are open, the first Escape closes the hover card and the second closes
/// the references list.
#[test]
fn unfocused_escape_dismisses_hover_before_references_list() {
    use cagents_ui_kit::lsp::LocationKind;
    use cagents_ui_kit::repository_widget::EditorLspAction as Action;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, _directory, card, doc) = completion_find_fixture();
    let path = app.tab(card).unwrap().lsp_path.clone().unwrap();
    let generation = app.lsp.generation();

    // Open a references list.
    drop(app.update(language(card, Action::References(None))));
    let request = app
        .tab(card)
        .unwrap()
        .attachment
        .pending_requests()
        .1
        .unwrap();
    drop(app.update(Message::Lsp(
        generation,
        Some(LspEvent::Locations {
            request,
            doc,
            kind: LocationKind::References,
            items: vec![location_at(&path, 0, 0)],
        }),
    )));
    assert!(app.tab(card).unwrap().locations.is_some());

    // Show a hover card on the editor.
    app.tab_mut(card)
        .unwrap()
        .runtime
        .set_editor_hover(Some("`fn alpha()`"), Some(LspPosition::new(0, 3)));
    assert!(app.tab(card).unwrap().runtime.has_editor_results());

    // First uncaptured Escape (editor unfocused): closes hover, keeps references.
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(
        !app.tab(card).unwrap().runtime.has_editor_results(),
        "first Escape dismisses the hover card"
    );
    assert!(
        app.tab(card).unwrap().locations.is_some(),
        "references list stays open while hover took the first Escape"
    );

    // Second uncaptured Escape: now closes the references list.
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        false,
    )));
    assert!(
        app.tab(card).unwrap().locations.is_none(),
        "second Escape closes the references list"
    );
    app.lsp.shutdown();
}

#[test]
fn standalone_completion_callback_cannot_apply_to_an_inactive_tab() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, directory, card, doc) = completion_find_fixture();
    std::fs::write(directory.path().join("other.rs"), "other buffer\n").unwrap();
    let other = add(
        &mut app,
        directory.path().to_str().unwrap(),
        Some("other.rs"),
    );
    load_selected(&mut app, other);
    drop(app.update(Message::Select(card)));
    let request = request_completion_for_find(&mut app, card);
    completion_reply_for_find(&mut app, doc, request.0, "queued");
    let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
    let version = app.lsp.document_version(doc);
    drop(app.update(Message::Select(other)));
    assert_eq!(app.active, Some(other));
    assert_eq!(
        app.tab(card).unwrap().attachment.results.completions,
        vec![target.clone()]
    );
    drop(app.update(choose(card, 0, target.clone())));
    assert_eq!(app.active, Some(other));
    assert_eq!(
        app.tab(card).unwrap().runtime.editor_text().as_deref(),
        Some("tail tail\n")
    );
    assert_eq!(
        app.tab(other).unwrap().runtime.editor_text().as_deref(),
        Some("other buffer\n")
    );
    assert!(!app.tab(card).unwrap().runtime.is_dirty());
    assert!(!app.tab(other).unwrap().runtime.is_dirty());
    assert_eq!(app.lsp.document_version(doc), version);
    assert_eq!(
        app.tab(card).unwrap().attachment.results.completions,
        vec![target]
    );

    // Returning to A and requesting a fresh answer still applies normally.
    drop(app.update(Message::Select(card)));
    let fresh = request_completion_for_find(&mut app, card);
    completion_reply_for_find(&mut app, doc, fresh.0, "fresh");
    let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
    drop(app.update(choose(card, 0, target)));
    assert_eq!(app.active, Some(card));
    assert_eq!(
        app.tab(card).unwrap().runtime.editor_text().as_deref(),
        Some("freshtail tail\n")
    );
    assert_eq!(
        app.tab(other).unwrap().runtime.editor_text().as_deref(),
        Some("other buffer\n")
    );
}

#[test]
fn standalone_find_round_trip_refuses_old_completion_and_preserves_fresh_scroll_application() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, _directory, card, doc) = completion_find_fixture();
    drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
    drop(
        app.update(Message::Repository(RepositoryAction::FindQueryChanged {
            card,
            query: "tail".into(),
        })),
    );
    let shown = request_completion_for_find(&mut app, card);
    completion_reply_for_find(&mut app, doc, shown.0, "shown");
    let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
    let old = request_completion_for_find(&mut app, card);
    let version = app.lsp.document_version(doc);
    navigate_find_key(&mut app, false);
    assert_ne!(
        app.tab(card).unwrap().runtime.cursor_position(),
        Some(old.1)
    );
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .completion_request()
            .is_none()
    );
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .results
            .completions
            .is_empty()
    );
    navigate_find_key(&mut app, true);
    assert_eq!(
        app.tab(card).unwrap().runtime.cursor_position(),
        Some(old.1)
    );
    assert_eq!(app.lsp.document_version(doc), version);
    completion_reply_for_find(&mut app, doc, old.0, "late");
    drop(app.update(choose(card, 0, target)));
    assert_eq!(
        app.tab(card).unwrap().runtime.editor_text().as_deref(),
        Some("tail tail\n")
    );
    assert!(
        app.tab(card)
            .unwrap()
            .attachment
            .results
            .completions
            .is_empty()
    );

    let superseded = request_completion_for_find(&mut app, card);
    let fresh = request_completion_for_find(&mut app, card);
    completion_reply_for_find(&mut app, doc, superseded.0, "older");
    assert_eq!(
        app.tab(card).unwrap().attachment.completion_request(),
        Some(fresh)
    );
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Scroll { lines: 2.0 },
        })),
    );
    assert_eq!(
        app.tab(card).unwrap().attachment.completion_request(),
        Some(fresh)
    );
    completion_reply_for_find(&mut app, doc, fresh.0, "fresh");
    let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Scroll { lines: 2.0 },
        })),
    );
    assert_eq!(
        app.tab(card).unwrap().attachment.results.completions,
        vec![target.clone()]
    );
    drop(app.update(choose(card, 0, target)));
    assert_eq!(
        app.tab(card).unwrap().runtime.editor_text().as_deref(),
        Some("freshtail tail\n")
    );
}

#[test]
fn standalone_history_change_retires_queued_completion_at_the_same_caret() {
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    let (mut app, _directory, card, doc) = completion_find_fixture();
    drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
    drop(
        app.update(Message::Repository(RepositoryAction::FindQueryChanged {
            card,
            query: "tail".into(),
        })),
    );
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card,
            action: EditorAction::Edit(widget::text_editor::Edit::Paste(Arc::new("head".into()))),
        })),
    );
    assert_eq!(
        app.tab(card).unwrap().runtime.editor_text().as_deref(),
        Some("head tail\n")
    );
    assert_eq!(
        app.tab(card).unwrap().runtime.cursor_position(),
        Some(LspPosition::new(0, 4))
    );
    for (action, text, dirty) in [
        (RepositoryAction::Undo { card }, "tail tail\n", false),
        (RepositoryAction::Redo { card }, "head tail\n", true),
    ] {
        let pending = request_completion_for_find(&mut app, card);
        let version = app.lsp.document_version(doc);
        let intent = app.tab(card).unwrap().runtime.editor_completion_intent();
        // This answer was already queued against the pre-history version.
        // The manager has no version proof in Completion itself.
        let queued = Message::Lsp(
            app.lsp.generation(),
            Some(LspEvent::Completion {
                request: pending.0,
                doc,
                items: vec![completion_item_for_find("old-version")],
            }),
        );
        drop(app.update(Message::Repository(action)));
        let tab = app.tab(card).unwrap();
        assert_eq!(tab.runtime.editor_text().as_deref(), Some(text));
        assert_eq!(tab.runtime.cursor_position(), Some(pending.1));
        assert_eq!(tab.runtime.is_dirty(), dirty);
        assert_eq!(tab.runtime.editor_completion_intent(), intent);
        assert!(app.lsp.document_version(doc) > version);
        assert!(tab.attachment.completion_request().is_none());
        drop(app.update(queued));
        assert!(
            app.tab(card)
                .unwrap()
                .attachment
                .results
                .completions
                .is_empty()
        );
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some(text)
        );
    }
    let fresh = request_completion_for_find(&mut app, card);
    completion_reply_for_find(&mut app, doc, fresh.0, "fresh");
    let target = app.tab(card).unwrap().attachment.results.completions[0].clone();
    drop(app.update(choose(card, 0, target)));
    assert_eq!(
        app.tab(card).unwrap().runtime.editor_text().as_deref(),
        Some("freshhead tail\n")
    );
}

#[test]
fn standalone_deferred_find_admission_preserves_rejected_callbacks_and_retires_real_selection() {
    use cosmic::iced::futures::{StreamExt, executor::block_on};
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    for hidden in [false, true] {
        let (mut app, _directory, card, doc) = completion_find_fixture();
        drop(app.update(Message::Repository(RepositoryAction::OpenFind { card })));
        drop(
            app.update(Message::Repository(RepositoryAction::FindOptionsChanged {
                card,
                option: cagents_ui_kit::ui_controls::FindOption::Regex,
                enabled: true,
            })),
        );
        let shown = request_completion_for_find(&mut app, card);
        completion_reply_for_find(&mut app, doc, shown.0, "shown");
        let targets = app
            .tab(card)
            .unwrap()
            .attachment
            .results
            .completions
            .clone();
        let pending = request_completion_for_find(&mut app, card);
        let version = app.lsp.document_version(doc);
        app.settings_open = true;
        assert!(app.modal_open());
        drop(app.update(Message::Repository(RepositoryAction::FindNext { card })));
        app.settings_open = false;
        assert_eq!(
            app.tab(card).unwrap().attachment.completion_request(),
            Some(pending)
        );
        let task = app
            .tab_mut(card)
            .unwrap()
            .runtime
            .update(RepositoryAction::FindQueryChanged {
                card,
                query: "tail".into(),
            });
        let mut stream =
            iced::runtime::task::into_stream(task).expect("real deferred regex worker");
        // Only the Find future is polled; manager tasks remain on the
        // entered but undriven runtime, with no server process execution.
        let result = block_on(async {
            loop {
                let event = stream.next().await.expect("Find produces its callback");
                if let iced::runtime::Action::Output(result @ RepositoryAction::FindLoaded { .. }) =
                    event
                {
                    break result;
                }
            }
        });
        let mut stale = result.clone();
        let RepositoryAction::FindLoaded { ticket, .. } = &mut stale else {
            unreachable!()
        };
        *ticket = Default::default();
        drop(app.update(Message::Repository(stale)));
        let mut foreign = result.clone();
        let RepositoryAction::FindLoaded {
            card: foreign_card, ..
        } = &mut foreign
        else {
            unreachable!()
        };
        *foreign_card = CardId::new();
        drop(app.update(Message::Repository(foreign)));
        assert_eq!(
            app.tab(card).unwrap().attachment.results.completions,
            targets
        );
        assert_eq!(
            app.tab(card).unwrap().attachment.completion_request(),
            Some(pending)
        );
        if hidden {
            drop(
                app.tab_mut(card)
                    .unwrap()
                    .runtime
                    .update(RepositoryAction::ApplyMarkdownMode {
                        card,
                        preview: true,
                    }),
            );
            assert!(
                app.tab(card)
                    .unwrap()
                    .runtime
                    .editor_focus_target(card)
                    .is_none()
            );
        }
        drop(app.update(Message::Repository(result)));
        assert_eq!(
            app.tab(card).unwrap().runtime.editor_text().as_deref(),
            Some("tail tail\n")
        );
        assert_eq!(app.lsp.document_version(doc), version);
        if hidden {
            assert_eq!(
                app.tab(card).unwrap().runtime.cursor_position(),
                Some(pending.1)
            );
            assert_eq!(
                app.tab(card).unwrap().attachment.completion_request(),
                Some(pending)
            );
            assert_eq!(
                app.tab(card).unwrap().attachment.results.completions,
                targets
            );
        } else {
            assert_ne!(
                app.tab(card).unwrap().runtime.cursor_position(),
                Some(pending.1)
            );
            assert!(
                app.tab(card)
                    .unwrap()
                    .attachment
                    .completion_request()
                    .is_none()
            );
            assert!(
                app.tab(card)
                    .unwrap()
                    .attachment
                    .results
                    .completions
                    .is_empty()
            );
            completion_reply_for_find(&mut app, doc, pending.0, "late");
            assert!(
                app.tab(card)
                    .unwrap()
                    .attachment
                    .results
                    .completions
                    .is_empty()
            );
        }
    }
}

#[test]
fn control_space_is_the_completion_chord() {
    use keyboard::{
        Key, Modifiers,
        key::{Code, Named, Physical},
    };

    // A modifier-held space carries no text, so the physical code is the
    // only reliable signal; the character form is the fallback.
    assert!(cagents_ui_kit::interaction::completion_chord(
        &Key::Character("x".into()),
        Physical::Code(Code::Space),
        Modifiers::CTRL
    ));
    assert!(cagents_ui_kit::interaction::completion_chord(
        &Key::Character(" ".into()),
        Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
        Modifiers::CTRL
    ));
    assert!(!cagents_ui_kit::interaction::completion_chord(
        &Key::Character(" ".into()),
        Physical::Code(Code::Space),
        Modifiers::empty()
    ));
    assert!(!cagents_ui_kit::interaction::completion_chord(
        &Key::Named(Named::Enter),
        Physical::Code(Code::Enter),
        Modifiers::CTRL
    ));
}

#[test]
fn settings_controls_remain_interactive_over_the_overlay() {
    let mut app = editor();
    app.settings_open = true;
    drop(app.update(Message::AutoSave(true)));
    assert!(app.settings.editor_auto_save);
}

#[test]
fn document_links_deduplicate_tabs_and_keep_the_latest_pending_anchor() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("target.md");
    std::fs::write(&path, "# First\n\n# Second\n").unwrap();
    let mut app = configured(&directory);
    app.selection_epoch = 2;
    drop(app.update(Message::DocumentOpened(
        2,
        Some("second".into()),
        Editor::resolve_open(path.clone()),
    )));
    let id = app.active.unwrap();
    drop(app.update(Message::DocumentOpened(
        1,
        Some("first".into()),
        Editor::resolve_open(path.clone()),
    )));
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(
        app.tab(id).unwrap().pending_fragment.as_deref(),
        Some("second")
    );
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: directory.path().to_path_buf(),
                path: PathBuf::from("target.md"),
                generation: 999,
            },
            result: cagents_ui_kit::editor::load_file(
                directory.path(),
                Path::new("target.md"),
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
    assert_eq!(
        app.tab(id).unwrap().pending_fragment.as_deref(),
        Some("second")
    );
    load_selected(&mut app, id);
    assert!(app.tab(id).unwrap().pending_fragment.is_none());
    app.settings_open = true;
    drop(app.update(Message::DocumentOpened(
        2,
        Some("first".into()),
        Editor::resolve_open(path),
    )));
    assert_eq!(
        app.tab(id).unwrap().pending_fragment.as_deref(),
        Some("first")
    );
    app.settings_open = false;
    drop(app.update(Message::Select(id)));
    assert!(app.tab(id).unwrap().pending_fragment.is_none());
}

/// Whether `task` focuses `control`, as the window would carry it out
/// with `control` mounted and unfocused.
fn focuses(task: Task<Message>, control: &widget::Id) -> bool {
    focuses_while(task, control, false)
}

/// Whether `task` focuses `control`, as the window would carry it out
/// with `control` mounted and unfocused beside another control, which
/// holds the keyboard if `held_elsewhere`.
fn focuses_while(task: Task<Message>, control: &widget::Id, held_elsewhere: bool) -> bool {
    use iced::advanced::widget::operation::{Focusable, Outcome};
    use iced::futures::{FutureExt, StreamExt};
    struct Control(bool);
    impl Focusable for Control {
        fn is_focused(&self) -> bool {
            self.0
        }
        fn focus(&mut self) {
            self.0 = true;
        }
        fn unfocus(&mut self) {
            self.0 = false;
        }
    }
    let Some(mut stream) = iced::runtime::task::into_stream(task) else {
        return false;
    };
    let mut asked = Control(false);
    let mut elsewhere = Control(held_elsewhere);
    let other = widget::Id::new("ceditor.test.elsewhere");
    while let Some(Some(action)) = stream.next().now_or_never() {
        let iced::runtime::Action::Widget(mut operation) = action else {
            continue;
        };
        loop {
            operation.focusable(Some(&other), iced::Rectangle::default(), &mut elsewhere);
            operation.focusable(Some(control), iced::Rectangle::default(), &mut asked);
            match operation.finish() {
                Outcome::Chain(next) => operation = next,
                _ => break,
            }
        }
    }
    asked.0
}

/// Escape or Close closes the notices back on their control, rather
/// than leaving the keyboard nowhere; a press outside leaves it where
/// the press put it.
#[test]
fn dismissing_the_notices_returns_to_their_control() {
    let control = widget::Id::new(NOTICES_CONTROL_ID);
    let focuses = |task| focuses(task, &control);

    let mut app = editor();
    app.notice = Some("boom".into());
    drop(app.update(Message::Notices));
    assert!(app.notices_open);
    assert!(focuses(
        app.update(Message::DismissNotices(control.clone()))
    ));
    assert!(!app.notices_open);
    assert!(!focuses(
        app.update(Message::DismissNotices(control.clone()))
    ));

    drop(app.update(Message::Notices));
    assert!(focuses(app.update(Message::Notices)), "its control again");
    drop(app.update(Message::Notices));
    assert!(!focuses(app.update(Message::CloseNotices)), "outside");
    assert!(!app.notices_open);
}

/// An answer to what the reader just did is shown to them; anything that
/// happens on its own waits under the icon.
#[test]
fn an_answer_opens_the_notices_and_a_background_notice_does_not() {
    let close = widget::Id::new(NOTICES_CLOSE_ID);
    let refused = || Err::<Opened, _>("notes.txt: Permission denied".to_owned());

    let mut app = editor();
    app.push_notice("The review list is out of date".into());
    assert!(!app.notices_open);
    let task = app.update(Message::Opened(0, refused()));
    assert!(app.notices_open);
    assert!(focuses(task, &close));
    assert!(app.notices_text().unwrap().contains("Permission denied"));

    let mut app = editor();
    drop(app.update(Message::Chosen(0, Err("no chooser".into()))));
    assert!(app.notices_open);

    let mut app = editor();
    drop(app.report_unopened(vec!["/gone: missing".into()]));
    assert!(app.notices_open);
}

/// Behind a dialog, while closing, or once the reader types on, the answer
/// waits under the icon and nothing takes the keyboard.
#[test]
fn an_answer_never_takes_the_keyboard_from_typing_or_a_dialog() {
    let close = widget::Id::new(NOTICES_CLOSE_ID);
    let refuse = |app: &mut Editor| app.update(Message::Opened(0, Err("refused".into())));
    let press = |modifiers| {
        let mut event = character_key("a", keyboard::key::Code::KeyA);
        if let keyboard::Event::KeyPressed {
            modifiers: held, ..
        } = &mut event
        {
            *held = modifiers;
        }
        Message::Key(event, true)
    };

    let mut typing = editor();
    drop(typing.update(press(keyboard::Modifiers::empty())));
    let mut dialog = editor();
    dialog.settings_open = true;
    let mut closing = editor();
    closing.exiting = true;
    for mut app in [typing, dialog, closing] {
        assert!(!focuses(refuse(&mut app), &close));
        assert!(!app.notices_open);
        assert_eq!(app.notices_text().as_deref(), Some("refused"));
    }

    // A chord is a command, and asking for something else starts over.
    let mut app = editor();
    drop(app.update(press(keyboard::Modifiers::CTRL)));
    assert!(focuses(refuse(&mut app), &close));
    let mut app = editor();
    drop(app.update(press(keyboard::Modifiers::SHIFT)));
    drop(app.update(Message::Chosen(0, Err("no chooser".into()))));
    assert!(app.notices_open);
}

/// Closing a list that opened by itself goes back to the text, not to an
/// icon the reader never pressed.
#[test]
fn closing_an_answer_returns_to_the_text() {
    let control = widget::Id::new(NOTICES_CONTROL_ID);
    let (_parent, _root, mut app, _id) = dirty_tab(false);
    drop(app.update(Message::Chosen(
        app.selection_epoch,
        Err("no chooser".into()),
    )));
    assert!(app.notices_open);
    let task = app.update(Message::DismissNotices(control.clone()));
    assert!(!app.notices_open);
    assert!(!focuses(task, &control));

    // Opened by hand afterwards, it goes back to its control as ever.
    drop(app.update(Message::Notices));
    assert!(focuses(
        app.update(Message::DismissNotices(control.clone())),
        &control
    ));
}

/// A launch that names a missing file opens the list over the others, which
/// go on opening behind it.
#[test]
fn files_go_on_opening_behind_the_notices() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let task = app.add(Editor::resolve_open(root.join("a.txt")).unwrap(), true);
    let id = app.active.unwrap();
    drop(app.report_unopened(vec!["/gone: missing".into()]));
    assert!(app.notices_open);
    run_tasks(&mut app, task);
    assert_eq!(
        app.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("saved\n")
    );
}

/// When the last notice clears on its own while the popover is open,
/// "Dismiss notices" goes, and the keyboard that was on it lands on the
/// popover's close button rather than nowhere. Focus already elsewhere
/// stays there, and while a notice remains, or once the popover is
/// closed, focus is left alone.
#[test]
fn the_keyboard_moves_to_close_when_dismiss_notices_goes() {
    let close = widget::Id::new(NOTICES_CLOSE_ID);
    // A Git operation that finishes cleanly clears the last notice.
    let finished = |app: &mut Editor, id| {
        app.tab_mut(id).unwrap().mutation = Some(MutationKind::Stage);
        app.update(Message::Mutation(
            id,
            Ok(MutationOutcome::Applied { paths: Vec::new() }),
        ))
    };
    let open = |notice: &str| {
        let mut app = editor();
        let id = add(&mut app, "/workspace", None);
        app.set_notice(NoticeSource::Git("/workspace".into()), Some(notice.into()));
        drop(app.update(Message::Notices));
        assert!(app.notices_open);
        (app, id)
    };

    let (mut app, id) = open("Pushing needs your approval");
    let task = finished(&mut app, id);
    assert!(!app.has_notices());
    assert!(app.notices_open, "the popover stays open on No notices");
    assert!(focuses(task, &close));

    let (mut app, id) = open("Pushing needs your approval");
    assert!(
        !focuses_while(finished(&mut app, id), &close, true),
        "the keyboard is already elsewhere, such as in the editor"
    );

    let (mut app, id) = open("Pushing needs your approval");
    app.tab_mut(id).unwrap().lsp_error = Some("rust-analyzer exited".into());
    assert!(
        !focuses(finished(&mut app, id), &close),
        "a notice is left, and Dismiss notices with it"
    );

    let (mut app, id) = open("Pushing needs your approval");
    drop(app.update(Message::Notices));
    assert!(!app.notices_open);
    assert!(
        !focuses(finished(&mut app, id), &close),
        "the popover is closed"
    );
}

#[test]
fn notices_control_hides_when_there_is_nothing_to_show() {
    let app = editor();
    assert!(app.notices_control().is_none());

    let mut with_notice = editor();
    with_notice.notice = Some("boom".into());
    assert!(with_notice.notices_control().is_some());

    let mut open_empty = editor();
    open_empty.notices_open = true;
    assert!(open_empty.notices_control().is_some());
}

#[test]
fn toggling_the_sidebar_flips_visibility() {
    let mut app = editor();
    assert!(app.sidebar_open);
    drop(app.update(Message::ToggleSidebar));
    assert!(!app.sidebar_open);
    let closing = app
        .sidebar_transition
        .expect("closing must animate like the cagents inspector");
    assert_eq!(closing.to, 0.0);
    drop(app.update(Message::Frame(Instant::now() + SIDEBAR_TRANSITION_DURATION)));
    assert!(app.sidebar_transition.is_none());
    assert_eq!(app.sidebar_progress(), 0.0);
    drop(app.update(Message::ToggleSidebar));
    assert!(app.sidebar_open);
    assert!(app.sidebar_transition.is_some());
}

#[test]
fn sidebar_can_switch_to_changes_for_a_git_tab() {
    let mut app = editor();
    assert_eq!(app.sidebar_panel, WorktreePanel::Files);
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
            panel: WorktreePanel::Changes,
        })),
    );
    assert_eq!(app.sidebar_panel, WorktreePanel::Changes);
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
            panel: WorktreePanel::Files,
        })),
    );
    assert_eq!(app.sidebar_panel, WorktreePanel::Files);
}

#[test]
fn settings_opens_from_the_sidebar_footer() {
    let mut app = editor();
    assert!(!app.settings_open);
    drop(app.update(Message::Sidebar(SidebarAction::OpenSettings)));
    assert!(app.settings_open);
    drop(app.update(Message::Settings));
    assert!(!app.settings_open);
}

#[test]
fn tabs_shrink_with_their_count_and_hold_their_width_under_the_pointer() {
    let mut app = editor();
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Measured(1_500.0))));
    let ids: Vec<_> = (0..3)
        .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
        .collect();
    let roomy = app.tab_width();
    assert!(
        roomy >= 136.0,
        "three tabs keep a comfortable width: {roomy}"
    );
    for index in 3..11 {
        add(&mut app, "/workspace", Some(&format!("{index}.rs")));
    }
    let crowded = app.tab_width();
    assert!(crowded < roomy, "eleven tabs share the strip: {crowded}");
    assert!(crowded >= cagents_ui_kit::tab_strip::SHRUNK_TAB_WIDTH);
    // Closing under the pointer keeps the width, so the next close
    // control comes to rest where the pointer is.
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Hover(true))));
    drop(app.update(Message::CloseTab(ids[0])));
    assert_eq!(app.tab_width(), crowded);
    // A tab added under the pointer, by its New note control, is
    // made room for, and closes after it hold that width again.
    for index in 11..14 {
        add(&mut app, "/workspace", Some(&format!("{index}.rs")));
    }
    let added = app.tab_width();
    drop(app.update(Message::CloseTab(ids[1])));
    assert_eq!(app.tab_width(), added);
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Hover(false))));
    assert!(app.tab_width() > added);
}

#[test]
fn selecting_a_tab_scrolls_only_when_it_is_out_of_view() {
    let mut app = editor();
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Measured(600.0))));
    let ids: Vec<_> = (0..11)
        .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
        .collect();
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Scrolled(0.0))));
    drop(app.update(Message::Select(ids[1])));
    assert!(
        app.reveal_active_tab().units() == 0,
        "a tab in view stays put"
    );
    drop(app.update(Message::Select(ids[10])));
    assert!(
        app.reveal_active_tab().units() > 0,
        "a tab out of view scrolls"
    );
    // A window too narrow to show it brings the active tab back into view.
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Scrolled(0.0))));
    drop(app.update(Message::Select(ids[3])));
    assert_eq!(app.reveal_active_tab().units(), 0);
    assert!(
        app.tab_strip_event(chrome::TabStripEvent::Measured(220.0))
            .units()
            > 0
    );
    // A wider one leaves the strip where it was scrolled.
    assert_eq!(
        app.tab_strip_event(chrome::TabStripEvent::Measured(600.0))
            .units(),
        0
    );
}

#[test]
fn escape_backs_out_of_settings_and_the_close_prompt() {
    let escape = || {
        Message::Key(
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            false,
        )
    };
    let mut app = editor();
    drop(app.update(Message::Settings));
    drop(app.update(Message::Key(
        named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
        true,
    )));
    assert!(
        app.settings_open,
        "a menu or field that took Escape goes first"
    );
    app.settings_reset_confirm = true;
    drop(app.update(escape()));
    assert!(app.settings_open, "the pending reset goes first");
    assert!(!app.settings_reset_confirm);
    drop(app.update(escape()));
    assert!(!app.settings_open);

    let id = add(&mut app, "/workspace", Some("a.rs"));
    app.closing = Some(id);
    drop(app.update(escape()));
    assert_eq!(app.closing, None);
    assert!(app.tab(id).is_some(), "the tab stays open");
}

#[test]
fn the_window_title_names_the_active_file_its_folder_and_unsaved_changes() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("notes.txt"), "saved\n").unwrap();
    let mut app = configured(&directory);
    assert_eq!(app.window_title(), "ceditor");
    let root = directory.path().to_str().unwrap();
    let folder = directory
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    add(&mut app, root, None);
    assert_eq!(app.window_title(), format!("{folder} — ceditor"));
    let file = add(&mut app, root, Some("notes.txt"));
    load_selected(&mut app, file);
    assert_eq!(
        app.window_title(),
        format!("notes.txt — {folder} — ceditor")
    );
    paste(&mut app, file, "unsaved ");
    assert_eq!(
        app.window_title(),
        format!("• notes.txt — {folder} — ceditor")
    );
    // A file named as another tab's is told apart as its tab is.
    std::fs::create_dir(directory.path().join("sub")).unwrap();
    std::fs::write(directory.path().join("sub/notes.txt"), "other\n").unwrap();
    add(&mut app, root, Some("sub/notes.txt"));
    assert_eq!(
        app.window_title(),
        format!("notes.txt · sub — {folder} — ceditor")
    );
}

#[test]
fn the_tab_that_slides_under_the_pointer_after_a_close_is_the_hovered_one() {
    let mut app = editor();
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Measured(1_500.0))));
    let ids: Vec<_> = (0..11)
        .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
        .collect();
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::Hover(true))));
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::HoverTab(ids[3]))));
    drop(app.update(Message::CloseTab(ids[3])));
    assert!(
        app.tab_hovered(ids[4]),
        "the next tab's close control is under the pointer"
    );
    // The last tab leaves nothing in its place.
    drop(app.update(Message::TabStrip(chrome::TabStripEvent::HoverTab(ids[10]))));
    drop(app.update(Message::CloseTab(ids[10])));
    assert!(app.tabs.iter().all(|tab| !app.tab_hovered(tab.id)));
}

#[test]
fn filter_files_brings_a_hidden_file_list_into_view() {
    let mut app = editor();
    let plain = add(&mut app, "/plain", None);
    app.sidebar_panel = WorktreePanel::Changes;
    drop(app.filter_files());
    assert_eq!(
        app.sidebar_panel,
        WorktreePanel::Changes,
        "a folder without Git leaves the Git tabs' panel alone"
    );
    assert!(app.tab(plain).unwrap().navigation.files_filter_open());

    let id = add(&mut app, "/workspace", None);
    app.tab_mut(id).unwrap().git = true;
    drop(app.update(Message::ToggleSidebar));
    assert!(!app.sidebar_open);
    let task = app.filter_files().unwrap();
    assert!(app.sidebar_open);
    assert_eq!(app.sidebar_panel, WorktreePanel::Files);
    assert!(app.tab(id).unwrap().navigation.files_filter_open());
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .cloned()
        .unwrap();
    assert!(focuses(task, &sidebar::files_filter_focus_id(&key)));
    // The sidebar mounts at once, so the filter is there to take focus.
    assert!(app.sidebar_mounted());
    // Pressed again with the list hidden, the filter stays open.
    drop(app.update(Message::ToggleSidebar));
    drop(app.filter_files());
    assert!(app.sidebar_open);
    assert!(app.tab(id).unwrap().navigation.files_filter_open());
    // With the list in view it toggles, as the list's own control does.
    drop(app.filter_files());
    assert!(!app.tab(id).unwrap().navigation.files_filter_open());
}

#[test]
fn worktrees_are_offered_only_where_they_mean_something() {
    let mut app = editor();
    assert!(!app.worktrees_relevant(), "the empty window");
    let id = add(&mut app, "/workspace", Some("a.rs"));
    assert!(!app.worktrees_relevant(), "a folder without Git");
    app.tab_mut(id).unwrap().git = true;
    assert!(app.worktrees_relevant());
    app.tab_mut(id).unwrap().git = false;
    app.checkout_history_open = true;
    assert!(app.worktrees_relevant(), "while its history is open");
    app.checkout_history_open = false;
    app.checkout_history = vec![cagents::repository::WorktreeOperationReport {
        operation_id: cagents::model::OperationId::new(),
        generation: 1,
        request: None,
        state: cagents::repository::WorktreeOperationState::Prepared,
        outcome: None,
        detail: String::new(),
        created_at_unix_ms: 0,
    }];
    assert!(app.worktrees_relevant(), "once there is a history");
}

#[test]
fn settings_category_selection_works_while_settings_is_open() {
    let mut app = editor();
    app.settings_open = true;
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard)));
    assert_eq!(app.settings_category, SettingsCategory::Keyboard);
}

/// Runs the preference write `update` handed to the blocking pool. Unit
/// tests have no executor to drain a `Task`, and the persisted bytes are
/// the contract under test.
fn flush_settings(app: &mut Editor) {
    app.capture_settings(false).run().unwrap();
}

fn flush_assistance(app: &mut Editor) {
    let settings = app.settings_write();
    let enabled = app.language_server_assistance;
    app.capture_preference(PreferenceWrite::Assistance { settings, enabled })
        .run()
        .unwrap();
}

fn flush_session(app: &mut Editor) {
    let session = app.session();
    app.capture_preference(PreferenceWrite::Session(session))
        .run()
        .unwrap();
}

#[test]
fn a_second_editors_preference_save_keeps_the_first_editors_change() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);

    first.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut first);
    second.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
    flush_settings(&mut second);

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(persisted.editor_wrap_lines, !defaults.editor_wrap_lines);
    assert_eq!(
        persisted.editor_syntax_theme,
        settings::EditorSyntaxTheme::Mocha
    );
}

#[test]
fn a_preference_save_keeps_another_editors_cleared_value() {
    let directory = tempfile::tempdir().unwrap();
    let initial = AppSettings {
        editor_font_size: Some(18.0),
        ..AppSettings::default()
    };
    settings::save(directory.path().join("settings.toml"), &initial).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);

    first.settings.editor_font_size = None;
    flush_settings(&mut first);
    second.settings.editor_auto_save = !initial.editor_auto_save;
    flush_settings(&mut second);

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(persisted.editor_font_size, None);
    assert_eq!(persisted.editor_auto_save, !initial.editor_auto_save);
}

#[test]
fn the_base_advances_only_after_a_successful_save() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut app = loaded(&directory);

    app.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut app);
    assert_eq!(
        settings::load(&app.settings_path)
            .unwrap()
            .editor_wrap_lines,
        !defaults.editor_wrap_lines
    );
    app.settings.editor_wrap_lines = defaults.editor_wrap_lines;
    flush_settings(&mut app);
    assert_eq!(
        settings::load(&app.settings_path)
            .unwrap()
            .editor_wrap_lines,
        defaults.editor_wrap_lines
    );

    app.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    let path = app.settings_path.clone();
    app.settings_path = directory.path().join("blocked");
    std::fs::create_dir(&app.settings_path).unwrap();
    assert!(app.capture_settings(false).run().is_err());
    app.settings_path = path;
    flush_settings(&mut app);
    assert_eq!(
        settings::load(&app.settings_path)
            .unwrap()
            .editor_wrap_lines,
        !defaults.editor_wrap_lines
    );
}

#[test]
fn reset_all_settings_replaces_the_file_whole() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);

    first.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut first);
    second.settings.editor_auto_save = !defaults.editor_auto_save;
    flush_settings(&mut second);
    first.settings_open = true;
    drop(first.update(Message::ResetSettings));
    let task = first.update(Message::ResetSettings);
    run_tasks(&mut first, task);

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(
        toml::Value::try_from(persisted).unwrap(),
        toml::Value::try_from(defaults).unwrap()
    );
}

#[test]
fn a_save_that_overtakes_a_reset_still_resets() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);
    second.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut second);

    first.settings = AppSettings::default();
    let reset = first.capture_settings(true);
    first.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
    let newer = first.capture_settings(false);
    // The blocking pool finishes the newer capture first; the reset it
    // supersedes is then dropped, so the newer write must carry it.
    newer.run().unwrap();
    reset.run().unwrap();

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(persisted.editor_wrap_lines, defaults.editor_wrap_lines);
    assert_eq!(
        persisted.editor_syntax_theme,
        settings::EditorSyntaxTheme::Mocha
    );

    // Once the reset is written, later saves merge again.
    second.settings.editor_auto_save = !defaults.editor_auto_save;
    flush_settings(&mut second);
    first.settings.editor_font_size = Some(17.0);
    first.capture_settings(false).run().unwrap();
    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(persisted.editor_auto_save, !defaults.editor_auto_save);
    assert_eq!(persisted.editor_font_size, Some(17.0));
}

#[test]
fn a_save_after_a_failed_reset_still_resets() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);
    second.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut second);

    let path = first.settings_path.clone();
    first.settings_path = directory.path().join("blocked");
    std::fs::create_dir(&first.settings_path).unwrap();
    first.settings = AppSettings::default();
    assert!(first.capture_settings(true).run().is_err());
    first.settings_path = path;
    // The reset never reached the disk, so the next save must still
    // replace the file rather than merge over another editor's change.
    first.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
    first.capture_settings(false).run().unwrap();

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(persisted.editor_wrap_lines, defaults.editor_wrap_lines);
    assert_eq!(
        persisted.editor_syntax_theme,
        settings::EditorSyntaxTheme::Mocha
    );
}

#[test]
fn an_assistance_save_after_a_failed_reset_completes_the_reset() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);
    second.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut second);

    let path = first.settings_path.clone();
    first.settings_path = directory.path().join("blocked");
    std::fs::create_dir(&first.settings_path).unwrap();
    first.settings = AppSettings::default();
    assert!(first.capture_settings(true).run().is_err());
    first.settings_path = path;
    // Storage recovers and the next write this editor makes is the
    // assistance preference, which also carries settings.toml.
    first.language_server_assistance = true;
    flush_assistance(&mut first);

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(
        toml::Value::try_from(persisted).unwrap(),
        toml::Value::try_from(defaults).unwrap()
    );
    assert!(crate::preferences::load_language_server_assistance(&first.settings_path).unwrap());
}

#[test]
fn an_older_assistance_capture_keeps_newer_settings_and_writes_its_flag() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut app = loaded(&directory);

    app.language_server_assistance = true;
    let settings = app.settings_write();
    let older = app.capture_preference(PreferenceWrite::Assistance {
        settings,
        enabled: true,
    });
    app.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    let newer = app.capture_settings(false);
    // The blocking pool finishes the newer settings capture first.
    newer.run().unwrap();
    older.run().unwrap();

    assert_eq!(
        settings::load(&app.settings_path)
            .unwrap()
            .editor_wrap_lines,
        !defaults.editor_wrap_lines
    );
    assert!(crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
}

#[test]
fn an_assistance_save_keeps_another_editors_preference_change() {
    let directory = tempfile::tempdir().unwrap();
    let defaults = AppSettings::default();
    settings::save(directory.path().join("settings.toml"), &defaults).unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);

    first.settings.editor_wrap_lines = !defaults.editor_wrap_lines;
    flush_settings(&mut first);
    second.settings.editor_syntax_theme = settings::EditorSyntaxTheme::Mocha;
    second.language_server_assistance = true;
    flush_assistance(&mut second);
    second.settings.editor_syntax_theme = defaults.editor_syntax_theme;
    flush_settings(&mut second);

    let persisted = settings::load(&first.settings_path).unwrap();
    assert_eq!(persisted.editor_wrap_lines, !defaults.editor_wrap_lines);
    assert_eq!(persisted.editor_syntax_theme, defaults.editor_syntax_theme);
    assert!(crate::preferences::load_language_server_assistance(&second.settings_path).unwrap());
}

/// The problems panel takes no room from a file with no problems, opens
/// with the first, and then stays through problems clearing and a
/// Reload that keeps the buffer, until the file closes.
#[test]
fn the_problems_panel_opens_once_and_holds_its_room_until_the_file_closes() {
    use cagents_ui_kit::lsp::{LspRange, LspSeverity};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.rs"), "first\nsecond\n").unwrap();
    let opened = || {
        let mut app = editor();
        app.language_server_assistance = true;
        app.lsp = LspManager::new(app.settings.language_servers.clone());
        let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, directory.path(), "a.rs");
        let doc = app.tab(id).unwrap().runtime.lsp_document().unwrap();
        (app, id, doc)
    };
    let publish = |app: &mut Editor, doc, problems: usize| {
        let generation = app.lsp.generation();
        let version = app.lsp.document_version(doc).unwrap();
        let items = (0..problems)
            .map(|_| {
                LspDiagnostic::new(
                    LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 3)),
                    LspSeverity::Error,
                    "standing error".into(),
                    None,
                    None,
                )
            })
            .collect();
        drop(app.update(Message::Lsp(
            generation,
            Some(LspEvent::Diagnostics {
                doc,
                version,
                items,
            }),
        )));
    };

    let (mut app, id, doc) = opened();
    publish(&mut app, doc, 0);
    assert!(!app.tab(id).unwrap().problems_shown);
    publish(&mut app, doc, 1);
    assert!(app.tab(id).unwrap().problems_shown);
    publish(&mut app, doc, 0);
    assert!(app.tab(id).unwrap().problems_shown);
    app.close_document(id);
    assert!(!app.tab(id).unwrap().problems_shown);

    let (mut app, id, doc) = opened();
    publish(&mut app, doc, 1);
    drop(app.update(Message::Repository(RepositoryAction::Reload { card: id })));
    let tab = app.tab(id).unwrap();
    assert!(tab.runtime.retains_reload_buffer());
    assert!(tab.attachment.document.is_none());
    assert!(tab.problems_shown);
    // The read lands and the server is given the same file again: the
    // panel keeps its room while the server checks it.
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: directory.path().to_path_buf(),
                path: "a.rs".into(),
                generation: 2,
            },
            result: cagents_ui_kit::editor::load_file(
                directory.path(),
                Path::new("a.rs"),
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
    let tab = app.tab(id).unwrap();
    assert!(!tab.runtime.retains_reload_buffer());
    assert!(tab.attachment.document.is_some());
    assert!(tab.problems_shown);

    // Turning assistance off during a Reload's read ends the panel too:
    // no server will be given the file once it lands.
    let (mut app, id, doc) = opened();
    publish(&mut app, doc, 1);
    drop(app.update(Message::Repository(RepositoryAction::Reload { card: id })));
    drop(app.set_language_server_assistance(false));
    let tab = app.tab(id).unwrap();
    assert!(tab.runtime.retains_reload_buffer());
    assert!(!tab.problems_shown && tab.lsp_path.is_none());
}

#[test]
fn lsp_diagnostics_reach_standalone_editor_navigation_and_follow_edits() {
    use cagents_ui_kit::lsp::{LspError, LspRange, LspSeverity};
    use cagents_ui_kit::repository_widget::EditorLspAction;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();
    let directory = tempfile::tempdir().unwrap();
    let original = "first\nsecond\nthird\n";
    std::fs::write(directory.path().join("a.rs"), original).unwrap();
    let mut app = editor();
    app.language_server_assistance = true;
    app.lsp = LspManager::new(app.settings.language_servers.clone());
    let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
    file_loaded(&mut app, id, directory.path(), "a.rs");
    let doc = app.tab(id).unwrap().runtime.lsp_document().unwrap();
    // Discovery stays pending: this tests real application routing and
    // protocol version fences without launching any language server.
    assert_eq!(app.lsp.document_version(doc), Some(1));
    let generation = app.lsp.generation();
    let diagnostic = |line| {
        LspDiagnostic::new(
            LspRange::new(LspPosition::new(line, 0), LspPosition::new(line, 3)),
            LspSeverity::Error,
            "standing error".into(),
            None,
            None,
        )
    };
    let publish = |version, line| {
        Message::Lsp(
            generation,
            Some(LspEvent::Diagnostics {
                doc,
                version,
                items: vec![diagnostic(line)],
            }),
        )
    };
    let next = || {
        Message::Repository(RepositoryAction::Language {
            card: id,
            action: EditorLspAction::Diagnostic(true),
        })
    };
    drop(app.update(publish(1, 2)));
    assert!(
        app.tab(id)
            .unwrap()
            .runtime
            .diagnostic_navigation_available()
    );
    drop(app.update(next()));
    assert_eq!(
        app.tab(id).unwrap().runtime.cursor_position(),
        Some(LspPosition::new(2, 0))
    );

    app.tab_mut(id)
        .unwrap()
        .runtime
        .move_cursor_to(LspPosition::new(0, 0));
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "// before\n".into(),
            ))),
        })),
    );
    assert_eq!(app.lsp.document_version(doc), Some(2));
    assert_eq!(
        app.tab(id).unwrap().attachment.results.diagnostics[0]
            .range
            .start,
        LspPosition::new(3, 0)
    );
    drop(app.update(next()));
    assert_eq!(
        app.tab(id).unwrap().runtime.cursor_position(),
        Some(LspPosition::new(3, 0))
    );

    drop(app.update(publish(1, 0)));
    assert_eq!(
        app.tab(id).unwrap().attachment.results.diagnostics[0]
            .range
            .start,
        LspPosition::new(3, 0)
    );
    drop(app.update(publish(2, 1)));
    drop(app.update(next()));
    assert_eq!(
        app.tab(id).unwrap().runtime.cursor_position(),
        Some(LspPosition::new(1, 0))
    );
    drop(app.update(Message::Lsp(
        generation,
        Some(LspEvent::DocumentDesynced {
            doc,
            version: 2,
            error: LspError::InconsistentEdits,
        }),
    )));
    assert!(
        app.tab(id)
            .unwrap()
            .attachment
            .results
            .diagnostics
            .is_empty()
    );
    assert!(
        !app.tab(id)
            .unwrap()
            .runtime
            .diagnostic_navigation_available()
    );
    drop(app.update(publish(2, 1)));
    assert!(
        app.tab(id)
            .unwrap()
            .runtime
            .diagnostic_navigation_available()
    );
    app.close_document(id);
    assert!(
        app.tab(id)
            .unwrap()
            .attachment
            .results
            .diagnostics
            .is_empty()
    );
    assert!(
        !app.tab(id)
            .unwrap()
            .runtime
            .diagnostic_navigation_available()
    );
}

#[test]
fn inexact_editor_changes_invalidate_standalone_diagnostics_through_the_real_drain() {
    use cagents_ui_kit::lsp::{LspRange, LspSeverity};
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _entered = executor.enter();
    for (original, published_version, preserves) in [
        ("first\nerror\r", 1, false),
        ("first\nerror\n", 0, false),
        ("first\nerror\n", 1, true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("a.rs"), original).unwrap();
        let mut app = editor();
        app.language_server_assistance = true;
        app.lsp = LspManager::new(app.settings.language_servers.clone());
        let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
        file_loaded(&mut app, id, directory.path(), "a.rs");
        let doc = app.tab(id).unwrap().runtime.lsp_document().unwrap();
        let generation = app.lsp.generation();
        let publish = |version| {
            Message::Lsp(
                generation,
                Some(LspEvent::Diagnostics {
                    doc,
                    version,
                    items: vec![LspDiagnostic::new(
                        LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 5)),
                        LspSeverity::Error,
                        "standing error".into(),
                        None,
                        None,
                    )],
                }),
            )
        };
        drop(app.update(publish(1)));
        let attachment = &mut app.tab_mut(id).unwrap().attachment;
        assert!(attachment.accept_diagnostics(
            attachment.results.diagnostics.clone(),
            published_version,
            Some(published_version),
        ));
        app.tab_mut(id)
            .unwrap()
            .runtime
            .move_cursor_to(LspPosition::new(0, 0));
        drop(
            app.update(Message::Repository(RepositoryAction::EditorAction {
                card: id,
                action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(
                    Arc::new("\n".into()),
                )),
            })),
        );
        assert_eq!(app.lsp.document_version(doc), Some(2));
        assert_eq!(
            app.tab(id)
                .unwrap()
                .attachment
                .results
                .diagnostics
                .is_empty(),
            !preserves
        );
        assert_eq!(
            app.tab(id).unwrap().attachment.diagnostics_version(),
            preserves.then_some(2)
        );
        if preserves {
            assert_eq!(
                app.tab(id).unwrap().attachment.results.diagnostics[0]
                    .range
                    .start,
                LspPosition::new(2, 0)
            );
        }
        assert_eq!(
            app.tab(id)
                .unwrap()
                .runtime
                .diagnostic_navigation_available(),
            preserves
        );
        drop(app.update(publish(1)));
        assert_eq!(
            app.tab(id)
                .unwrap()
                .attachment
                .results
                .diagnostics
                .is_empty(),
            !preserves
        );
        drop(app.update(publish(2)));
        assert!(
            app.tab(id)
                .unwrap()
                .runtime
                .diagnostic_navigation_available()
        );
        assert!(app.diagnostics_are_current(id));
    }
}

#[test]
fn a_jump_into_stale_diagnostics_is_refused_and_explained() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", Some("a.rs"));
    app.tab_mut(id)
        .unwrap()
        .set_lsp_document(Some(LspDocumentId(1)));
    assert!(
        app.tab_mut(id)
            .unwrap()
            .attachment
            .accept_diagnostics(Vec::new(), 3, Some(3))
    );
    // The manager holds no version for that document, so nothing on
    // screen can be vouched for and the caret must not move.
    assert!(!app.diagnostics_are_current(id));
    drop(app.update(Message::Jump(id, LspPosition::new(4, 0))));
    assert_eq!(
        app.notice.as_deref(),
        Some("these diagnostics describe an earlier version of the file"),
    );
}

#[test]
fn find_preferences_load_share_persist_and_reset_across_standalone_tabs() {
    use cagents_ui_kit::ui_controls::FindOption;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
        std::fs::write(root.join(name), "foo FOO\n").unwrap();
    }
    let mut app = configured(&directory);
    app.settings_writable = true;
    app.settings.editor_find_options.case_sensitive = true;
    app.settings.editor_replace_preserve_case = true;
    let first = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    load_selected(&mut app, first);
    let second = add(&mut app, root.to_str().unwrap(), Some("b.rs"));
    load_selected(&mut app, second);
    for id in [first, second] {
        assert_eq!(
            app.tab(id).unwrap().runtime.find_preferences(),
            (app.settings.editor_find_options, true)
        );
    }
    let task = app.update(Message::Repository(RepositoryAction::FindOptionsChanged {
        card: first,
        option: FindOption::Regex,
        enabled: true,
    }));
    run_tasks(&mut app, task);
    let task = app.update(Message::Repository(RepositoryAction::PreserveCaseChanged {
        card: first,
        enabled: false,
    }));
    run_tasks(&mut app, task);
    let persisted = settings::load(&app.settings_path).unwrap();
    assert!(persisted.editor_find_options.case_sensitive);
    assert!(persisted.editor_find_options.regex);
    assert!(!persisted.editor_replace_preserve_case);
    let third = add(&mut app, root.to_str().unwrap(), Some("c.rs"));
    load_selected(&mut app, third);
    for id in [first, second, third] {
        assert_eq!(
            app.tab(id).unwrap().runtime.find_preferences(),
            (persisted.editor_find_options, false)
        );
    }
    let mut reopened = configured(&directory);
    reopened.settings_writable = true;
    reopened.settings = persisted;
    let fourth = add(&mut reopened, root.to_str().unwrap(), Some("d.rs"));
    load_selected(&mut reopened, fourth);
    assert_eq!(
        reopened.tab(fourth).unwrap().runtime.find_preferences(),
        (app.settings.editor_find_options, false)
    );
    app.settings_open = true;
    drop(app.update(Message::ResetSettings));
    let task = app.update(Message::ResetSettings);
    run_tasks(&mut app, task);
    let defaults = AppSettings::default();
    for id in [first, second, third] {
        assert_eq!(
            app.tab(id).unwrap().runtime.find_preferences(),
            (
                defaults.editor_find_options,
                defaults.editor_replace_preserve_case
            )
        );
    }
    let reset = settings::load(&app.settings_path).unwrap();
    assert_eq!(reset.editor_find_options, defaults.editor_find_options);
    assert_eq!(
        reset.editor_replace_preserve_case,
        defaults.editor_replace_preserve_case
    );
}

#[test]
fn ignoring_whitespace_is_shared_persisted_and_reset_across_standalone_tabs() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for name in ["a.rs", "b.rs", "c.rs"] {
        std::fs::write(root.join(name), "fn main() {}\n").unwrap();
    }
    let mut app = configured(&directory);
    app.settings_writable = true;
    let first = add(&mut app, root.to_str().unwrap(), Some("a.rs"));
    load_selected(&mut app, first);
    let second = add(&mut app, root.to_str().unwrap(), Some("b.rs"));
    load_selected(&mut app, second);
    let ignores = |app: &Editor, id| app.tab(id).unwrap().runtime.diff_ignore_whitespace();
    assert!(!ignores(&app, first) && !ignores(&app, second));
    let task = app.update(Message::Repository(
        RepositoryAction::SetDiffIgnoreWhitespace {
            card: first,
            ignore: true,
        },
    ));
    run_tasks(&mut app, task);
    assert!(
        settings::load(&app.settings_path)
            .unwrap()
            .diff_ignore_whitespace
    );
    let third = add(&mut app, root.to_str().unwrap(), Some("c.rs"));
    load_selected(&mut app, third);
    for id in [first, second, third] {
        assert!(ignores(&app, id));
    }
    app.settings_open = true;
    drop(app.update(Message::ResetSettings));
    let task = app.update(Message::ResetSettings);
    run_tasks(&mut app, task);
    for id in [first, second, third] {
        assert!(!ignores(&app, id));
    }
}

#[test]
fn sidebar_resize_clamps_and_persists_the_width() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    app.settings_path = directory.path().join("settings.toml");
    app.settings_writable = true;
    drop(app.update(Message::Sidebar(SidebarAction::Resize { width: 9999.0 })));
    assert_eq!(app.sidebar_width(), sidebar::EXPANDED_WIDTH_MAX);
    drop(app.update(Message::Sidebar(SidebarAction::ResizeFinished)));
    flush_settings(&mut app);
    let persisted = settings::load(&app.settings_path).unwrap();
    assert_eq!(persisted.sidebar_width, sidebar::EXPANDED_WIDTH_MAX);
}

#[test]
fn assistance_opt_in_and_disable_leave_the_open_buffer_intact() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.rs"), "fn main() {}\n").unwrap();
    let mut app = editor();
    app.settings_path = directory.path().join("settings.toml");
    assert!(!crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
    app.settings_writable = true;
    for server in &mut app.settings.language_servers {
        server.command = vec![
            directory
                .path()
                .join("missing-server")
                .to_string_lossy()
                .into_owned(),
        ];
    }
    app.lsp = LspManager::new(app.settings.language_servers.clone());
    let id = add(&mut app, directory.path().to_str().unwrap(), Some("a.rs"));
    files_loaded(&mut app, id);
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: directory.path().to_path_buf(),
                path: "a.rs".into(),
                generation: 1,
            },
            result: cagents_ui_kit::editor::load_file(
                directory.path(),
                Path::new("a.rs"),
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
    assert!(app.tab(id).unwrap().runtime.lsp_document().is_none());
    assert!(app.tab(id).unwrap().lsp_error.is_none());
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "// unsaved\n".into(),
            ))),
        })),
    );
    drop(app.update(Message::LanguageServerAssistance(true)));
    let first_document = app.tab(id).unwrap().runtime.lsp_document().unwrap();
    assert!(app.tab(id).unwrap().lsp_error.is_some());
    flush_assistance(&mut app);
    assert!(crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
    drop(app.update(Message::LanguageServerAssistance(false)));
    assert!(app.tab(id).unwrap().runtime.lsp_document().is_none());
    flush_assistance(&mut app);
    assert!(!crate::preferences::load_language_server_assistance(&app.settings_path).unwrap());
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("a.rs"))
    );
    drop(app.update(Message::LanguageServerAssistance(true)));
    assert_ne!(
        app.tab(id).unwrap().runtime.lsp_document(),
        Some(first_document)
    );
    assert!(app.tab(id).unwrap().runtime.lsp_document().is_some());
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    drop(app.update(Message::LanguageServerAssistance(false)));
}

#[test]
fn closing_notices_preserves_failure_evidence_until_dismissal() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", Some("a.rs"));
    let doc = LspDocumentId(1);
    app.tab_mut(id).unwrap().set_lsp_document(Some(doc));
    app.lsp = LspManager::new(cagents::settings::AppSettings::default().language_servers);
    let language = app.lsp.language_for(Path::new("/workspace/a.rs")).unwrap();
    // With no async runtime, the real manager refuses registration. Its
    // reason has no SessionHandle and must survive the delivery fence.
    let status = app.lsp.open(
        doc,
        Path::new("/workspace/a.rs"),
        Path::new("/workspace"),
        language,
        1,
        "",
    );
    let expected = language_server_failure(status).expect("real admission refusal");
    assert_eq!(app.lsp.status(doc), LspStatus::Disabled);
    let event = app.lsp.events().try_recv().unwrap();
    let generation = app.lsp.generation();
    drop(app.update(Message::Lsp(generation, Some(event.clone()))));
    let evidence = app.tab(id).unwrap().lsp_error.clone().unwrap();
    assert_eq!(evidence, expected);
    drop(app.update(Message::Notices));
    assert!(app.modal_open());
    drop(app.update(Message::CloseNotices));
    assert!(!app.modal_open());
    assert_eq!(app.tab(id).unwrap().lsp_error.as_ref(), Some(&evidence));
    drop(app.update(Message::Notices));
    drop(app.update(Message::Dismiss));
    assert!(app.tab(id).unwrap().lsp_error.is_none());
    assert!(!app.modal_open());
    app.lsp.close(doc);
    drop(app.update(Message::Lsp(generation, Some(event))));
    assert!(
        app.tab(id).unwrap().lsp_error.is_none(),
        "closed producer cannot restore a dismissed error"
    );
}

#[test]
fn language_server_failure_preserves_the_full_stderr_evidence() {
    let failure = language_server_failure(LspStatus::Failed {
        server: "rust-analyzer".into(),
        reason: "initialize failed".into(),
        stderr_tail: vec![
            "toolchain unavailable".into(),
            "infinite recursion detected".into(),
        ],
    })
    .unwrap();
    assert!(failure.contains("initialize failed"));
    assert!(failure.contains("toolchain unavailable\ninfinite recursion detected"));
}

/// A Git tab's header names its branch from the sidebar's row, which
/// follows each snapshot; only a detached `HEAD` is called detached.
#[test]
fn a_git_tab_names_the_branch_each_snapshot_reads() {
    use cagents::repository::HeadState;
    let branch = |name: &str| {
        let mut snapshot = changes_snapshot(Vec::new());
        snapshot.status.head = HeadState::Branch {
            name: name.into(),
            oid: "11".repeat(20),
        };
        snapshot
    };
    let row = |app: &Editor, id: CardId| {
        let tab = app.tab(id).unwrap();
        let worktree = &tab.sidebar.projects[0].worktrees[0];
        (worktree.branch.clone(), worktree.detached)
    };
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    app.tab_mut(id).unwrap().git = true;
    drop(app.refresh_snapshot(id, false));
    drop(app.update(Message::Snapshot(id, Box::new(Ok(branch("main"))))));
    assert_eq!(row(&app, id), (Some("main".into()), false));
    drop(app.refresh_snapshot(id, false));
    drop(app.update(Message::Snapshot(id, Box::new(Ok(branch("feature"))))));
    assert_eq!(row(&app, id), (Some("feature".into()), false));

    let mut unborn = changes_snapshot(Vec::new());
    unborn.status.head = HeadState::Unborn {
        branch: Some("main".into()),
    };
    let fresh = checkout_row(WorktreeId::new(), "/fresh".into(), Some(&unborn));
    assert_eq!(
        (fresh.branch.as_deref(), fresh.detached),
        (Some("main"), false)
    );
    let mut detached = changes_snapshot(Vec::new());
    detached.status.head = HeadState::Detached {
        oid: "22".repeat(20),
    };
    assert!(checkout_row(WorktreeId::new(), "/d".into(), Some(&detached)).detached);
}

#[test]
fn mutation_refresh_discards_superseded_snapshot_results() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    app.tab_mut(id).unwrap().git = true;
    drop(app.refresh_snapshot(id, false));
    drop(app.refresh_snapshot(id, true));
    drop(app.refresh_snapshot(id, true));

    // The old read must not publish even an error after a mutation has
    // requested a replacement.
    drop(app.update(Message::Snapshot(id, Box::new(Err("superseded".into())))));
    assert!(app.notices_text().is_none());
    drop(app.update(Message::Snapshot(id, Box::new(Err("current".into())))));
    assert_eq!(app.notices_text().as_deref(), Some("current"));

    // Several forced requests coalesce to one replacement, not a queue
    // that can keep publishing results after that replacement completes.
    drop(app.update(Message::Snapshot(id, Box::new(Err("unexpected".into())))));
    assert_eq!(app.notices_text().as_deref(), Some("current"));
}

#[test]
fn restoring_git_tabs_shares_worktree_snapshots() {
    use cagents::process::{CommandSpec, ProcessFailure, ProcessOutput, SystemProcessExecutor};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingGit(AtomicUsize);

    impl ProcessExecutor for CountingGit {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.0.fetch_add(1, Ordering::Relaxed);
            SystemProcessExecutor.execute(command, cancellation)
        }
    }

    let repository = git_fixture();
    let root = repository.path().canonicalize().unwrap();
    let subdir = root.join("subdir");
    let nested = root.join("nested");
    for directory in [&subdir, &nested] {
        std::fs::create_dir(directory).unwrap();
    }
    git(&nested, &["init", "-b", "main"]);
    let paths = [
        root.join("tracked.txt"),
        root.join("other.txt"),
        subdir.join("file.txt"),
        nested.join("file.txt"),
    ];
    for path in &paths[1..] {
        std::fs::write(path, "contents\n").unwrap();
    }
    let paths = crate::preferences::Session {
        paths: paths.into(),
        active: Some(2),
        ..Default::default()
    }
    .startup_paths(true);
    let executor = Arc::new(CountingGit::default());
    let opened =
        OpenBatch::new(RepositoryService::new("git", Arc::clone(&executor))).restore(paths);
    let opened: Vec<_> = opened
        .into_iter()
        .map(|restored| (restored.focus, restored.opened.unwrap()))
        .collect();

    // One root lookup per file and seven snapshot calls per worktree, the
    // last locating any stopped merge, rebase or pick.
    assert_eq!(executor.0.load(Ordering::Relaxed), 4 + 2 * 7);
    let snapshot = opened[0].1.snapshot.as_ref().unwrap();
    for (focus, opened) in &opened[..3] {
        assert_eq!(opened.root, root);
        assert!(Arc::ptr_eq(snapshot, opened.snapshot.as_ref().unwrap()));
        assert_eq!(
            *focus,
            opened.file.as_deref() == Some(Path::new("subdir/file.txt"))
        );
    }
    assert_eq!(opened[3].1.root, nested);
    assert!(!Arc::ptr_eq(
        snapshot,
        opened[3].1.snapshot.as_ref().unwrap()
    ));
}

#[test]
fn restoring_git_tabs_detects_a_repository_created_mid_batch() {
    let repository = git_fixture();
    let root = repository.path().canonicalize().unwrap();
    let nested = root.join("nested");
    let directory = nested.join("subdir");
    std::fs::create_dir_all(&directory).unwrap();
    let first = directory.join("first.txt");
    let second = directory.join("second.txt");
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&second, "second").unwrap();

    let mut batch = OpenBatch::new(RepositoryService::system("git"));
    let first = batch.resolve(first).unwrap();
    assert_eq!(first.root, root);
    assert_eq!(
        first.file.as_deref(),
        Some(Path::new("nested/subdir/first.txt"))
    );

    git(&nested, &["init", "-b", "main"]);
    let second = batch.resolve(second).unwrap();
    assert_eq!(second.root, nested);
    assert_eq!(second.file.as_deref(), Some(Path::new("subdir/second.txt")));
    assert!(!Arc::ptr_eq(
        first.snapshot.as_ref().unwrap(),
        second.snapshot.as_ref().unwrap(),
    ));
}

#[test]
fn opening_git_metadata_uses_the_registered_worktree() {
    let repository = git_fixture();
    let root = repository.path().canonicalize().unwrap();
    let opened = Editor::resolve_open(root.join(".git")).unwrap();
    assert_eq!(opened.root, root);
    assert!(opened.file.is_none());
    assert!(opened.snapshot.is_some());
}

#[test]
fn restoring_tabs_skips_missing_files_without_losing_order_or_selection() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let first = root.join("z.txt");
    let last = root.join("a.txt");
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&last, "last").unwrap();
    let session = crate::preferences::Session {
        paths: vec![first.clone(), root.join("missing.txt"), last.clone()],
        active: Some(2),
        sidebar_open: true,
        expanded_directories: Default::default(),
        languages: Default::default(),
        ..Default::default()
    };
    let opened = Editor::resolve_startup(session.startup_paths(true));
    let mut app = editor();
    app.restoring_session = true;
    drop(app.update(Message::SessionOpened(0, opened, Vec::new())));
    assert_eq!(
        app.session(),
        crate::preferences::Session {
            paths: vec![first, last],
            active: Some(1),
            sidebar_open: true,
            expanded_directories: Default::default(),
            languages: Default::default(),
            views: Default::default(),
            window: app.session().window,
        }
    );
}

#[test]
fn opened_raw_byte_tabs_persist_and_restore_real_session_files() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let normal = root.join("normal.txt");
    let raw = root.join(OsString::from_vec(b"raw-\xff.txt".to_vec()));
    std::fs::write(&normal, "normal contents\n").unwrap();
    std::fs::write(&raw, "raw contents\n").unwrap();
    let mut app = configured(&directory);
    for (path, contents) in [(&normal, "normal contents\n"), (&raw, "raw contents\n")] {
        drop(app.update(Message::DocumentOpened(
            0,
            None,
            Editor::resolve_open(path.clone()),
        )));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        assert_eq!(
            app.tab(id).unwrap().runtime.editor_text().as_deref(),
            Some(contents)
        );
        flush_session(&mut app);
    }
    let saved = crate::preferences::load_session(&app.settings_path).unwrap();
    assert_eq!(saved.paths, vec![normal, raw]);
    assert_eq!(saved.active, Some(1));
    let opened = Editor::resolve_startup(saved.startup_paths(true));
    let mut restored = configured(&directory);
    restored.restoring_session = true;
    drop(restored.update(Message::SessionOpened(0, opened, Vec::new())));
    assert_eq!(restored.session(), saved);
    let id = restored.active.unwrap();
    load_selected(&mut restored, id);
    assert_eq!(
        restored.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("raw contents\n")
    );
    flush_session(&mut restored);
    assert_eq!(
        crate::preferences::load_session(&restored.settings_path).unwrap(),
        saved
    );
}

#[test]
fn explicit_startup_file_is_selected_without_duplicating_a_restored_tab() {
    let mut app = editor();
    let opened = |file: &str| {
        Ok(Opened {
            root: "/workspace".into(),
            file: Some(file.into()),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        })
    };
    drop(app.update(Message::SessionOpened(
        0,
        vec![
            restored_tab(false, opened("a.rs")),
            restored_tab(false, opened("b.rs")),
        ],
        vec![(None, opened("a.rs"))],
    )));
    assert_eq!(
        app.session(),
        crate::preferences::Session {
            paths: vec!["/workspace/a.rs".into(), "/workspace/b.rs".into()],
            active: Some(0),
            sidebar_open: true,
            expanded_directories: Default::default(),
            languages: Default::default(),
            views: Default::default(),
            window: app.session().window,
        }
    );
}

#[test]
fn a_later_launch_brings_forward_what_is_open_and_adds_what_is_not() {
    let mut app = editor();
    let a = add(&mut app, "/workspace", Some("a.rs"));
    let folder = add(&mut app, "/other", None);
    let b = add(&mut app, "/workspace", Some("b.rs"));
    let opened = |root: &str, file: Option<&str>| {
        Ok(Opened {
            root: root.into(),
            file: file.map(PathBuf::from),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        })
    };
    let at = |line| {
        Some(LineTarget {
            line,
            column: Some(2),
        })
    };
    // As a request does, each launch starts a selection of its own.
    let launch = |app: &mut Editor, opened| {
        app.selection_epoch += 1;
        let epoch = app.selection_epoch;
        drop(app.update(Message::LaunchOpened(epoch, vec![(None, opened)])));
        epoch
    };

    // The file already open: its tab comes forward, caret at the place.
    launch(&mut app, vec![(at(12), opened("/workspace", Some("a.rs")))]);
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, Some(a));
    assert_eq!(
        app.tab(a).unwrap().pending_file.as_ref().unwrap().line,
        at(12)
    );

    // A folder already open as a tab: that tab, not another.
    launch(&mut app, vec![(None, opened("/other", None))]);
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, Some(folder));

    // A folder whose repository only has file tabs open gets a tab of its
    // own, which is then the one a later launch of it brings forward.
    launch(&mut app, vec![(None, opened("/workspace", None))]);
    assert_eq!(app.tabs.len(), 4);
    let workspace = app.tabs[3].id;
    assert!(![a, folder, b].contains(&workspace));
    assert_eq!(app.active, Some(workspace));
    drop(app.update(Message::Select(a)));
    launch(&mut app, vec![(None, opened("/workspace", None))]);
    assert_eq!(app.tabs.len(), 4);
    assert_eq!(app.active, Some(workspace));

    // Something new joins the end of the strip, in front, at its place;
    // everything that failed is listed.
    let stale = launch(
        &mut app,
        vec![
            (None, Err("/gone/one.rs: No such file or directory".into())),
            (at(3), opened("/workspace", Some("c.rs"))),
            (None, Err("/gone/two.rs: No such file or directory".into())),
        ],
    );
    assert_eq!(app.tabs.len(), 5);
    let c = app.tabs[4].id;
    assert!(![a, folder, b, workspace].contains(&c));
    assert_eq!(app.active, Some(c));
    let pending = app.tab(c).unwrap().pending_file.as_ref().unwrap();
    assert_eq!(pending.path, Path::new("c.rs"));
    assert_eq!(pending.line, at(3));
    let notice = app.notice.as_deref().unwrap();
    assert!(
        notice.contains("2 files or folders couldn't be opened")
            && notice.contains("/gone/one.rs")
            && notice.contains("/gone/two.rs"),
        "{notice}"
    );

    assert!(app.notices_open, "the reader sees what didn't open");
    drop(app.update(Message::CloseNotices));

    // A tab chosen while the launch was opening stays in front.
    drop(app.update(Message::Select(b)));
    assert_ne!(app.selection_epoch, stale);
    drop(app.update(Message::LaunchOpened(
        stale,
        vec![(None, vec![(None, opened("/workspace", Some("d.rs")))])],
    )));
    assert_eq!(app.tabs.len(), 6);
    assert_eq!(app.active, Some(b));

    // What such a launch names may be open already, with no new tab to show.
    for (root, file, told) in [
        (
            "/workspace",
            Some("a.rs"),
            "a.rs is already open in another tab.",
        ),
        ("/other", None, "other is already open in another tab."),
    ] {
        app.notice = None;
        drop(app.update(Message::LaunchOpened(
            stale,
            vec![(None, vec![(None, opened(root, file))])],
        )));
        assert_eq!(app.tabs.len(), 6);
        assert_eq!(app.active, Some(b));
        assert_eq!(app.notice.as_deref(), Some(told));
    }

    // A launch is what the reader asked for now: the notices list it
    // would open behind closes.
    app.notices_open = true;
    launch(&mut app, vec![(None, opened("/other", None))]);
    assert!(!app.notices_open);
    assert_eq!(app.active, Some(folder));
}

/// Sends `targets` to `app` as a later launch hands them over, and returns
/// the observer for its lifecycle transitions.
fn hand_over(
    app: &mut Editor,
    targets: Vec<crate::launch::Target>,
) -> crate::launch::HandoffObserver {
    let (handoff, observer) =
        crate::launch::Handoff::new(crate::launch::Request::new(targets, None));
    drop(app.update(Message::LaunchRequested(handoff)));
    observer
}

fn target(path: &str) -> crate::launch::Target {
    crate::launch::Target {
        path: path.into(),
        line: None,
    }
}

#[test]
fn launches_wait_for_the_saved_tabs_and_for_a_cancelled_close() {
    use crate::launch::HandoffState;

    let mut app = editor();
    // While the saved tabs reopen, a launch moves to Working (not Committed
    // yet) and waits for SessionOpened before resolving and placing its files.
    app.restoring_session = true;
    let deferred = hand_over(&mut app, vec![target("/workspace/later.rs")]);
    assert_eq!(deferred.state(), HandoffState::Working);
    assert_eq!(app.deferred_handoffs.len(), 1);
    assert!(app.tabs.is_empty());
    let task = app.update(Message::SessionOpened(0, Vec::new(), Vec::new()));
    assert!(app.deferred_handoffs.is_empty());
    assert_eq!(app.in_flight_launches.len(), 1);
    assert_eq!(deferred.state(), HandoffState::Working);
    assert!(task.units() > 0);
    let (&launch_id, _) = app.in_flight_launches.iter().next().unwrap();
    drop(app.update(Message::LaunchOpened(
        app.selection_epoch,
        vec![(
            Some(launch_id),
            vec![(
                None,
                Ok(Opened {
                    root: "/workspace".into(),
                    file: Some("later.rs".into()),
                    snapshot: None,
                    language: None,
                    symlinks: Vec::new(),
                }),
            )],
        )],
    )));
    assert_eq!(deferred.state(), HandoffState::Committed);
    assert!(app.in_flight_launches.is_empty());
    assert_eq!(app.tabs.len(), 1);

    // A closing window turns a new launch down immediately, and declines any
    // in-flight external launch so the waiting launcher takes over on exit (or
    // retries on cancel); this window's own startup targets still wait for a
    // cancelled close.
    let a = add(&mut app, "/workspace", Some("a.rs"));
    let in_flight = hand_over(&mut app, vec![target("/workspace/in_flight.rs")]);
    assert_eq!(in_flight.state(), HandoffState::Working);
    let (&in_flight_id, _) = app.in_flight_launches.iter().next().unwrap();
    app.exiting = true;
    app.decline_pending_launches();
    assert_eq!(in_flight.state(), HandoffState::Declined);
    assert!(app.in_flight_launches.is_empty());

    // A stale LaunchOpened for the declined launch is discarded silently
    // (no tab added, no stale error notice).
    app.notice = None;
    drop(app.update(Message::LaunchOpened(
        app.selection_epoch,
        vec![(
            Some(in_flight_id),
            vec![
                (
                    None,
                    Ok(Opened {
                        root: "/workspace".into(),
                        file: Some("in_flight.rs".into()),
                        snapshot: None,
                        language: None,
                        symlinks: Vec::new(),
                    }),
                ),
                (None, Err("/gone/stale.rs: No such file".into())),
            ],
        )],
    )));
    assert_eq!(app.tabs.len(), 2);
    assert!(app.notices_text().is_none());

    // A launch arriving while exiting is declined immediately.
    let while_exiting = hand_over(&mut app, vec![target("/workspace/b.rs")]);
    assert_eq!(while_exiting.state(), HandoffState::Declined);

    // This window's own deferred launch (`None`) still waits for a cancelled close.
    drop(app.update(Message::LaunchOpened(
        app.selection_epoch,
        vec![(
            None,
            vec![(
                None,
                Ok(Opened {
                    root: "/workspace".into(),
                    file: Some("c.rs".into()),
                    snapshot: None,
                    language: None,
                    symlinks: Vec::new(),
                }),
            )],
        )],
    )));
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.deferred_launches, vec![target("/workspace/c.rs")]);
    drop(app.update(Message::CancelClose));
    assert!(app.deferred_launches.is_empty());
    assert_eq!(app.active, Some(a));

    // A close begun while the saved tabs reopen declines external launches
    // and keeps this window's own command-line targets for a cancelled close.
    app.restoring_session = true;
    let restore_external = hand_over(&mut app, vec![target("/workspace/ext.rs")]);
    assert_eq!(restore_external.state(), HandoffState::Working);
    app.exiting = true;
    drop(app.update(Message::SessionOpened(
        0,
        Vec::new(),
        vec![(
            None,
            Ok(Opened {
                root: "/workspace".into(),
                file: Some("d.rs".into()),
                snapshot: None,
                language: None,
                symlinks: Vec::new(),
            }),
        )],
    )));
    assert!(!app.restoring_session);
    assert_eq!(restore_external.state(), HandoffState::Declined);
    assert_eq!(app.deferred_launches, vec![target("/workspace/d.rs")]);
    drop(app.update(Message::CancelClose));
    assert!(app.deferred_launches.is_empty());

    // After cancelling close, a later launch begins working cleanly.
    let after_cancel = hand_over(&mut app, vec![target("/workspace/e.rs")]);
    assert_eq!(after_cancel.state(), HandoffState::Working);
    assert!(app.deferred_launches.is_empty());
}

#[test]
fn close_window_declines_in_flight_handoffs_and_persists_committed_ones() {
    use crate::launch::{Handoff, HandoffState, Request};

    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.owns_session = true;
    let (sender, receiver) = async_channel::bounded(4);
    let extra_receiver_clone = receiver.clone();
    app.launch_requests = Some(receiver);

    // 1. Committed handoff followed immediately by CloseWindow is saved in session.json.
    let committed = hand_over(&mut app, vec![target("/workspace/placed.rs")]);
    let (&placed_id, _) = app.in_flight_launches.iter().next().unwrap();
    drop(app.update(Message::LaunchOpened(
        app.selection_epoch,
        vec![(
            Some(placed_id),
            vec![(
                None,
                Ok(Opened {
                    root: "/workspace".into(),
                    file: Some("placed.rs".into()),
                    snapshot: None,
                    language: None,
                    symlinks: Vec::new(),
                }),
            )],
        )],
    )));
    assert_eq!(committed.state(), HandoffState::Committed);

    // 2. An in-flight handoff plus an unread queued handoff when CloseWindow
    // runs (with no dirty tabs) are both declined, the channel is closed even
    // while `extra_receiver_clone` exists, and `placed.rs` is persisted.
    let in_flight = hand_over(&mut app, vec![target("/workspace/unplaced.rs")]);
    assert_eq!(in_flight.state(), HandoffState::Working);
    let (queued, queued_obs) =
        Handoff::new(Request::new(vec![target("/workspace/queued.rs")], None));
    sender.try_send(queued).unwrap();

    drop(app.update(Message::CloseWindow));
    assert_eq!(in_flight.state(), HandoffState::Declined);
    assert_eq!(queued_obs.state(), HandoffState::Declined);
    assert!(sender.is_closed());
    drop(extra_receiver_clone);

    let saved = crate::preferences::load_session(&app.settings_path).unwrap();
    assert_eq!(saved.paths, vec![PathBuf::from("/workspace/placed.rs")]);
}

#[test]
fn timed_out_handoff_is_dropped_without_opening_duplicate_tabs() {
    use crate::launch::{Handoff, HandoffState, Request};

    let mut app = editor();
    // 1. Timed out before dequeue (LaunchRequested).
    let (stale, stale_obs) = Handoff::new(Request::new(vec![target("/workspace/stale.rs")], None));
    stale_obs.timeout_now();
    assert_eq!(stale_obs.state(), HandoffState::TimedOut);
    drop(app.update(Message::LaunchRequested(stale)));
    assert!(app.in_flight_launches.is_empty());
    assert!(app.tabs.is_empty());

    // 2. Timed out while open_targets was in flight (before LaunchOpened).
    let in_flight_obs = hand_over(&mut app, vec![target("/workspace/slow.rs")]);
    let (&slow_id, _) = app.in_flight_launches.iter().next().unwrap();
    in_flight_obs.timeout_now();
    drop(app.update(Message::LaunchOpened(
        app.selection_epoch,
        vec![(
            Some(slow_id),
            vec![(
                None,
                Ok(Opened {
                    root: "/workspace".into(),
                    file: Some("slow.rs".into()),
                    snapshot: None,
                    language: None,
                    symlinks: Vec::new(),
                }),
            )],
        )],
    )));
    assert!(app.tabs.is_empty());
    assert!(app.in_flight_launches.is_empty());
}

#[test]
fn exit_aborted_by_carried_edits_resumes_deferred_launches() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", Some("a.rs"));
    app.tab_mut(id).unwrap().carried_text = Some((
        PathBuf::from("/workspace/a.rs"),
        UnsavedText::for_test("unsaved"),
    ));
    app.deferred_launches.push(target("/workspace/deferred.rs"));
    app.exiting = true;

    let task = app.continue_exit();
    assert!(!app.exiting);
    assert!(app.deferred_launches.is_empty());
    assert!(task.units() > 0);
}

#[test]
fn multi_group_launch_opened_keeps_focus_on_the_last_group() {
    use crate::launch::HandoffState;

    let mut app = editor();
    let a = add(&mut app, "/workspace", Some("a.rs"));
    let _b = add(&mut app, "/workspace", Some("b.rs"));

    app.restoring_session = true;
    let first = hand_over(&mut app, vec![target("/workspace/a.rs")]);
    let second = hand_over(&mut app, vec![target("/workspace/c.rs")]);
    drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));
    let mut ids: Vec<u64> = app.in_flight_launches.keys().copied().collect();
    ids.sort_unstable();
    assert_eq!(ids.len(), 2);

    // Group 1 selects already-open `a.rs` (bumping `selection_epoch`);
    // Group 2 opens `c.rs` and must still end up active in front.
    drop(app.update(Message::LaunchOpened(
        app.selection_epoch,
        vec![
            (
                Some(ids[0]),
                vec![(
                    None,
                    Ok(Opened {
                        root: "/workspace".into(),
                        file: Some("a.rs".into()),
                        snapshot: None,
                        language: None,
                        symlinks: Vec::new(),
                    }),
                )],
            ),
            (
                Some(ids[1]),
                vec![(
                    None,
                    Ok(Opened {
                        root: "/workspace".into(),
                        file: Some("c.rs".into()),
                        snapshot: None,
                        language: None,
                        symlinks: Vec::new(),
                    }),
                )],
            ),
        ],
    )));
    assert_eq!(first.state(), HandoffState::Committed);
    assert_eq!(second.state(), HandoffState::Committed);
    assert_eq!(app.tabs.len(), 3);
    let c = app.tabs[2].id;
    assert_ne!(c, a);
    assert_eq!(app.active, Some(c));
}

#[test]
fn empty_target_handoff_waits_for_session_restore_before_committing_or_declining() {
    use crate::launch::HandoffState;

    let mut app = editor();
    app.restoring_session = true;
    let obs = hand_over(&mut app, Vec::new());
    assert_eq!(obs.state(), HandoffState::Working);
    assert_eq!(app.deferred_handoffs.len(), 1);

    // SessionOpened commits the empty-target handoff immediately without
    // spawning an in-flight target resolution.
    drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));
    assert_eq!(obs.state(), HandoffState::Committed);
    assert!(app.deferred_handoffs.is_empty());
    assert!(app.in_flight_launches.is_empty());

    // Closing while restoring declines an empty-target handoff instead.
    app.restoring_session = true;
    let closing_obs = hand_over(&mut app, Vec::new());
    assert_eq!(closing_obs.state(), HandoffState::Working);
    drop(app.update(Message::CloseWindow));
    assert_eq!(closing_obs.state(), HandoffState::Declined);
}

#[test]
fn an_editor_without_the_saved_tabs_asks_about_notes_when_it_closes() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.owns_session = false;
    drop(app.update(Message::NewTab));
    let note = app.active.unwrap();
    let scratch = app.untitled_scratch_path(note).unwrap();
    std::fs::write(&scratch, "draft\n").unwrap();
    load_selected(&mut app, note);
    drop(app.update(Message::NewTab));
    let empty = app.active.unwrap();
    let empty_scratch = app.untitled_scratch_path(empty).unwrap();

    // Nothing reopens these notes, so closing the window asks about the
    // one with text, and cancelling keeps both.
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(note));
    drop(app.update(Message::CancelClose));
    assert_eq!(app.tabs.len(), 2);

    // Discarding it closes the window, leaving no scratch file behind.
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(note));
    drop(app.update(Message::DiscardClose));
    assert!(app.tabs.is_empty());
    assert!(!scratch.exists() && !empty_scratch.exists());
}

#[test]
fn cancelling_window_close_keeps_a_note_already_discarded() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.owns_session = false;
    let (first, first_scratch) = write_note(&mut app);
    let (second, _) = write_note(&mut app);
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(first));
    drop(app.update(Message::DiscardClose));
    assert_eq!(app.closing, Some(second));
    drop(app.update(Message::CancelClose));
    assert!(
        app.tab(first).is_some(),
        "the window stayed without its note"
    );
    assert_eq!(std::fs::read_to_string(first_scratch).unwrap(), "draft\n");
}

#[test]
fn a_discarded_note_is_not_autosaved_while_the_next_prompt_waits() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.owns_session = false;
    let mut notes = Vec::new();
    for _ in 0..2 {
        let task = app.update(Message::NewTab);
        run_tasks(&mut app, task);
        let note = app.active.unwrap();
        paste(&mut app, note, "draft");
        notes.push((note, app.untitled_scratch_path(note).unwrap()));
    }
    let (first, scratch) = &notes[0];
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(*first));
    drop(app.update(Message::DiscardClose));
    assert_eq!(app.closing, Some(notes[1].0));
    let due = app.save_now(*first);
    run_tasks(&mut app, due);
    assert_eq!(std::fs::read_to_string(scratch).unwrap(), "");
    assert!(app.tab(*first).unwrap().runtime.is_dirty());

    // Staying keeps the text, and saves it as any other.
    let cancel = app.update(Message::CancelClose);
    run_tasks(&mut app, cancel);
    assert_eq!(std::fs::read_to_string(scratch).unwrap(), "draft");
    assert!(!app.tab(*first).unwrap().runtime.is_dirty());
}

#[test]
fn an_editor_that_does_not_keep_the_saved_tabs_never_writes_them() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    app.settings_path = directory.path().join("settings.toml");
    app.owns_session = false;
    let _ = add(&mut app, "/workspace", Some("a.rs"));
    assert!(app.capture_session_save().is_none());
    drop(app.update(Message::CloseWindow));
    assert!(!app.settings_path.with_file_name("session.json").exists());
}

/// The editor as main starts it on `settings_path`, its saved tabs not yet
/// opened.
fn started(
    settings_path: &Path,
    owns_session: bool,
    protect_folders: fn(&[PathBuf]) -> std::io::Result<()>,
) -> Editor {
    let (app, task) = Editor::init(
        Core::default(),
        Flags {
            notification_window: None,
            targets: Vec::new(),
            closes_with_tabs: false,
            settings_path: settings_path.to_path_buf(),
            owns_session,
            launch_requests: None,
            launch_notice: None,
            protect_folders,
            window: (DEFAULT_WINDOW_SIZE, false),
        },
    );
    drop(task);
    app
}

/// Starts an untitled note holding text.
fn write_note(app: &mut Editor) -> (CardId, PathBuf) {
    drop(app.update(Message::NewTab));
    let note = app.active.unwrap();
    let scratch = app.untitled_scratch_path(note).unwrap();
    std::fs::write(&scratch, "draft\n").unwrap();
    load_selected(app, note);
    (note, scratch)
}

fn one_saved_tab(settings_path: &Path) -> crate::preferences::Session {
    let session = crate::preferences::Session {
        paths: vec!["/workspace/a.rs".into()],
        active: Some(0),
        ..Default::default()
    };
    crate::preferences::save_session(settings_path, &session).unwrap();
    session
}

#[test]
fn a_start_that_cannot_protect_its_folders_keeps_the_saved_tabs() {
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.toml");
    let saved = one_saved_tab(&settings_path);
    let mut app = started(&settings_path, true, |paths| {
        assert_eq!(paths, [PathBuf::from("/workspace/a.rs")]);
        Err(std::io::Error::other("/workspace: Permission denied"))
    });
    assert!(app.tabs.is_empty() && !app.restoring_session);
    let notice = app.notice.clone().unwrap();
    assert!(notice.contains("/workspace: Permission denied"), "{notice}");
    assert!(
        notice.contains("The saved tabs are kept and reopen next time."),
        "{notice}"
    );

    // Nothing this window does replaces them, so it asks about its note.
    let (note, _) = write_note(&mut app);
    assert!(app.capture_session_save().is_none());
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(note));
    assert_eq!(
        crate::preferences::load_session(&settings_path).unwrap(),
        saved
    );
}

#[test]
fn settings_that_do_not_parse_still_leave_tabs_and_notes_saved() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.toml");
    std::fs::write(&settings_path, "editor_auto_save = \n").unwrap();
    std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let mut app = started(&settings_path, true, |_| Ok(()));
    assert!(!app.settings_writable && app.notice.is_some());
    drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));

    let (_, scratch) = write_note(&mut app);
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, None);
    assert!(app.tabs.is_empty());
    assert_eq!(
        crate::preferences::load_session(&settings_path)
            .unwrap()
            .paths,
        [scratch]
    );
    assert_eq!(
        std::fs::read_to_string(&settings_path).unwrap(),
        "editor_auto_save = \n"
    );
}

#[test]
fn a_refused_settings_path_asks_about_notes_when_the_window_closes() {
    let directory = tempfile::tempdir().unwrap();
    let real = directory.path().join("dotfiles");
    std::fs::create_dir(&real).unwrap();
    let saved = one_saved_tab(&real.join("settings.toml"));
    let linked = directory.path().join("ceditor");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let mut app = started(&linked.join("settings.toml"), true, |_| Ok(()));
    let notice = app.notice.clone().unwrap();
    assert!(
        notice.contains("The tabs already saved are kept."),
        "{notice}"
    );
    drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));

    drop(app.update(Message::NewTab));
    let note = app.active.unwrap();
    std::fs::write(app.untitled_scratch_path(note).unwrap(), "draft\n").unwrap();
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(note));
    assert_eq!(
        crate::preferences::load_session(&real.join("settings.toml")).unwrap(),
        saved
    );
}

#[test]
fn a_session_file_that_is_not_a_session_is_kept_aside() {
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.toml");
    let session = directory.path().join("session.json");
    std::fs::write(&session, "first").unwrap();
    // A window that doesn't keep the saved tabs leaves their file alone.
    drop(started(&settings_path, false, |_| Ok(())));
    assert_eq!(std::fs::read_to_string(&session).unwrap(), "first");

    for (text, name) in [
        ("first", "session.unreadable.json"),
        ("second", "session.unreadable-2.json"),
    ] {
        std::fs::write(&session, text).unwrap();
        let mut app = started(&settings_path, true, |_| Ok(()));
        let kept = directory.path().join(name);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), text);
        let notice = app.notice.clone().unwrap();
        assert!(notice.contains(kept.to_str().unwrap()), "{notice}");
        // The window saves its own tabs again.
        drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));
        drop(app.update(Message::CloseWindow));
        assert!(crate::preferences::load_session(&settings_path).is_ok());
        assert!(session.is_file());
    }
    assert_eq!(
        std::fs::read_to_string(directory.path().join("session.unreadable.json")).unwrap(),
        "first"
    );

    // One that can't be read at all may be a good session.
    std::fs::remove_file(&session).unwrap();
    std::fs::create_dir(&session).unwrap();
    let mut app = started(&settings_path, true, |_| Ok(()));
    drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));
    let (note, _) = write_note(&mut app);
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(note));
    assert!(session.is_dir());
}

#[test]
fn a_saved_tab_reopens_when_git_cannot_read_its_repository() {
    let repository = git_fixture();
    let root = repository.path().canonicalize().unwrap();
    std::fs::write(root.join(".git/index"), "damaged").unwrap();
    let git = RepositoryService::system("git");
    let token = CancellationToken::default();
    assert_eq!(
        git.discover_file_worktree_root(&root, &token).unwrap(),
        Some(root.clone())
    );
    assert!(git.snapshot(&root, &token).is_err());

    let saved = crate::preferences::Session {
        paths: vec![root.join("tracked.txt")],
        active: Some(0),
        ..Default::default()
    };
    let mut app = editor();
    app.restoring_session = true;
    let opened = Editor::resolve_startup(saved.startup_paths(true));
    drop(app.update(Message::SessionOpened(0, opened, Vec::new())));
    assert_eq!(app.notices_text(), None);
    assert_eq!(app.session().paths, saved.paths);
}

#[test]
fn window_shutdown_keeps_tabs_but_individual_close_removes_them_from_session() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    app.settings_path = directory.path().join("settings.toml");
    app.owns_session = true;
    let first = add(&mut app, "/workspace", Some("a.rs"));
    let second = add(&mut app, "/workspace", Some("b.rs"));
    drop(app.update(Message::Select(first)));
    assert_eq!(
        app.session().paths,
        vec![
            PathBuf::from("/workspace/a.rs"),
            PathBuf::from("/workspace/b.rs")
        ]
    );
    drop(app.update(Message::CloseTab(second)));
    let remaining = app.session();
    assert_eq!(remaining.paths, vec![PathBuf::from("/workspace/a.rs")]);
    assert_eq!(remaining.active, Some(0));
    flush_session(&mut app);
    drop(app.update(Message::CloseWindow));
    assert!(app.tabs.is_empty());
    assert_eq!(
        crate::preferences::load_session(&app.settings_path).unwrap(),
        remaining
    );
}

#[test]
fn window_shutdown_retries_a_session_that_was_captured_but_not_written() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    app.settings_path = directory.path().join("missing/settings.toml");
    app.owns_session = true;
    let _ = add(&mut app, "/workspace", Some("a.rs"));
    let failed = app.capture_session_save().unwrap();
    assert!(failed.run().is_err());
    std::fs::create_dir(directory.path().join("missing")).unwrap();

    drop(app.update(Message::CloseWindow));

    assert_eq!(
        crate::preferences::load_session(&app.settings_path)
            .unwrap()
            .paths,
        vec![PathBuf::from("/workspace/a.rs")]
    );
}

/// A save that stopped with the app left a version nothing makes up for.
#[test]
fn what_a_stopped_save_left_is_told_at_the_next_start() {
    if cagents_ui_kit::repository_widget::test_support::isolated_test(
        "app::tests::what_a_stopped_save_left_is_told_at_the_next_start",
    ) {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let (file, copies) = (
        directory.path().join("file"),
        directory.path().join("copies"),
    );
    std::fs::write(&file, "text").unwrap();
    let left = cagents_ui_kit::editor::retained_save::leave_for_test(&copies, &file);
    let start = cagents_ui_kit::editor::unsaved::keep_in(copies).expect("nothing is kept yet");
    start.join().unwrap();
    let mut app = editor();
    drop(app.update(Message::ToggleTabFocus));
    let told = cagents_ui_kit::ui_controls::display_path(&left);
    assert!(app.notice.as_deref().unwrap().contains(&*told));
    assert!(left.exists());
}

#[test]
fn cancelling_a_chooser_preserves_the_document_and_existing_notice() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", Some("a.rs"));
    app.notice = Some("An earlier save failed".into());
    let result = chosen_path(Err(cosmic::dialog::file_chooser::Error::Cancelled));
    assert_eq!(result, Ok(None));
    drop(app.update(Message::Chosen(app.selection_epoch, result)));
    assert_eq!(app.active, Some(id));
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.notice.as_deref(), Some("An earlier save failed"));

    let failure = chosen_path(Err(cosmic::dialog::file_chooser::Error::UrlAbsolute));
    assert!(failure.is_err());
    drop(app.update(Message::Chosen(app.selection_epoch, failure)));
    assert_ne!(app.notice.as_deref(), Some("An earlier save failed"));
}

#[test]
fn same_root_tabs_union_expanded_folders_in_session() {
    let mut app = editor();
    let first = add(&mut app, "/workspace", Some("a.rs"));
    add(&mut app, "/workspace", Some("b.rs"));
    // Expand a folder in the first tab while the second tab on the same
    // root never opened anything: the fresh tab must not wipe it.
    app.active = Some(first);
    let key = app
        .tab(first)
        .unwrap()
        .navigation
        .active_worktree()
        .cloned()
        .unwrap();
    drop(app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
        key,
        path: RepoPath::parse("src").unwrap(),
    })));
    assert_eq!(
        app.session().expanded_directories.get("/workspace"),
        Some(&vec!["src".to_owned()]),
        "a fresh same-root tab wiped the opened folder",
    );
    // Collapsing everything still sticks once every tab agrees.
    let key = app
        .tab(first)
        .unwrap()
        .navigation
        .active_worktree()
        .cloned()
        .unwrap();
    drop(app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
        key,
        path: RepoPath::parse("src").unwrap(),
    })));
    assert!(
        !app.session()
            .expanded_directories
            .contains_key("/workspace")
    );
}

fn add(app: &mut Editor, root: &str, file: Option<&str>) -> CardId {
    drop(app.add(
        Opened {
            root: root.into(),
            file: file.map(PathBuf::from),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        },
        true,
    ));
    app.active.unwrap()
}

#[test]
fn review_alert_waits_for_its_repository_and_ignores_superseded_verification() {
    use cagents::notifications::{Target, review::ReviewRequest};
    use cagents_ui_kit::notifications_ui::Action as Observed;
    use notification_ui::Action;
    let mut app = editor();
    let request = ReviewRequest {
        host: "github.com".into(),
        port: None,
        owner: "o".into(),
        repository: "r".into(),
        number: 51,
        viewer: "viewer".into(),
        request: "first".into(),
    };
    drop(
        app.notification_action(Action::Observed(Observed::Activated(Target::PullRequest(
            request.clone(),
        )))),
    );
    assert!(
        app.notices_text()
            .as_deref()
            .unwrap()
            .contains("Open this review's repository")
    );
    let other = add(&mut app, "/other", None);
    let wanted = add(&mut app, "/wanted", None);
    drop(
        app.tab_mut(wanted)
            .unwrap()
            .review
            .set_source(Some(pull_request_review::ReviewSource {
                repository: request.repository_key(),
                worktree: "/wanted".into(),
            })),
    );
    drop(app.select_tab(other));
    let newer = ReviewRequest {
        request: "second".into(),
        ..request.clone()
    };
    drop(
        app.notification_action(Action::Observed(Observed::Activated(Target::PullRequest(
            newer.clone(),
        )))),
    );
    drop(app.notification_action(Action::Verified {
        request,
        result: Ok(()),
    }));
    assert_eq!(
        app.active,
        Some(other),
        "older async verification cannot open an obsolete request"
    );
    drop(app.notification_action(Action::Verified {
        request: newer,
        result: Ok(()),
    }));
    assert_eq!(app.active, Some(wanted));
    assert!(app.sidebar_open);
    assert_eq!(app.sidebar_panel, WorktreePanel::PullRequests);
}

/// A repository that stays unreadable is read again every few seconds, so
/// its error is told once, and not again after it is dismissed.
#[test]
fn a_repository_error_is_told_once_until_the_repository_reads_again() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    app.tab_mut(id).unwrap().git = true;
    let read = |app: &mut Editor, result: Result<RepositorySnapshot, String>| {
        drop(app.refresh_snapshot(id, false));
        drop(app.update(Message::Snapshot(id, Box::new(result))));
    };
    app.push_notice("An earlier save failed".into());
    read(&mut app, Err("gone".into()));
    read(&mut app, Err("gone".into()));
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed\ngone")
    );

    drop(app.update(Message::Dismiss));
    read(&mut app, Err("gone".into()));
    assert_eq!(app.notices_text(), None);
    assert!(!app.has_notices());

    read(&mut app, Ok(changes_snapshot(Vec::new())));
    read(&mut app, Err("gone".into()));
    assert_eq!(app.notices_text().as_deref(), Some("gone"), "a new failure");
    read(&mut app, Ok(changes_snapshot(Vec::new())));
    assert_eq!(app.notices_text(), None);

    read(&mut app, Err("gone".into()));
    drop(app.update(Message::CloseTab(id)));
    assert!(app.tab(id).is_none());
    assert_eq!(app.notices_text(), None, "no tab shows it any more");
}

#[test]
fn a_finished_git_action_clears_only_its_own_worktrees_git_notice() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    let other = add(&mut app, "/other", None);
    let finish = |app: &mut Editor, id, result| drop(app.update(Message::Mutation(id, result)));
    let applied = || Ok(MutationOutcome::Applied { paths: Vec::new() });
    app.push_notice("An earlier save failed".into());
    finish(&mut app, id, Err("push refused".into()));
    finish(&mut app, other, applied());
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed\npush refused")
    );
    finish(&mut app, id, applied());
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed")
    );

    // The same failure after a dismissal is a new one.
    finish(&mut app, id, Err("push refused".into()));
    drop(app.update(Message::Dismiss));
    finish(&mut app, id, Err("push refused".into()));
    assert_eq!(app.notices_text().as_deref(), Some("push refused"));
}

#[test]
fn a_message_joins_the_unread_ones_and_is_not_repeated_beside_them() {
    let mut app = editor();
    let card = add(&mut app, "/workspace", None);
    app.push_notice("An earlier save failed".into());
    for _ in 0..2 {
        drop(app.update(Message::Opened(0, Err("No such file".into()))));
    }
    drop(app.update(Message::CloseNotices));
    drop(
        app.update(Message::Checkout(checkout::Action::JournalLoaded(Err(
            "locked".into(),
        )))),
    );
    drop(
        app.update(Message::Repository(RepositoryAction::LinesRefused {
            card,
            reason: "Those lines changed",
        })),
    );
    assert_eq!(
        app.notices_text().as_deref(),
        Some(
            "An earlier save failed\nNo such file\n\
             Worktree creation unavailable: locked\nThose lines changed."
        )
    );
}

/// Trying again answers for the last try, and for nothing else.
#[test]
fn a_success_replaces_the_failure_of_the_same_action() {
    use cagents_ui_kit::file_manager::RevealOutcome;
    let mut app = editor();
    app.push_notice("An earlier save failed".into());
    drop(app.update(Message::FileRevealed(Err("no file manager".into()))));
    drop(app.update(Message::ImageEncoded(
        app.clipboard_copy,
        Err("too large".into()),
    )));
    drop(app.update(Message::FileRevealed(Ok(RevealOutcome::Selected))));
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed\nCould not copy the image: too large\nShown in file manager")
    );
}

/// The button on a file that can't be shown is something just asked for, so
/// a file manager that didn't open is said in the open list. One that did
/// says so by itself.
#[test]
fn a_file_manager_that_does_not_open_is_an_answer() {
    use cagents_ui_kit::file_manager::RevealOutcome;
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    app.typed_since_asking = true;
    drop(
        app.update(Message::Repository(RepositoryAction::ShowInFileManager {
            card: id,
        })),
    );
    assert!(
        !app.typed_since_asking,
        "the button was the last thing done"
    );
    drop(app.update(Message::FileRevealed(Ok(RevealOutcome::Selected))));
    assert!(!app.notices_open);
    drop(app.update(Message::FileRevealed(Err("no file manager".into()))));
    assert!(app.notices_open);
    assert_eq!(app.notices_text().as_deref(), Some("no file manager"));
}

#[test]
fn a_shortcut_error_goes_once_the_shortcut_is_valid() {
    let mut app = editor();
    app.push_notice("An earlier save failed".into());
    drop(app.update(Message::ShortcutChanged(
        EditorShortcut::Back,
        "Ctrl+Tab".into(),
    )));
    assert_ne!(
        app.notices_text().as_deref(),
        Some("An earlier save failed")
    );
    drop(app.update(Message::ShortcutChanged(
        EditorShortcut::Back,
        "Alt+Left".into(),
    )));
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed")
    );
}

#[test]
fn an_ignored_shortcut_entry_costs_only_itself_and_survives_an_edit() {
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.toml");
    let path = directory.path().join("shortcuts.toml");
    std::fs::write(
        &path,
        "search_files = \"Alt+F\"\ngo_to_line = 5\nsplit_editor = \"Ctrl+E\"\nback = \"Ctrl+G\"\n",
    )
    .unwrap();
    let mut app = started(&settings_path, true, |_| Ok(()));
    assert_eq!(app.shortcuts.find_in_file, "Alt+F");
    assert_eq!(app.shortcuts.back, "Ctrl+G");
    assert_eq!(app.shortcuts.go_to_line, "", "Ctrl+G is Back's");
    let notices = app.notices_text().unwrap();
    assert!(notices.contains("go_to_line") && notices.contains("split_editor"));
    assert!(!notices.contains("search_files"));

    // The entry another version wrote stays, though this one can't use it.
    app.settings_writable = true;
    let task = app.update(Message::ShortcutChanged(
        EditorShortcut::QuickOpen,
        "Alt+P".into(),
    ));
    run_tasks(&mut app, task);
    let saved: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let entry = |key: &str| saved.get(key).and_then(toml::Value::as_str);
    assert_eq!(entry("split_editor"), Some("Ctrl+E"));
    assert_eq!(entry("find_in_file"), Some("Alt+F"));
    assert_eq!(entry("search_files"), None);
    assert_eq!(entry("quick_open"), Some("Alt+P"));
    assert_eq!(entry("back"), Some("Ctrl+G"));
    let unread = saved.get("go_to_line").and_then(toml::Value::as_integer);
    assert_eq!(unread, Some(5));
}

#[test]
fn a_shortcut_file_that_cannot_be_read_is_replaced_only_by_a_reset() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = loaded(&directory);
    let path = directory.path().join("shortcuts.toml");
    let broken = "back = \"Alt+B\"\nforward = \"Alt+N\n";
    std::fs::write(&path, broken).unwrap();
    let task = app.update(Message::ShortcutChanged(
        EditorShortcut::GoToLine,
        "Alt+G".into(),
    ));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    assert!(
        app.notices_text()
            .unwrap()
            .contains("Shortcuts weren't saved")
    );

    app.settings_open = true;
    drop(app.update(Message::ResetSettings));
    let task = app.update(Message::ResetSettings);
    run_tasks(&mut app, task);
    assert_eq!(
        crate::preferences::load_shortcuts(&app.settings_path),
        Ok((crate::preferences::EditorShortcuts::default(), None))
    );
}

fn change_shortcut(app: &mut Editor, action: EditorShortcut, chord: &str) {
    let task = app.update(Message::ShortcutChanged(action, chord.into()));
    run_tasks(app, task);
}

#[test]
fn a_shortcut_file_repaired_while_the_window_is_open_keeps_its_entries() {
    let directory = tempfile::tempdir().unwrap();
    let settings_path = directory.path().join("settings.toml");
    let path = directory.path().join("shortcuts.toml");
    std::fs::write(&path, "back = \"Alt+B\"\nforward = \"Alt+N\n").unwrap();
    let mut app = started(&settings_path, true, |_| Ok(()));
    app.settings_writable = true;
    assert_eq!(
        app.shortcuts,
        crate::preferences::EditorShortcuts::default()
    );
    change_shortcut(&mut app, EditorShortcut::GoToLine, "Alt+G");
    std::fs::write(&path, "back = \"Alt+B\"\nforward = \"Alt+N\"\n").unwrap();
    change_shortcut(&mut app, EditorShortcut::QuickOpen, "Alt+P");

    let (saved, notice) = crate::preferences::load_shortcuts(&settings_path).unwrap();
    assert_eq!(notice, None);
    assert_eq!(saved.back, "Alt+B");
    assert_eq!(saved.forward, "Alt+N");
    // Refused while the file was broken, so it is still to be saved.
    assert_eq!(saved.go_to_line, "Alt+G");
    assert_eq!(saved.quick_open, "Alt+P");
}

#[test]
fn two_windows_keep_each_others_shortcut_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);
    change_shortcut(&mut first, EditorShortcut::GoToLine, "Alt+G");
    change_shortcut(&mut second, EditorShortcut::QuickOpen, "Alt+P");
    change_shortcut(&mut first, EditorShortcut::Back, "Alt+B");
    let (saved, _) = crate::preferences::load_shortcuts(&first.settings_path).unwrap();
    assert_eq!(saved.go_to_line, "Alt+G");
    assert_eq!(saved.quick_open, "Alt+P");
    assert_eq!(saved.back, "Alt+B");
}

#[test]
fn two_windows_cannot_give_two_actions_one_shortcut() {
    let directory = tempfile::tempdir().unwrap();
    let mut first = loaded(&directory);
    let mut second = loaded(&directory);
    let saved = |app: &Editor| {
        crate::preferences::load_shortcuts(&app.settings_path)
            .unwrap()
            .0
    };
    change_shortcut(&mut first, EditorShortcut::GoToLine, "Alt+G");
    change_shortcut(&mut second, EditorShortcut::QuickOpen, "alt+g");
    assert_eq!(saved(&first).go_to_line, "Alt+G");
    assert_eq!(saved(&first).quick_open, "Ctrl+P");
    let told = second.notices_text().unwrap();
    assert!(
        ["alt+g", "quick open", "go to line"]
            .iter()
            .all(|named| told.contains(named)),
        "{told}"
    );

    // Another one is saved, and there is nothing left to tell.
    change_shortcut(&mut second, EditorShortcut::QuickOpen, "Alt+P");
    assert_eq!(saved(&first).go_to_line, "Alt+G");
    assert_eq!(saved(&first).quick_open, "Alt+P");
    assert_eq!(second.notices_text(), None);

    // Nor is there when the refusal comes after the next choice was made.
    let refused = second.update(Message::ShortcutChanged(
        EditorShortcut::QuickOpen,
        "Alt+G".into(),
    ));
    let accepted = second.update(Message::ShortcutChanged(
        EditorShortcut::QuickOpen,
        "Alt+O".into(),
    ));
    run_tasks(&mut second, refused);
    assert_eq!(saved(&first).quick_open, "Alt+P");
    run_tasks(&mut second, accepted);
    assert_eq!(saved(&first).quick_open, "Alt+O");
    assert_eq!(second.notices_text(), None);
}

#[test]
fn a_shortcut_changed_right_after_a_reset_carries_the_reset() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = loaded(&directory);
    let path = directory.path().join("shortcuts.toml");
    std::fs::write(&path, "back = \"Alt+B\"\n").unwrap();
    app.settings_open = true;
    drop(app.update(Message::ResetSettings));
    let reset = app.update(Message::ResetSettings);
    // The newer write reaches the disk first.
    change_shortcut(&mut app, EditorShortcut::QuickOpen, "Alt+P");
    run_tasks(&mut app, reset);
    let (saved, _) = crate::preferences::load_shortcuts(&app.settings_path).unwrap();
    assert_eq!(
        saved,
        crate::preferences::EditorShortcuts {
            quick_open: "Alt+P".into(),
            ..Default::default()
        }
    );
}

#[test]
fn a_review_alert_without_its_repository_says_so_once_and_is_dropped_by_dismiss() {
    use cagents::notifications::{Target, review::ReviewRequest};
    use cagents_ui_kit::notifications_ui::Action as Observed;
    use notification_ui::Action;
    let request = ReviewRequest {
        host: "github.com".into(),
        port: None,
        owner: "o".into(),
        repository: "r".into(),
        number: 51,
        viewer: "viewer".into(),
        request: "first".into(),
    };
    let activate = |app: &mut Editor| {
        drop(app.update(Message::Notification(Action::Observed(
            Observed::Activated(Target::PullRequest(request.clone())),
        ))));
    };
    let open_repository =
        |app: &mut Editor| {
            let id = add(app, "/wanted", None);
            drop(app.tab_mut(id).unwrap().review.set_source(Some(
                pull_request_review::ReviewSource {
                    repository: request.repository_key(),
                    worktree: "/wanted".into(),
                },
            )));
            id
        };
    // Any message: the alert is looked at again after each.
    let settle = |app: &mut Editor| drop(app.update(Message::DismissClipboardRead));
    let waiting = |app: &Editor| {
        app.notices_text()
            .is_some_and(|text| text.contains("Open this review's repository"))
    };

    let mut app = editor();
    app.push_notice("An earlier save failed".into());
    activate(&mut app);
    settle(&mut app);
    assert!(waiting(&app));
    assert!(
        app.notices_text()
            .unwrap()
            .starts_with("An earlier save failed\n")
    );
    drop(app.update(Message::Dismiss));
    settle(&mut app);
    assert_eq!(app.notices_text(), None);

    // Dismissing gave up on the alert, so the repository opens as usual.
    open_repository(&mut app);
    let other = add(&mut app, "/other", None);
    drop(app.update(Message::Notification(Action::Verified {
        request: request.clone(),
        result: Ok(()),
    })));
    assert_eq!(app.active, Some(other));

    // Without a dismissal the notice goes once the repository is open, and
    // the saved tabs get to bring that about before anything is said.
    let mut app = editor();
    app.restoring_session = true;
    activate(&mut app);
    assert_eq!(app.notices_text(), None);
    drop(app.update(Message::SessionOpened(0, Vec::new(), Vec::new())));
    assert!(waiting(&app));
    let wanted = open_repository(&mut app);
    add(&mut app, "/other", None);
    settle(&mut app);
    assert_eq!(app.notices_text(), None);
    drop(app.update(Message::Notification(Action::Verified {
        request: request.clone(),
        result: Ok(()),
    })));
    assert_eq!(app.active, Some(wanted));
    assert_eq!(app.notices_text(), None);
}

#[test]
fn a_review_alert_outage_is_told_once_and_goes_when_the_daemon_is_back() {
    use cagents_ui_kit::notifications_ui::Action as Observed;
    use notification_ui::Action;
    let mut app = editor();
    let observe = |app: &mut Editor, observed| {
        drop(app.update(Message::Notification(Action::Observed(observed))));
    };
    let failed = || Observed::Failed("connection closed".into());
    app.push_notice("An earlier save failed".into());
    observe(&mut app, failed());
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed\nReview alerts: connection closed")
    );
    observe(&mut app, Observed::Snapshot(Default::default()));
    assert_eq!(
        app.notices_text().as_deref(),
        Some("An earlier save failed")
    );

    observe(&mut app, failed());
    drop(app.update(Message::Dismiss));
    observe(&mut app, failed());
    assert_eq!(app.notices_text(), None);
}

#[test]
fn a_failed_review_report_is_told_only_when_failures_last() {
    use notification_ui::Action;
    let mut app = editor();
    let report = |app: &mut Editor, result| {
        drop(app.update(Message::Notification(Action::Reported(result))));
    };
    let failed = || Err("connection closed".into());
    report(&mut app, failed());
    report(&mut app, failed());
    assert_eq!(app.notices_text(), None, "a daemon still restarting");

    // Reports have been failing for a minute.
    let mut outage = cagents_ui_kit::notifications_ui::Outage::default();
    outage.failed(Instant::now().checked_sub(Duration::from_secs(60)).unwrap());
    app.notifications.report_outage = outage;
    report(&mut app, failed());
    assert_eq!(
        app.notices_text().as_deref(),
        Some("Review alerts: connection closed")
    );
    drop(app.update(Message::Dismiss));
    report(&mut app, failed());
    assert_eq!(app.notices_text(), None);

    report(&mut app, Ok(()));
    report(&mut app, failed());
    assert_eq!(app.notices_text(), None, "a new outage starts over");
}

#[test]
fn navigation_chords_can_be_reassigned_or_cleared() {
    let mut app = editor();
    let left = named_key(keyboard::key::Named::ArrowLeft, keyboard::Modifiers::ALT);
    let right = named_key(keyboard::key::Named::ArrowRight, keyboard::Modifiers::ALT);
    assert_eq!(app.pressed_shortcut(&left), Some(EditorShortcut::Back));
    assert_eq!(app.pressed_shortcut(&right), Some(EditorShortcut::Forward));
    app.shortcuts
        .set(EditorShortcut::Forward, "Alt+Left".into());
    assert!(app.shortcuts.validate().is_err());
    app.shortcuts.set(EditorShortcut::Back, String::new());
    app.shortcuts.validate().unwrap();
    assert_eq!(app.shortcuts.chord(EditorShortcut::Back), None);
    assert_eq!(app.pressed_shortcut(&left), Some(EditorShortcut::Forward));
    assert_eq!(app.pressed_shortcut(&right), None);
    for reserved in ["Ctrl+Tab", "Ctrl+Shift+Tab"] {
        app.shortcuts.set(EditorShortcut::Back, reserved.into());
        assert!(app.shortcuts.validate().is_err());
    }
}

/// Alt+Down and its siblings are ordinary editing chords elsewhere, so
/// they act on a review only while one is open and on screen.
#[test]
fn review_chords_stay_with_the_editor_unless_a_review_is_on_screen() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    app.tab_mut(id).unwrap().git = true;
    let next = named_key(keyboard::key::Named::ArrowDown, keyboard::Modifiers::ALT);
    assert!(
        app.handle_shortcut(&next, false).is_none(),
        "no review is open"
    );

    app.sidebar_panel = WorktreePanel::PullRequests;
    assert!(
        app.handle_shortcut(&next, false).is_none(),
        "still none open"
    );

    let target = pull_request_review::ReviewTarget {
        repository: cagents::github::GitHubRepoKey::new("github.com", None, "o", "r").unwrap(),
        worktree: "/workspace".into(),
        pull_request: Arc::new(
            serde_json::from_value(serde_json::json!({
                "number": 1,
                "title": "Change",
                "state": "OPEN",
                "headRefName": "feature",
                "baseRefName": "main",
                "updatedAt": "2026-01-01T00:00:00Z",
                "url": "https://github.com/o/r/pull/1",
            }))
            .unwrap(),
        ),
    };
    drop(
        app.tab_mut(id)
            .unwrap()
            .review
            .update(pull_request_review::Action::Open(target)),
    );
    assert!(
        app.handle_shortcut(&next, false).is_some(),
        "review on screen"
    );

    app.sidebar_panel = WorktreePanel::Files;
    assert!(
        app.handle_shortcut(&next, false).is_none(),
        "review panel hidden"
    );
    app.sidebar_panel = WorktreePanel::PullRequests;
    app.sidebar_open = false;
    assert!(
        app.handle_shortcut(&next, false).is_none(),
        "sidebar closed"
    );
}

#[test]
fn the_language_server_setting_names_the_file_to_edit() {
    let detail = language_servers_detail(Path::new("/home/me/.config/ceditor/settings.toml"));
    assert!(
        detail.contains("language_servers in /home/me/.config/ceditor/settings.toml,"),
        "{detail}"
    );
}

#[test]
fn control_n_starts_a_note_unless_it_is_set_to_something_else() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    let chord = character_key("n", keyboard::key::Code::KeyN);
    // As Ctrl+T does, also from a text field.
    for (captured, notes) in [(false, 1), (true, 2)] {
        assert!(app.handle_shortcut(&chord, captured).is_some());
        assert_eq!(app.tabs.len(), notes);
    }

    app.shortcuts.toggle_sidebar = "Ctrl+N".into();
    assert!(app.sidebar_open);
    drop(app.handle_shortcut(&chord, false));
    assert!(!app.sidebar_open);
    assert_eq!(app.tabs.len(), 2);

    app.shortcuts.toggle_sidebar = crate::preferences::EditorShortcuts::default().toggle_sidebar;
    app.shortcuts.new_tab = "Ctrl+N".into();
    drop(app.handle_shortcut(&chord, false));
    assert_eq!(app.tabs.len(), 3, "one note, not one for each");
}

#[test]
fn shifted_symbols_do_not_shadow_existing_physical_editor_shortcuts() {
    let mut app = editor();
    app.shortcuts.new_tab = "Ctrl+Shift+!".into();
    app.shortcuts.toggle_sidebar = "Ctrl+Shift+1".into();
    let event = keyboard::Event::KeyPressed {
        key: keyboard::Key::Character("1".into()),
        modified_key: keyboard::Key::Character("!".into()),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Digit1),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
        text: None,
        repeat: false,
    };
    assert!(app.sidebar_open);
    drop(app.handle_shortcut(&event, false));
    assert!(
        !app.sidebar_open,
        "the existing physical action takes precedence over earlier NewTab"
    );
    assert!(app.tabs.is_empty());

    app.shortcuts.new_tab = "Ctrl+T".into();
    app.shortcuts.toggle_sidebar = "Ctrl+Shift+!".into();
    drop(app.handle_shortcut(&event, false));
    assert!(
        app.sidebar_open,
        "a symbol-only binding uses the modified native key"
    );
    assert!(app.tabs.is_empty());
}

#[test]
fn the_review_lists_the_origin_repository_before_other_github_remotes() {
    let remote = |name: &str, url: &str| cagents::repository::RemoteRecord {
        name: name.into(),
        fetch_url: Some(url.into()),
        push_url: None,
        gh_resolved: None,
    };
    let root = Path::new("/repo");
    let source = review_source_for_remotes(
        root,
        &[
            remote("upstream", "git@github.com:acme/widgets.git"),
            remote("origin", "https://github.com/someone/widgets.git"),
        ],
    )
    .expect("a GitHub remote names a repository to review");
    assert_eq!(source.repository.owner, "someone");
    assert_eq!(source.worktree, root);

    let source = review_source_for_remotes(
        root,
        &[remote("upstream", "git@github.com:acme/widgets.git")],
    )
    .expect("any GitHub remote will do without origin");
    assert_eq!(source.repository.owner, "acme");

    assert!(
        review_source_for_remotes(root, &[remote("origin", "https://example.org/x.git")]).is_none(),
        "a remote off GitHub has no pull requests to list"
    );
    assert!(review_source(root, None).is_none());
}

#[test]
fn the_pull_requests_panel_is_a_sidebar_panel() {
    let mut app = editor();
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
            panel: WorktreePanel::PullRequests,
        })),
    );
    assert_eq!(app.sidebar_panel, WorktreePanel::PullRequests);
    let id = add(&mut app, "/repo", None);
    // A tab without a repository has no review to select from; the
    // choice is dropped rather than reaching the runtime.
    drop(app.update(Message::PullRequestReview(
        id,
        pull_request_review::Action::Select(7),
    )));
    assert!(app.tab(id).unwrap().review.target().is_none());
}

fn files_loaded(app: &mut Editor, id: CardId) {
    let worktree = app.tab(id).unwrap().runtime.descriptor.worktree.clone();
    drop(
        app.update(Message::Repository(RepositoryAction::FilesLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree,
                path: ".".into(),
                generation: 1,
            },
            result: Ok(Vec::new()),
        })),
    );
}

#[test]
fn file_operation_names_stay_in_the_source_directory() {
    let source = Path::new("src/original.txt");
    for name in [
        "",
        ".",
        "..",
        "../outside.txt",
        "/outside.txt",
        "nested/file.txt",
        "file.txt/",
    ] {
        assert!(file_operation_destination(source, name).is_err());
    }
    assert!(file_operation_destination(source, "original.txt").is_err());
    assert_eq!(
        file_operation_destination(source, " renamed λ.txt ").unwrap(),
        Path::new("src/ renamed λ.txt "),
    );
}

#[test]
fn new_entry_names_stay_inside_their_folder() {
    let parent = Path::new("src");
    for name in ["", "/", ".", "..", "../outside", "/outside", "a/../b"] {
        assert!(
            new_entry_destination(parent, name, true).is_err(),
            "{name:?}"
        );
    }
    assert!(new_entry_destination(parent, "  ", false).is_err());
    assert!(
        new_entry_destination(parent, "docs/", false).is_err(),
        "a file needs a name after the last /"
    );
    assert_eq!(
        new_entry_destination(parent, "notes/a.md", false).unwrap(),
        Path::new("src/notes/a.md"),
    );
    assert_eq!(
        new_entry_destination(Path::new(""), "docs/", true).unwrap(),
        Path::new("docs"),
    );
}

/// Opens `file` in the plain folder `root` and runs everything opening it
/// leads to, autosave off so unsaved edits stay unsaved.
fn open_real_folder(app: &mut Editor, root: &Path, file: Option<&str>) -> CardId {
    app.settings.editor_auto_save = false;
    let task = app.add(
        Opened {
            root: root.to_path_buf(),
            file: file.map(PathBuf::from),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        },
        true,
    );
    run_tasks(app, task);
    app.active.unwrap()
}

fn plain_folder() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    std::fs::write(root.join("a.txt"), "saved\n").unwrap();
    std::fs::create_dir(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/b.txt"), "inner\n").unwrap();
    (directory, root)
}

/// Confirms the open file dialog with `name`, running what it leads to.
fn submit_file_dialog(app: &mut Editor, name: Option<&str>) {
    if let Some(name) = name {
        drop(app.update(Message::FileNameChanged(name.into())));
    }
    let task = app.update(Message::SubmitFileOperation);
    run_tasks(app, task);
}

fn file_command(app: &mut Editor, id: CardId, path: &str, command: FileCommand) {
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    drop(app.update(Message::Sidebar(SidebarAction::FileCommand {
        key,
        path: RepoPath::parse(path).unwrap(),
        command,
    })));
}

#[test]
fn renaming_a_dirty_file_carries_its_unsaved_edits_to_the_new_name() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    paste(&mut app, id, "unsaved ");
    assert!(app.tab(id).unwrap().runtime.is_dirty());

    file_command(&mut app, id, "a.txt", FileCommand::Rename);
    let dialog = app
        .file_dialog
        .as_ref()
        .expect("a dirty file can be renamed");
    assert_eq!(dialog.kind, FileOperationKind::Rename { directory: false });
    assert!(dialog.unsaved);
    submit_file_dialog(&mut app, Some("b.txt"));

    assert!(app.file_dialog.is_none());
    assert!(!root.join("a.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("b.txt")).unwrap(),
        "saved\n",
        "the edits stay unsaved"
    );
    let tab = app.tab(id).unwrap();
    assert_eq!(
        tab.owned_file.as_deref(),
        Some(root.join("b.txt").as_path())
    );
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("b.txt")));
    assert!(tab.runtime.is_dirty());
    assert_eq!(tab.runtime.editor_text().unwrap(), "unsaved saved\n");
    assert!(tab.carried_text.is_none());

    // Duplicating still copies the saved file, and cancelling it leaves the
    // edits where they are.
    file_command(&mut app, id, "b.txt", FileCommand::CopyFile);
    assert_eq!(
        app.file_dialog.as_ref().unwrap().kind,
        FileOperationKind::Duplicate
    );
    drop(app.update(Message::CancelFileOperation));
    assert!(app.tab(id).unwrap().runtime.is_dirty());
}

#[test]
fn renaming_a_file_or_its_folder_keeps_the_language_chosen_for_it() {
    let (_directory, root) = plain_folder();
    // Markdown by its content, but the reader said plain text.
    std::fs::write(root.join("sub/plan"), "## Plan\n\n- **ship** it\n").unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("sub/plan"));
    choose_language(&mut app, id, Some(DocumentLanguage::PlainText));
    assert_eq!(shown_language(&app, id), Some(DocumentLanguage::PlainText));

    for (from, to, opened) in [
        ("sub/plan", "notes", "sub/notes"),
        ("sub", "moved", "moved/notes"),
    ] {
        file_command(&mut app, id, from, FileCommand::Rename);
        submit_file_dialog(&mut app, Some(to));
        let runtime = &app.tab(id).unwrap().runtime;
        assert_eq!(runtime.selected_path(), Some(Path::new(opened)));
        assert!(runtime.editor_text().is_some());
        assert_eq!(
            shown_language(&app, id),
            Some(DocumentLanguage::PlainText),
            "renaming {from} forgot the language"
        );
    }
}

/// Unsaved edits must not be saved over what an agent wrote meanwhile just
/// because the file was renamed in between.
#[test]
fn edits_older_than_a_renamed_file_still_have_to_be_chosen() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    paste(&mut app, id, "unsaved ");
    std::fs::write(root.join("a.txt"), "agent\n").unwrap();
    for name in ["b.txt", "c.txt"] {
        let open = app.tab(id).unwrap().runtime.selected_path().unwrap();
        let open = open.to_string_lossy().into_owned();
        file_command(&mut app, id, &open, FileCommand::Rename);
        submit_file_dialog(&mut app, Some(name));

        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new(name)));
        assert_eq!(tab.runtime.editor_text().unwrap(), "unsaved saved\n");
        assert!(tab.runtime.has_save_conflict(), "{name}");

        // Saving is refused, as it was under the old name.
        let save = app.update(Message::Repository(RepositoryAction::Save {
            card: id,
            overwrite: false,
        }));
        run_tasks(&mut app, save);
        assert_eq!(std::fs::read_to_string(root.join(name)).unwrap(), "agent\n");
        let tab = app.tab(id).unwrap();
        assert!(tab.runtime.is_dirty() && tab.runtime.has_save_conflict());
        assert!(
            tab.runtime
                .save_error()
                .is_some_and(|error| error.contains("changed on disk")),
            "{name}"
        );
    }

    // Chosen, the edits are carried like any others.
    let keep = app.update(Message::Repository(RepositoryAction::KeepBufferVersion {
        card: id,
    }));
    run_tasks(&mut app, keep);
    file_command(&mut app, id, "c.txt", FileCommand::Rename);
    submit_file_dialog(&mut app, Some("d.txt"));
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.editor_text().unwrap(), "unsaved saved\n");
    assert!(tab.runtime.is_dirty() && !tab.runtime.has_save_conflict());
    assert_eq!(
        std::fs::read_to_string(root.join("d.txt")).unwrap(),
        "agent\n"
    );
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    run_tasks(&mut app, save);
    assert_eq!(
        std::fs::read_to_string(root.join("d.txt")).unwrap(),
        "unsaved saved\n"
    );
}

/// Confirms the open file dialog with `name`, answering the messages that
/// bring the reopened file's text rather than delivering them, as while it
/// loads from a slow disk.
fn rename_without_loading(app: &mut Editor, name: &str) -> Vec<Message> {
    use cosmic::iced::futures::StreamExt;
    drop(app.update(Message::FileNameChanged(name.into())));
    let mut pending = vec![app.update(Message::SubmitFileOperation)];
    let mut loads = Vec::new();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            while let Some(task) = pending.pop() {
                let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = stream.next().await {
                    match action {
                        iced::runtime::Action::Output(cosmic::Action::App(
                            load @ Message::Repository(
                                RepositoryAction::FileLoaded { .. }
                                | RepositoryAction::FileLoadedAt { .. },
                            ),
                        )) => loads.push(load),
                        iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                            pending.push(app.update(message));
                        }
                        _ => {}
                    }
                }
            }
        });
    loads
}

#[test]
fn edits_follow_a_file_renamed_again_before_it_loads() {
    let (_directory, root) = plain_folder();
    let configuration = tempfile::tempdir().unwrap();
    let mut app = configured(&configuration);
    let id = open_real_folder(&mut app, &root, Some("sub/b.txt"));
    paste(&mut app, id, "unsaved ");
    let mut stale = Vec::new();
    // Another name, back to the first one, then the folder's name.
    for (path, name, renamed) in [
        ("sub/b.txt", "c.txt", "sub/c.txt"),
        ("sub/c.txt", "b.txt", "sub/b.txt"),
        ("sub", "moved", "moved/b.txt"),
    ] {
        file_command(&mut app, id, path, FileCommand::Rename);
        let loads = rename_without_loading(&mut app, name);
        assert!(!loads.is_empty(), "{renamed} never began to load");
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.runtime.selected_path(), Some(Path::new(renamed)));
        assert!(tab.runtime.editor_text().is_none());
        assert_eq!(
            tab.carried_text.as_ref().unwrap().0,
            Path::new(renamed),
            "the edits go where the file goes"
        );
        if name != "moved" {
            stale.extend(loads);
        }
    }
    // What the first two names began to read arrives late.
    for load in stale {
        let task = app.update(load);
        run_tasks(&mut app, task);
    }
    assert!(app.tab(id).unwrap().carried_text.is_some());

    file_command(&mut app, id, "moved/b.txt", FileCommand::Rename);
    submit_file_dialog(&mut app, Some("d.txt"));
    let tab = app.tab(id).unwrap();
    assert_eq!(
        tab.runtime.editor_text().as_deref(),
        Some("unsaved inner\n")
    );
    assert!(tab.runtime.is_dirty() && tab.carried_text.is_none());
    assert_eq!(app.tabs.len(), 1, "no note took the edits");
    assert_eq!(
        std::fs::read_to_string(root.join("moved/d.txt")).unwrap(),
        "inner\n"
    );
}

#[test]
fn closing_a_renamed_file_before_it_loads_keeps_its_edits_in_a_note() {
    for window in [false, true] {
        let (_directory, root) = plain_folder();
        let configuration = tempfile::tempdir().unwrap();
        let mut app = configured(&configuration);
        let id = open_real_folder(&mut app, &root, Some("a.txt"));
        paste(&mut app, id, "unsaved ");
        file_command(&mut app, id, "a.txt", FileCommand::Rename);
        drop(rename_without_loading(&mut app, "b.txt"));
        assert!(app.tab(id).unwrap().carried_text.is_some());

        let close = app.update(if window {
            Message::CloseWindow
        } else {
            Message::CloseTab(id)
        });
        run_tasks(&mut app, close);
        assert!(!app.exiting, "the window stays open to show the note");
        let note = app
            .tabs
            .iter()
            .find(|tab| app.tab_is_untitled(tab))
            .expect("the edits open in a note");
        assert_eq!(
            std::fs::read_to_string(note.owned_file.as_ref().unwrap()).unwrap(),
            "unsaved saved\n"
        );
    }
}

#[test]
fn closing_waits_for_a_renamed_file_to_take_its_carried_edits() {
    let (_directory, root) = plain_folder();
    let configuration = tempfile::tempdir().unwrap();
    let mut app = configured(&configuration);
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    // A rename finished during shutdown: its edits wait for the file to open.
    let tab = app.tab_mut(id).unwrap();
    tab.carried_text = Some(("renamed.txt".into(), UnsavedText::for_test("unsaved\n")));
    tab.pending_file = Some(PendingFile {
        origin: OpenOrigin::Initial(None),
        path: "renamed.txt".into(),
        canonical: Some(root.join("renamed.txt")),
        symlinks: Vec::new(),
        request: tab.next_open,
        line: None,
        change: None,
        awaits_save: false,
        focus_editor: true,
    });

    drop(app.update(Message::CloseTab(id)));
    assert!(app.tab(id).is_some(), "closing the tab waits for its edits");
    app.exiting = true;
    drop(app.continue_exit());
    assert!(!app.exiting, "closing the window waits for them too");
    assert!(app.tab(id).is_some());
    assert_eq!(
        app.tab(id).unwrap().carried_text,
        Some(("renamed.txt".into(), UnsavedText::for_test("unsaved\n")))
    );
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("unsaved edits"))
    );

    // Edits whose file is no longer on its way open in a note rather than
    // holding the close for good.
    app.tab_mut(id).unwrap().pending_file = None;
    let task = app.update(Message::CloseTab(id));
    run_tasks(&mut app, task);
    assert!(app.tab(id).unwrap().carried_text.is_none());
    let note = app
        .tabs
        .iter()
        .find(|tab| app.tab_is_untitled(tab))
        .expect("the edits open in a note");
    let scratch = note.owned_file.clone().unwrap();
    assert_eq!(std::fs::read_to_string(scratch).unwrap(), "unsaved\n");
}

#[test]
fn edits_that_cannot_follow_a_rename_are_kept_in_a_new_note() {
    let (_directory, root) = plain_folder();
    let configuration = tempfile::tempdir().unwrap();
    let mut app = configured(&configuration);
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    // Edits carried from a rename whose file another open overtook.
    app.tab_mut(id).unwrap().carried_text = Some((
        "renamed.txt".into(),
        UnsavedText::for_test("unsaved saved\n"),
    ));
    let task = app.apply_carried_text(id);
    run_tasks(&mut app, task);

    assert!(app.tab(id).unwrap().carried_text.is_none());
    assert!(
        !app.tab(id).unwrap().runtime.is_dirty(),
        "the file that opened instead keeps its own text"
    );
    let note = app
        .tabs
        .iter()
        .find(|tab| app.tab_is_untitled(tab))
        .expect("the edits open in a note");
    let scratch = note.owned_file.clone().unwrap();
    assert_eq!(std::fs::read_to_string(scratch).unwrap(), "unsaved saved\n");
    assert!(app.notice.as_deref().unwrap().contains("kept in the note"));
}

#[test]
fn saves_wait_while_their_file_is_renamed_or_deleted() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    paste(&mut app, id, "unsaved ");
    file_command(&mut app, id, "a.txt", FileCommand::Rename);
    assert!(!app.saves_held(id));
    app.file_dialog.as_mut().unwrap().busy = true;
    assert!(
        app.saves_held(id),
        "a save now would write the old name back"
    );
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    run_tasks(&mut app, save);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "saved\n"
    );
    assert!(app.tab(id).unwrap().runtime.is_dirty());
}

#[test]
fn renaming_a_folder_reopens_the_files_open_inside_it() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("sub/b.txt"));
    let expanded = |app: &Editor, folder: &str| {
        app.tab(id)
            .unwrap()
            .navigation
            .directory_is_expanded(&RepoPath::parse(folder).unwrap())
    };
    if !expanded(&app, "sub") {
        let key = app
            .tab(id)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        drop(app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
            key,
            path: RepoPath::parse("sub").unwrap(),
        })));
    }
    assert!(expanded(&app, "sub"));
    file_command(&mut app, id, "sub", FileCommand::Rename);
    assert_eq!(
        app.file_dialog.as_ref().unwrap().kind,
        FileOperationKind::Rename { directory: true }
    );
    submit_file_dialog(&mut app, Some("moved"));

    assert!(app.file_dialog.is_none());
    assert!(!root.join("sub").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("moved/b.txt")).unwrap(),
        "inner\n"
    );
    let tab = app.tab(id).unwrap();
    assert_eq!(
        tab.owned_file.as_deref(),
        Some(root.join("moved/b.txt").as_path())
    );
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("moved/b.txt")));
    // The folder stays open under its new name.
    assert!(expanded(&app, "moved"));
    assert!(!expanded(&app, "sub"));
}

/// A folder that can't be read says so rather than look empty, and reads
/// again when it is collapsed and expanded.
#[cfg(unix)]
#[test]
fn an_unreadable_folder_says_why_until_it_can_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_directory, root) = plain_folder();
    let locked = root.join("sub");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&locked).is_ok() {
        // Running as a user permissions do not stop; nothing to observe.
        return;
    }
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    let folder = RepoPath::parse("sub").unwrap();
    let toggle = |app: &mut Editor| {
        let key = app
            .tab(id)
            .unwrap()
            .navigation
            .active_worktree()
            .unwrap()
            .clone();
        let task = app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
            key,
            path: folder.clone(),
        }));
        run_tasks(app, task);
    };
    let source = |app: &Editor| app.tab(id).unwrap().sidebar.source_control.clone().unwrap();
    toggle(&mut app);
    let failed = source(&app);
    assert!(failed.ignored_directory_errors().contains_key(&folder));

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    toggle(&mut app);
    toggle(&mut app);
    let listed = source(&app);
    assert!(listed.ignored_directory_errors().is_empty());
    assert!(
        listed
            .files
            .iter()
            .any(|row| row.path.as_path() == Path::new("sub/b.txt"))
    );
}

#[test]
fn a_folder_another_tab_has_open_cannot_be_renamed_or_deleted() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    open_real_folder(&mut app, &root.join("sub"), None);
    drop(app.update(Message::Select(id)));
    for command in [FileCommand::Rename, FileCommand::Delete] {
        file_command(&mut app, id, "sub", command);
        assert!(app.file_dialog.is_none());
        assert!(app.notice.take().unwrap().contains("Another tab"));
    }
}

#[test]
fn new_files_and_folders_are_made_where_asked_and_a_new_file_opens() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();

    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: Some(RepoPath::parse("sub").unwrap()),
        directory: false,
    })));
    let dialog = app.file_dialog.as_ref().unwrap();
    assert_eq!(dialog.kind, FileOperationKind::NewFile);
    assert_eq!(dialog.source, Path::new("sub"));
    assert!(dialog.name.is_empty());
    submit_file_dialog(&mut app, Some("notes/new.md"));
    assert!(app.file_dialog.is_none());
    assert_eq!(
        std::fs::read_to_string(root.join("sub/notes/new.md")).unwrap(),
        ""
    );
    let tab = app.tab(id).unwrap();
    assert_eq!(
        tab.runtime.selected_path(),
        Some(Path::new("sub/notes/new.md"))
    );
    for folder in ["sub", "sub/notes"] {
        assert!(
            tab.navigation
                .directory_is_expanded(&RepoPath::parse(folder).unwrap()),
            "{folder} opens to show the new file"
        );
    }

    // At the top of the folder, from the header; an existing name is
    // refused, never replaced.
    for (name, error) in [("a.txt", true), ("made", false)] {
        drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
            key: key.clone(),
            parent: None,
            directory: true,
        })));
        assert_eq!(
            app.file_dialog.as_ref().unwrap().kind,
            FileOperationKind::NewFolder
        );
        submit_file_dialog(&mut app, Some(name));
        if error {
            let dialog = app.file_dialog.as_ref().unwrap();
            assert!(dialog.error.as_deref().unwrap().contains("already exists"));
            assert!(!dialog.busy);
            drop(app.update(Message::CancelFileOperation));
        } else {
            assert!(app.file_dialog.is_none());
        }
    }
    assert!(root.join("made").is_dir());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "saved\n"
    );
}

#[test]
fn a_failed_trash_offers_to_delete_permanently_instead() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    file_command(&mut app, id, "a.txt", FileCommand::Delete);
    let dialog = app.file_dialog.as_mut().unwrap();
    assert_eq!(dialog.kind, FileOperationKind::Delete { directory: false });
    assert!(!dialog.permanent);
    // As a submit does, without asking the desktop's trash from a test.
    dialog.busy = true;
    drop(app.finish_file_operation(Err("the desktop offers no trash".into())));
    let dialog = app.file_dialog.as_ref().unwrap();
    assert!(dialog.permanent && !dialog.busy);
    assert!(dialog.error.as_deref().unwrap().contains("trash"));
    assert!(root.join("a.txt").exists());
    submit_file_dialog(&mut app, None);
    assert!(app.file_dialog.is_none());
    assert!(!root.join("a.txt").exists());
}

/// Deletes `path` from tab `id`'s sidebar for good, as after a failed trash.
fn delete_permanently(app: &mut Editor, id: CardId, path: &str) {
    file_command(app, id, path, FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    submit_file_dialog(app, None);
    assert!(app.file_dialog.is_none());
}

#[test]
fn deleting_clean_open_files_closes_their_tabs_or_shows_the_folder() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let other = open_real_folder(&mut app, &root, Some("a.txt"));
    let id = open_real_folder(&mut app, &root, Some("sub/b.txt"));
    assert_ne!(other, id);
    assert_eq!(app.active, Some(id));

    // The tab the reader deletes from stays, on its folder.
    delete_permanently(&mut app, id, "sub");
    assert!(!root.join("sub").exists());
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.owned_file, None);
    assert_eq!(tab.runtime.selected_path(), None);

    // Another tab on a deleted file closes.
    delete_permanently(&mut app, id, "a.txt");
    assert!(app.tab(other).is_none());
    assert_eq!(app.tabs.len(), 1);
    assert!(app.closing.is_none());
}

#[test]
fn deleting_a_dirty_open_file_keeps_its_edits_and_saves_them_as_a_new_file() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    paste(&mut app, id, "unsaved ");
    file_command(&mut app, id, "a.txt", FileCommand::Delete);
    assert!(app.file_dialog.as_ref().unwrap().unsaved);
    app.file_dialog.as_mut().unwrap().permanent = true;
    submit_file_dialog(&mut app, None);

    assert!(!root.join("a.txt").exists());
    let tab = app.tab(id).unwrap();
    assert!(tab.deleted);
    assert_eq!(tab.runtime.editor_text().unwrap(), "unsaved saved\n");
    assert_eq!(app.closing, Some(id), "the reader is asked what to keep");
    // A new file by the old name is not the deleted one.
    std::fs::write(root.join("a.txt"), "new\n").unwrap();
    assert_eq!(app.file_owner(&root.join("a.txt")), None);
    std::fs::remove_file(root.join("a.txt")).unwrap();

    // Neither Save nor autosave recreates the deleted file: Save asks where.
    drop(app.update(Message::CancelClose));
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    drop(save);
    assert!(app.pending_save_as.contains_key(&id));
    assert!(!root.join("a.txt").exists());

    let kept = root.join("kept.txt");
    let task = app.finish_save_as(id, Ok(Some(kept.clone())));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "unsaved saved\n");
    assert!(!root.join("a.txt").exists());
    let saved = app
        .tabs
        .iter()
        .find(|tab| tab.owned_file.as_deref() == Some(kept.as_path()));
    let saved = saved.expect("the saved file opens in the tab");
    assert!(!saved.deleted);
    assert!(!saved.runtime.is_dirty());
}

#[test]
fn an_autosave_of_a_deleted_file_is_dropped() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    paste(&mut app, id, "unsaved ");
    delete_permanently(&mut app, id, "a.txt");
    drop(app.update(Message::CancelClose));
    app.tab_mut(id).unwrap().runtime.set_auto_save(true);
    let due = app.save_now(id);
    run_tasks(&mut app, due);
    assert!(!root.join("a.txt").exists());
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    assert!(app.pending_save_as.is_empty());
}

fn open_sidebar_file(app: &mut Editor, id: CardId, path: &str) {
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let task = app.update(Message::Sidebar(SidebarAction::OpenFile {
        key,
        path: RepoPath::parse(path).unwrap(),
    }));
    run_tasks(app, task);
}

#[test]
fn traversed_symlinks_handles_chains_directory_links_and_parent_dir_traversal() {
    let (_directory, root) = plain_folder();
    std::os::unix::fs::symlink("a.txt", root.join("second.txt")).unwrap();
    std::os::unix::fs::symlink("second.txt", root.join("first.txt")).unwrap();
    std::os::unix::fs::symlink("sub", root.join("dirlink")).unwrap();

    assert!(traversed_symlinks(&root.join("a.txt")).is_empty());
    assert_eq!(
        traversed_symlinks(&root.join("second.txt")),
        vec![root.join("second.txt")]
    );
    assert_eq!(
        traversed_symlinks(&root.join("first.txt")),
        vec![root.join("first.txt"), root.join("second.txt")]
    );
    assert_eq!(
        traversed_symlinks(&root.join("dirlink/b.txt")),
        vec![root.join("dirlink")]
    );
    assert_eq!(
        traversed_symlinks(&root.join("dirlink/../a.txt")),
        vec![root.join("dirlink")]
    );

    // Symlink loops terminate cleanly under the hop bound, and broken links
    // record the traversed link without failing.
    std::os::unix::fs::symlink("loop_b", root.join("loop_a")).unwrap();
    std::os::unix::fs::symlink("loop_a", root.join("loop_b")).unwrap();
    assert_eq!(
        traversed_symlinks(&root.join("loop_a")),
        vec![root.join("loop_a"), root.join("loop_b")]
    );
    std::os::unix::fs::symlink("does-not-exist.txt", root.join("dangling.txt")).unwrap();
    assert_eq!(
        traversed_symlinks(&root.join("dangling.txt")),
        vec![root.join("dangling.txt")]
    );
}

#[test]
fn deleting_a_symlink_re_resolves_a_clean_tab_opened_through_it_and_notifies() {
    let (_directory, root) = plain_folder();
    std::os::unix::fs::symlink("a.txt", root.join("link.txt")).unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, id, "link.txt");
    {
        let tab = app.tab(id).unwrap();
        assert_eq!(tab.title, "link.txt");
        assert_eq!(
            tab.owned_file.as_deref(),
            Some(root.join("a.txt").as_path())
        );
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("link.txt")));
        assert_eq!(tab.runtime.linked_source(), Some(Path::new("a.txt")));
        assert_eq!(tab.opened_symlinks, vec![root.join("link.txt")]);
    }

    // Active tab opened through the symlink re-resolves onto the surviving target.
    delete_permanently(&mut app, id, "link.txt");
    assert!(!root.join("link.txt").exists());
    assert!(root.join("a.txt").exists());
    assert!(app.closing.is_none());
    let tab = app.tab(id).expect("the tab stays open on the target");
    assert!(!tab.deleted);
    assert_eq!(tab.title, "a.txt");
    assert_eq!(
        tab.owned_file.as_deref(),
        Some(root.join("a.txt").as_path())
    );
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert_eq!(tab.runtime.linked_source(), None);
    assert!(tab.opened_symlinks.is_empty());
    assert_eq!(
        app.notice.as_deref(),
        Some("link.txt was deleted; a.txt still exists and stays open.")
    );

    // An inactive tab opened through a symlink also stays open and re-resolves
    // rather than closing when another tab deletes the symlink.
    app.notice = None;
    std::os::unix::fs::symlink("sub/b.txt", root.join("link_b.txt")).unwrap();
    let other = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, other, "link_b.txt");
    drop(app.update(Message::Select(id)));
    delete_permanently(&mut app, id, "link_b.txt");
    let tab_other = app
        .tab(other)
        .expect("inactive tab on surviving target must not close");
    assert_eq!(tab_other.title, "b.txt");
    assert_eq!(
        tab_other.owned_file.as_deref(),
        Some(root.join("sub/b.txt").as_path())
    );
    assert_eq!(
        tab_other.runtime.selected_path(),
        Some(Path::new("sub/b.txt"))
    );
    assert_eq!(tab_other.runtime.linked_source(), None);
    assert_eq!(
        app.notice.as_deref(),
        Some("link_b.txt was deleted; sub/b.txt still exists and stays open.")
    );
}

#[test]
fn deleting_a_symlink_re_resolves_a_dirty_tab_opened_through_it_without_losing_edits() {
    let (_directory, root) = plain_folder();
    std::os::unix::fs::symlink("a.txt", root.join("link.txt")).unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, id, "link.txt");
    paste(&mut app, id, "unsaved ");
    assert!(app.tab(id).unwrap().runtime.is_dirty());

    file_command(&mut app, id, "link.txt", FileCommand::Delete);
    assert!(
        !app.file_dialog.as_ref().unwrap().unsaved,
        "deleting a link does not delete the target file holding unsaved edits"
    );
    app.file_dialog.as_mut().unwrap().permanent = true;
    submit_file_dialog(&mut app, None);

    assert!(!root.join("link.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "saved\n"
    );
    assert!(
        app.closing.is_none(),
        "surviving target does not trigger Save As prompt"
    );
    let tab = app.tab(id).unwrap();
    assert!(!tab.deleted);
    assert_eq!(tab.title, "a.txt");
    assert_eq!(
        tab.owned_file.as_deref(),
        Some(root.join("a.txt").as_path())
    );
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert_eq!(tab.runtime.linked_source(), None);
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        tab.runtime.editor_text().as_deref(),
        Some("unsaved saved\n")
    );
    assert!(tab.carried_text.is_none());
    assert_eq!(
        app.notice.as_deref(),
        Some("link.txt was deleted; a.txt still exists and stays open.")
    );

    // Saving writes directly to the surviving target and never recreates the link.
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    run_tasks(&mut app, save);
    assert!(!root.join("link.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "unsaved saved\n"
    );
    assert!(!app.tab(id).unwrap().runtime.is_dirty());
}

#[test]
fn deleting_a_symlink_notifies_a_canonicalized_tab_and_leaves_direct_tabs_alone() {
    let (_directory, root) = plain_folder();
    std::os::unix::fs::symlink("a.txt", root.join("link_a.txt")).unwrap();
    std::os::unix::fs::symlink("sub/b.txt", root.join("link_b.txt")).unwrap();
    let mut app = editor();
    app.settings.editor_auto_save = false;

    // Tab A opened through link_a.txt via OpenBatch::resolve (CLI / Open file),
    // which canonicalizes immediately onto a.txt.
    let opened = Editor::resolve_open(root.join("link_a.txt")).unwrap();
    assert_eq!(opened.symlinks, vec![root.join("link_a.txt")]);
    let task = app.add(opened, true);
    run_tasks(&mut app, task);
    let tab_a = app.active.unwrap();
    paste(&mut app, tab_a, "edited ");

    // Tab B opened sub/b.txt directly, never through link_b.txt.
    let tab_b = open_real_folder(&mut app, &root, Some("sub/b.txt"));

    delete_permanently(&mut app, tab_b, "link_a.txt");
    assert!(!root.join("link_a.txt").exists());
    assert!(app.closing.is_none());
    let a = app.tab(tab_a).unwrap();
    assert!(!a.deleted);
    assert!(a.opened_symlinks.is_empty());
    assert!(a.runtime.is_dirty());
    assert_eq!(a.runtime.editor_text().as_deref(), Some("edited saved\n"));
    assert_eq!(
        app.notice.as_deref(),
        Some("link_a.txt was deleted; a.txt still exists and stays open.")
    );

    // Deleting link_b.txt does not notify tab_b, which opened sub/b.txt directly.
    app.notice = None;
    delete_permanently(&mut app, tab_b, "link_b.txt");
    assert!(!root.join("link_b.txt").exists());
    assert!(app.notices_text().is_none());
    assert_eq!(
        app.tab(tab_b).unwrap().runtime.selected_path(),
        Some(Path::new("sub/b.txt"))
    );
}

#[test]
fn deleting_a_symlink_target_still_closes_clean_tabs_and_prompts_dirty_tabs() {
    let (_directory, root) = plain_folder();
    std::os::unix::fs::symlink("a.txt", root.join("link_a.txt")).unwrap();
    std::os::unix::fs::symlink("sub/b.txt", root.join("link_b.txt")).unwrap();
    let mut app = editor();
    let clean = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, clean, "link_a.txt");
    let dirty = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, dirty, "link_b.txt");
    paste(&mut app, dirty, "unsaved ");
    let control = open_real_folder(&mut app, &root, None);

    // Deleting the actual target closes the clean tab opened via link_a.txt.
    delete_permanently(&mut app, control, "a.txt");
    assert!(app.tab(clean).is_none());

    // Deleting the actual target of a dirty tab opened via link_b.txt keeps its
    // edits and prompts for Save As.
    delete_permanently(&mut app, control, "sub/b.txt");
    assert_eq!(app.closing, Some(dirty));
    let tab = app.tab(dirty).unwrap();
    assert!(tab.deleted);
    assert_eq!(
        tab.runtime.editor_text().as_deref(),
        Some("unsaved inner\n")
    );

    // Deleting the now-dangling link afterwards leaves the deleted dirty tab intact.
    drop(app.update(Message::CancelClose));
    assert_eq!(app.active, Some(dirty));
    app.notice = None;
    delete_permanently(&mut app, dirty, "link_b.txt");
    let tab = app.tab(dirty).unwrap();
    assert!(tab.deleted);
    assert_eq!(
        tab.runtime.editor_text().as_deref(),
        Some("unsaved inner\n")
    );
    assert!(app.notices_text().is_none());
}

#[test]
fn deleting_directory_chained_cross_folder_and_escaping_symlinks_behaves_consistently() {
    let (_directory, root) = plain_folder();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().canonicalize().unwrap();
    std::fs::write(outside.join("secret.txt"), "outside\n").unwrap();
    std::os::unix::fs::symlink("sub", root.join("dirlink")).unwrap();
    std::os::unix::fs::symlink("a.txt", root.join("mid.txt")).unwrap();
    std::os::unix::fs::symlink("mid.txt", root.join("chain.txt")).unwrap();
    std::os::unix::fs::symlink(root.join("a.txt"), outside.join("ext_link.txt")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("escape.txt")).unwrap();

    // 1) Directory symlink: dirlink/b.txt -> sub/b.txt.
    let mut app = editor();
    let dir_tab = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, dir_tab, "dirlink/b.txt");
    delete_permanently(&mut app, dir_tab, "dirlink");
    assert_eq!(
        app.tab(dir_tab).unwrap().runtime.selected_path(),
        Some(Path::new("sub/b.txt"))
    );
    assert_eq!(
        app.notice.as_deref(),
        Some("dirlink was deleted; sub/b.txt still exists and stays open.")
    );

    // 2) Chained symlink: deleting intermediate link mid.txt re-resolves chain.txt -> a.txt.
    app.notice = None;
    let chain_tab = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, chain_tab, "chain.txt");
    delete_permanently(&mut app, chain_tab, "mid.txt");
    assert_eq!(
        app.tab(chain_tab).unwrap().runtime.selected_path(),
        Some(Path::new("a.txt"))
    );
    assert_eq!(
        app.notice.as_deref(),
        Some("mid.txt was deleted; a.txt still exists and stays open.")
    );

    // 3) Cross-folder symlink: outside/ext_link.txt -> root/a.txt deleted from outside's tab.
    let mut app = editor();
    app.settings.editor_auto_save = false;
    let opened = Editor::resolve_open(outside.join("ext_link.txt")).unwrap();
    let task = app.add(opened, true);
    run_tasks(&mut app, task);
    let target_tab = app.active.unwrap();
    let outside_tab = open_real_folder(&mut app, &outside, None);
    delete_permanently(&mut app, outside_tab, "ext_link.txt");
    assert!(app.tab(target_tab).is_some());
    assert_eq!(
        app.tab(target_tab).unwrap().owned_file.as_deref(),
        Some(root.join("a.txt").as_path())
    );
    assert_eq!(
        app.notice.as_deref(),
        Some("ext_link.txt was deleted; a.txt still exists and stays open.")
    );

    // 4) Folder tabs opened through a directory symlink (both still on the folder
    // and after opening a file inside it): deleting the link clears root_symlinks
    // on both and deduplicates identical notices.
    std::os::unix::fs::symlink("sub", root.join("folder_alias")).unwrap();
    let mut app = editor();
    let folder_opened = Editor::resolve_open(root.join("folder_alias")).unwrap();
    let task = app.add(folder_opened.clone(), true);
    run_tasks(&mut app, task);
    let alias_tab = app.active.unwrap();
    let task = app.add(folder_opened, true);
    run_tasks(&mut app, task);
    let alias_with_file = app.active.unwrap();
    open_sidebar_file(&mut app, alias_with_file, "b.txt");
    let root_tab = open_real_folder(&mut app, &root, None);
    delete_permanently(&mut app, root_tab, "folder_alias");
    assert!(app.tab(alias_tab).is_some());
    assert!(app.tab(alias_tab).unwrap().root_symlinks.is_empty());
    assert!(app.tab(alias_with_file).unwrap().root_symlinks.is_empty());
    assert_eq!(
        app.notice.as_deref(),
        Some("folder_alias was deleted; sub still exists and stays open.")
    );

    // 5) Cross-worktree chain with a pending file operation blocks deleting the
    // intermediate symlink in another worktree until the pending open finishes.
    std::os::unix::fs::symlink(root.join("a.txt"), outside.join("hop.txt")).unwrap();
    std::os::unix::fs::symlink(outside.join("hop.txt"), root.join("via_outside.txt")).unwrap();
    let mut app = editor();
    let chain_tab = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, chain_tab, "via_outside.txt");
    app.tab_mut(chain_tab).unwrap().pending_file = Some(PendingFile {
        origin: OpenOrigin::Visit,
        path: "via_outside.txt".into(),
        request: 99,
        canonical: Some(root.join("a.txt")),
        symlinks: vec![root.join("via_outside.txt"), outside.join("hop.txt")],
        line: None,
        change: None,
        awaits_save: false,
        focus_editor: true,
    });
    assert!(
        app.file_operation_blocked(&outside.join("hop.txt"))
            .is_some()
    );

    // 6) Escaping symlink opened from sidebar (read-only refusal): deleting it
    // closes an inactive tab rather than keeping a dead link open.
    let mut app = editor();
    let escape_tab = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, escape_tab, "escape.txt");
    let control = open_real_folder(&mut app, &root, None);
    delete_permanently(&mut app, control, "escape.txt");
    assert!(app.tab(escape_tab).is_none());
    assert!(outside.join("secret.txt").exists());
}

#[test]
fn renaming_a_folder_containing_an_open_symlink_updates_the_tab_and_keeps_edits() {
    let (_directory, root) = plain_folder();
    std::fs::create_dir(root.join("links")).unwrap();
    std::os::unix::fs::symlink("../a.txt", root.join("links/link.txt")).unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, id, "links/link.txt");
    paste(&mut app, id, "unsaved ");

    file_command(&mut app, id, "links", FileCommand::Rename);
    submit_file_dialog(&mut app, Some("aliases"));

    let tab = app.tab(id).unwrap();
    assert_eq!(
        tab.runtime.selected_path(),
        Some(Path::new("aliases/link.txt"))
    );
    assert_eq!(
        tab.owned_file.as_deref(),
        Some(root.join("a.txt").as_path())
    );
    assert_eq!(tab.opened_symlinks, vec![root.join("aliases/link.txt")]);
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        tab.runtime.editor_text().as_deref(),
        Some("unsaved saved\n")
    );

    // Deleting the moved folder containing the link now re-resolves onto a.txt
    // and keeps the unsaved edits.
    delete_permanently(&mut app, id, "aliases");
    assert!(!root.join("aliases").exists());
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        tab.runtime.editor_text().as_deref(),
        Some("unsaved saved\n")
    );
    assert_eq!(
        app.notice.as_deref(),
        Some("aliases/link.txt was deleted; a.txt still exists and stays open.")
    );

    // Renaming a folder that breaks an absolute intermediate symlink inside it
    // falls back to the surviving canonical target without losing edits.
    std::fs::create_dir(root.join("absdir")).unwrap();
    std::os::unix::fs::symlink(root.join("a.txt"), root.join("absdir/mid.txt")).unwrap();
    std::os::unix::fs::symlink(root.join("absdir/mid.txt"), root.join("absdir/link.txt")).unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, id, "absdir/link.txt");
    paste(&mut app, id, "kept ");
    file_command(&mut app, id, "absdir", FileCommand::Rename);
    submit_file_dialog(&mut app, Some("absdir2"));
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.opened_symlinks.is_empty());
    assert!(tab.runtime.is_dirty());
    assert_eq!(tab.runtime.editor_text().as_deref(), Some("kept saved\n"));

    // While a rename or delete dialog is busy on a symlink (or its parent
    // folder), saves on a dirty tab mounted on that symlink are held.
    std::fs::create_dir(root.join("busy_dir")).unwrap();
    std::os::unix::fs::symlink("../a.txt", root.join("busy_dir/link.txt")).unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, id, "busy_dir/link.txt");
    paste(&mut app, id, "held ");
    file_command(&mut app, id, "busy_dir", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().busy = true;
    assert!(
        app.saves_held(id),
        "busy delete on parent folder must hold saves for dirty symlink-mounted tab"
    );

    // Renaming a folder that breaks an escaping symlink inside it clears the
    // stale mount and returns the active tab to its folder (and closes an
    // inactive tab).
    let outside = tempfile::tempdir().unwrap();
    let external = outside.path().join("secret.txt");
    std::fs::write(&external, "outside\n").unwrap();
    std::fs::create_dir(root.join("esc_dir")).unwrap();
    std::os::unix::fs::symlink(&external, root.join("esc_dir/mid.txt")).unwrap();
    std::os::unix::fs::symlink(
        root.join("esc_dir/mid.txt"),
        root.join("esc_dir/escape.txt"),
    )
    .unwrap();
    let mut app = editor();
    let active_id = open_real_folder(&mut app, &root, None);
    open_sidebar_file(&mut app, active_id, "esc_dir/escape.txt");
    assert_eq!(
        app.tab(active_id).unwrap().runtime.selected_path(),
        Some(Path::new("esc_dir/escape.txt"))
    );
    file_command(&mut app, active_id, "esc_dir", FileCommand::Rename);
    submit_file_dialog(&mut app, Some("esc_dir2"));
    let tab = app.tab(active_id).unwrap();
    assert_eq!(tab.runtime.selected_path(), None);
    assert!(tab.opened_symlinks.is_empty());
}

#[test]
fn a_plain_folder_lists_new_files_while_one_is_open() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let main = window::Id::RESERVED;
    app.core.set_main_window_id(Some(main));
    app.window_focused = true;
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let listed = |app: &Editor, name: &str| {
        app.tab(id)
            .unwrap()
            .runtime
            .listed_files()
            .iter()
            .any(|file| file.path == Path::new(name))
    };
    assert!(!listed(&app, "fresh.txt"));

    std::fs::write(root.join("fresh.txt"), "").unwrap();
    let task = app.update(Message::RefreshVisible);
    run_tasks(&mut app, task);
    assert!(listed(&app, "fresh.txt"), "the periodic refresh lists it");
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("a.txt"))
    );

    // Coming back to the window lists what changed while it was away.
    drop(app.update(Message::WindowFocused(main, false)));
    std::fs::write(root.join("later.txt"), "").unwrap();
    let task = app.update(Message::WindowFocused(main, true));
    run_tasks(&mut app, task);
    assert!(listed(&app, "later.txt"));
}

#[test]
fn renamed_file_reopens_under_its_new_path_and_releases_the_old_owner() {
    let mut app = editor();
    let owner = add(&mut app, "/workspace", Some("src/old.txt"));
    files_loaded(&mut app, owner);
    let folder = add(&mut app, "/workspace/src", None);
    files_loaded(&mut app, folder);
    drop(app.begin_file_operation(
        folder,
        "old.txt".into(),
        FileOperationKind::Rename { directory: false },
        file_operations::FileDialogOpener::Row(RepoPath::parse("old.txt").unwrap()),
    ));
    app.file_dialog.as_mut().unwrap().busy = true;
    drop(app.finish_file_operation(Ok(FileOperationOutcome::new("new.txt".into()))));
    assert_eq!(app.active, Some(folder));
    assert_eq!(app.file_owner(Path::new("/workspace/src/old.txt")), None);
    assert_eq!(
        app.file_owner(Path::new("/workspace/src/new.txt")),
        Some(owner)
    );
    assert_eq!(app.tab(owner).unwrap().runtime.selected_path(), None);

    // A refreshed file list permits the renamed document to reopen.
    drop(
        app.update(Message::Repository(RepositoryAction::FilesLoaded {
            identity: AsyncIdentity {
                card: owner,
                worktree: "/workspace".into(),
                path: ".".into(),
                generation: 2,
            },
            result: Ok(Vec::new()),
        })),
    );
    assert_eq!(
        app.tab(owner).unwrap().runtime.selected_path(),
        Some(Path::new("src/new.txt")),
    );
}
#[test]
fn repeated_opens_and_overlapping_folder_tabs_reuse_the_buffer_owner() {
    let mut app = editor();
    let owner = add(&mut app, "/workspace", Some("src/a.rs"));
    assert_eq!(add(&mut app, "/workspace", Some("src/a.rs")), owner);
    assert_eq!(app.tabs.len(), 1);
    let folder = add(&mut app, "/workspace/src", None);
    files_loaded(&mut app, folder);
    drop(app.request_file(folder, "a.rs".into()));
    drop(app.update(Message::FileResolved(
        folder,
        1,
        Ok("/workspace/src/a.rs".into()),
    )));
    assert_eq!(app.active, Some(owner));
    assert_eq!(app.tab(folder).unwrap().runtime.selected_path(), None);
    files_loaded(&mut app, owner);
    assert_eq!(
        app.tab(owner).unwrap().runtime.selected_path(),
        Some(Path::new("src/a.rs"))
    );
    drop(app.update(Message::Select(folder)));
    drop(app.request_file(folder, "a.rs".into()));
    drop(app.update(Message::FileResolved(
        folder,
        2,
        Ok("/workspace/src/a.rs".into()),
    )));
    assert_eq!(app.active, Some(owner));
    assert_eq!(app.tab(folder).unwrap().runtime.selected_path(), None);
}

#[test]
fn returning_to_files_releases_the_buffer_for_reopening_in_either_tab() {
    let mut app = editor();
    let original = add(&mut app, "/workspace", Some("src/a.rs"));
    files_loaded(&mut app, original);
    drop(
        app.update(Message::Repository(RepositoryAction::BackToFiles {
            card: original,
        })),
    );
    drop(app.request_file(original, "src/a.rs".into()));
    drop(app.update(Message::FileResolved(
        original,
        1,
        Ok("/workspace/src/a.rs".into()),
    )));
    assert_eq!(
        app.tab(original).unwrap().runtime.selected_path(),
        Some(Path::new("src/a.rs"))
    );
    drop(
        app.update(Message::Repository(RepositoryAction::BackToFiles {
            card: original,
        })),
    );
    let folder = add(&mut app, "/workspace/src", None);
    files_loaded(&mut app, folder);
    drop(app.request_file(folder, "a.rs".into()));
    drop(app.update(Message::FileResolved(
        folder,
        1,
        Ok("/workspace/src/a.rs".into()),
    )));
    assert_eq!(app.active, Some(folder));
    assert_eq!(
        app.tab(folder).unwrap().runtime.selected_path(),
        Some(Path::new("a.rs"))
    );
    assert_eq!(app.tab(original).unwrap().runtime.selected_path(), None);
}

#[test]
fn modal_dismissal_resumes_inactive_and_new_tabs_without_stealing_focus() {
    for settings in [true, false] {
        let mut app = editor();
        let pending = add(&mut app, "/workspace", Some("a.rs"));
        let active = add(&mut app, "/other", None);
        app.settings_open = settings;
        app.closing = (!settings).then_some(active);
        files_loaded(&mut app, pending);
        drop(app.add(
            Opened {
                root: "/new".into(),
                file: Some("b.rs".into()),
                snapshot: None,
                language: None,
                symlinks: Vec::new(),
            },
            true,
        ));
        let new = app.tabs.last().unwrap().id;
        files_loaded(&mut app, new);
        assert_eq!(app.tab(pending).unwrap().runtime.selected_path(), None);
        assert_eq!(app.tab(new).unwrap().runtime.selected_path(), None);
        drop(app.update(if settings {
            Message::Settings
        } else {
            Message::CancelClose
        }));
        assert_eq!(app.active, Some(active));
        assert_eq!(
            app.tab(pending).unwrap().runtime.selected_path(),
            Some(Path::new("a.rs"))
        );
        assert_eq!(
            app.tab(new).unwrap().runtime.selected_path(),
            Some(Path::new("b.rs"))
        );
    }
}

#[test]
fn later_navigation_fences_initial_opens_and_older_path_resolution() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", Some("initial.rs"));
    drop(app.request_file(id, "older.rs".into()));
    drop(app.request_file(id, "latest.rs".into()));
    files_loaded(&mut app, id);
    drop(app.update(Message::FileResolved(
        id,
        1,
        Ok("/workspace/older.rs".into()),
    )));
    assert_eq!(app.tab(id).unwrap().runtime.selected_path(), None);
    drop(app.update(Message::FileResolved(
        id,
        2,
        Ok("/workspace/latest.rs".into()),
    )));
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("latest.rs"))
    );
    drop(app.update(Message::Opened(
        0,
        Ok(Opened {
            root: "/late".into(),
            file: Some("arrival.rs".into()),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        }),
    )));
    assert_eq!(app.active, Some(id));
    let late = app.tabs.last().unwrap().id;
    files_loaded(&mut app, late);
    assert_eq!(app.active, Some(id));
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("latest.rs"))
    );
    assert_eq!(
        app.tab(late).unwrap().runtime.selected_path(),
        Some(Path::new("arrival.rs"))
    );
}

#[test]
fn background_completion_requires_an_explicit_close_confirmation() {
    let mut app = editor();
    let id = add(&mut app, "/workspace", None);
    app.tab_mut(id).unwrap().mutation = Some(MutationKind::Stage);
    drop(app.request_close(id));
    drop(app.update(Message::ConfirmClose));
    assert!(app.tab(id).is_some());
    drop(app.update(Message::Mutation(id, Err("operation failed".into()))));
    assert!(app.tab(id).is_some());
    assert_eq!(app.closing, Some(id));
    drop(app.update(Message::ConfirmClose));
    assert!(app.tab(id).is_none());
}

fn configured(directory: &tempfile::TempDir) -> Editor {
    let mut app = editor();
    app.settings_path = directory.path().join("settings.toml");
    app
}

fn loaded(directory: &tempfile::TempDir) -> Editor {
    let mut app = configured(directory);
    app.settings = settings::load(&app.settings_path).unwrap();
    app.preference_lane.lock().unwrap().settings_base = app.settings.clone();
    app.settings_writable = true;
    app.owns_session = true;
    app
}

fn load_selected(app: &mut Editor, id: CardId) {
    files_loaded(app, id);
    let tab = app.tab(id).unwrap();
    let worktree = tab.runtime.descriptor.worktree.clone();
    let path = tab
        .pending_file
        .as_ref()
        .map(|pending| pending.path.clone())
        .or_else(|| tab.runtime.selected_path().map(Path::to_path_buf))
        .unwrap();
    drop(
        app.update(Message::Repository(RepositoryAction::FileLoaded {
            identity: AsyncIdentity {
                card: id,
                worktree: worktree.clone(),
                path: path.clone(),
                generation: 1,
            },
            result: cagents_ui_kit::editor::load_file(
                &worktree,
                &path,
                cagents_ui_kit::editor::PdfTone::Original,
            ),
        })),
    );
}

#[test]
fn notes_kept_as_untitled_dash_n_are_renamed_with_their_session() {
    let directory = tempfile::tempdir().unwrap();
    let notes = directory.path().join("untitled");
    std::fs::create_dir_all(&notes).unwrap();
    for (name, text) in [
        ("Untitled", "one"),
        ("Untitled-2", "two"),
        ("Untitled-10", "ten"),
        ("Untitled-3", "taken"),
        ("Untitled 3", "already here"),
        ("Untitled-x", "not a number"),
    ] {
        std::fs::write(notes.join(name), text).unwrap();
    }
    let elsewhere = directory.path().join("Untitled-2");
    // A start that stopped between linking and unlinking a note.
    std::fs::write(notes.join("Untitled-4"), "four").unwrap();
    std::fs::hard_link(notes.join("Untitled-4"), notes.join("Untitled 4")).unwrap();
    let mut paths = vec![
        notes.join("Untitled-10"),
        notes.join("Untitled"),
        elsewhere.clone(),
        notes.join("Untitled-2"),
    ];
    migrate_untitled_names(&notes, &mut paths);
    assert_eq!(
        paths,
        vec![
            notes.join("Untitled 10"),
            notes.join("Untitled"),
            elsewhere,
            notes.join("Untitled 2"),
        ]
    );
    let read = |name: &str| std::fs::read_to_string(notes.join(name)).ok();
    assert_eq!(read("Untitled 2").as_deref(), Some("two"));
    assert_eq!(read("Untitled 10").as_deref(), Some("ten"));
    assert_eq!(read("Untitled-2"), None);
    // A taken name leaves both notes as they were.
    assert_eq!(read("Untitled-3").as_deref(), Some("taken"));
    assert_eq!(read("Untitled 3").as_deref(), Some("already here"));
    assert_eq!(read("Untitled-x").as_deref(), Some("not a number"));
    assert_eq!(read("Untitled-4"), None);
    assert_eq!(read("Untitled 4").as_deref(), Some("four"));

    // A session saved before an earlier start renamed its notes still
    // finds them.
    let mut stale = vec![notes.join("Untitled-2")];
    migrate_untitled_names(&notes, &mut stale);
    assert_eq!(stale, vec![notes.join("Untitled 2")]);
}

#[test]
fn save_as_suggests_the_extension_of_the_language_a_note_reads_as() {
    let name = |chosen, markdown| suggested_note_name("Untitled 2".into(), chosen, markdown);
    assert_eq!(name(None, true), "Untitled 2.md");
    assert_eq!(name(None, false), "Untitled 2.txt");
    assert_eq!(
        name(Some(DocumentLanguage::Markdown), false),
        "Untitled 2.md"
    );
    assert_eq!(
        name(Some(DocumentLanguage::PlainText), true),
        "Untitled 2.txt"
    );
    assert_eq!(
        suggested_note_name("todo.md".into(), Some(DocumentLanguage::PlainText), false),
        "todo.md"
    );
}

#[test]
fn new_tab_creates_scratch_notes_until_they_are_saved() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let first = app.active.unwrap();
    assert_eq!(app.tab(first).unwrap().title, "Untitled");
    assert!(app.tab_is_untitled(app.tab(first).unwrap()));
    // The notes' directory is no repository and has no name anyone gave
    // it: the sidebar shows a folder called what the notes are.
    let source = app
        .tab(first)
        .unwrap()
        .sidebar
        .source_control
        .as_ref()
        .unwrap();
    assert!(source.is_folder());
    assert_eq!(source.heading(), UNTITLED_FOLDER_TITLE);
    assert_eq!(source.unpushable_reason(), None);
    let scratch = directory.path().join("untitled").join("Untitled");
    assert!(scratch.is_file());
    load_selected(&mut app, first);
    assert_eq!(
        app.tab(first).unwrap().title,
        "Untitled",
        "opening the scratch file must not rename the tab to the on-disk name"
    );
    // The listing that replaces the loading panel keeps the name.
    let source = app
        .tab(first)
        .unwrap()
        .sidebar
        .source_control
        .as_ref()
        .unwrap();
    assert!(source.folder_listing().is_some(), "the listing was applied");
    assert_eq!(source.heading(), UNTITLED_FOLDER_TITLE);
    drop(app.update(Message::NewTab));
    assert_eq!(app.tabs.len(), 2);
    // The tab and the sidebar row both show the note's file name.
    assert_eq!(app.tabs[1].title, "Untitled 2");
    assert!(
        directory
            .path()
            .join("untitled")
            .join("Untitled 2")
            .is_file()
    );
    assert_eq!(
        app.session().paths,
        vec![
            scratch.clone(),
            directory.path().join("untitled").join("Untitled 2")
        ]
    );
}

#[test]
fn new_tab_is_idle_while_a_modal_is_open() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.settings_open = true;
    drop(app.update(Message::NewTab));
    assert!(app.tabs.is_empty());
    assert!(!directory.path().join("untitled").exists());
}

#[test]
fn a_modal_refuses_editor_input_but_never_an_async_completion() {
    let card = CardId::new();
    assert!(repository_action_allowed_while_modal(
        &RepositoryAction::FindReplacementLoaded {
            card,
            ticket: card.as_uuid(),
            result: Ok(None)
        }
    ));
    assert!(repository_action_allowed_while_modal(
        &RepositoryAction::FindLoaded {
            card,
            ticket: card.as_uuid(),
            result: Ok(Some(Default::default())),
        }
    ));
    assert!(!repository_action_allowed_while_modal(
        &RepositoryAction::EditorAction {
            card,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "blocked".into()
            ),)),
        }
    ));
    assert!(repository_action_allowed_while_modal(
        &RepositoryAction::PreviewFindAnchored {
            card,
            revision: 1,
            occurrence: Some(0),
        }
    ));
    // A dropped page render leaves the document viewer reading "Rendering
    // page" for a page it never draws, because accepting the result is
    // the only thing that clears the fence.
    assert!(repository_action_allowed_while_modal(
        &RepositoryAction::PdfPageRendered {
            card,
            request: 1,
            result: Err("fixture".into()),
        }
    ));
    assert!(repository_action_allowed_while_modal(
        &RepositoryAction::FileListUnchanged {
            identity: cagents_ui_kit::repository_widget::AsyncIdentity {
                card,
                worktree: PathBuf::from("/repo"),
                path: PathBuf::new(),
                generation: 1,
            },
        }
    ));
}

#[test]
fn closing_an_empty_untitled_tab_deletes_the_scratch_file() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    let scratch = app.untitled_scratch_path(id).unwrap();
    drop(app.update(Message::CloseTab(id)));
    assert!(app.tabs.is_empty());
    assert!(!scratch.exists());
}

#[test]
fn closing_an_untitled_note_asks_before_discarding_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "draft note\n".into(),
            ))),
        })),
    );
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(app.closing, Some(id));
    assert!(app.tab(id).is_some());
    drop(app.update(Message::DiscardClose));
    assert!(app.tab(id).is_none());
    assert!(!directory.path().join("untitled").join("Untitled").exists());
}

#[test]
fn save_as_turns_a_note_into_its_file_where_the_note_was() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    drop(app.update(Message::NewTab));
    let other = app.active.unwrap();
    drop(app.select_tab(id));
    load_selected(&mut app, id);
    paste(&mut app, id, "# Plan\n\nkeep this\n");
    let caret = app
        .tab(id)
        .unwrap()
        .runtime
        .navigation()
        .and_then(|navigation| navigation.editor)
        .unwrap()
        .caret;
    drop(
        app.tab_mut(id)
            .unwrap()
            .runtime
            .update(RepositoryAction::ApplyMarkdownMode {
                card: id,
                preview: true,
            }),
    );
    let destination = directory.path().join("kept.md");
    let scratch = app.untitled_scratch_path(id).unwrap();
    drop(app.save_as(id));
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "# Plan\n\nkeep this\n"
    );
    run_tasks(&mut app, task);

    assert!(!scratch.exists());
    assert!(app.tab(id).is_none());
    assert_eq!(app.tabs.len(), 2);
    let saved = &app.tabs[0];
    assert_eq!(app.tabs[1].id, other, "the file takes the note's place");
    assert_eq!(app.active, Some(saved.id));
    assert!(!app.tab_is_untitled(saved));
    assert_eq!(saved.title, "kept.md");
    assert_eq!(
        saved
            .runtime
            .navigation()
            .and_then(|navigation| navigation.editor)
            .map(|editor| editor.caret),
        Some(caret)
    );
    assert!(
        saved.runtime.editor_text().is_some() && !saved.runtime.editable_surface_visible(),
        "the file is previewed as the note was"
    );
}

#[test]
fn save_and_close_closes_the_note_it_saves() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "closing\n");
    let scratch = app.untitled_scratch_path(id).unwrap();
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(app.closing, Some(id));
    // The chooser it opens is answered below.
    drop(app.update(Message::SaveClose));
    assert!(app.pending_save_as.contains_key(&id));
    let destination = directory.path().join("closed.txt");
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "closing\n");
    assert!(app.tabs.is_empty(), "the saved note is not reopened");
    assert_eq!(app.closing, None);
    assert!(!scratch.exists());
}

/// A window something waits for, as `--wait` opens, with the note Ctrl+T
/// starts in it.
fn waited_note(directory: &tempfile::TempDir) -> (Editor, CardId) {
    let mut app = configured(directory);
    app.last_tab = launched::LastTab::Awaited;
    drop(app.update(Message::Dismiss));
    assert!(!app.exiting, "nothing has opened yet");
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    (app, id)
}

#[test]
fn a_window_opened_to_wait_closes_with_its_last_tab() {
    let (_directory, root) = plain_folder();
    let configuration = tempfile::tempdir().unwrap();
    let (mut app, note) = waited_note(&configuration);
    let file = open_real_folder(&mut app, &root, Some("a.txt"));
    drop(app.update(Message::CloseTab(note)));
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.exiting, "a tab is still open");

    // Unsaved text is asked about first, and keeping the tab keeps the window.
    paste(&mut app, file, "unsaved ");
    drop(app.update(Message::CloseTab(file)));
    assert_eq!(app.closing, Some(file));
    drop(app.update(Message::CancelClose));
    assert!(!app.exiting);
    assert!(app.tab(file).is_some());

    drop(app.update(Message::CloseTab(file)));
    drop(app.update(Message::DiscardClose));
    assert!(app.tabs.is_empty());
    assert!(app.exiting);
}

#[test]
fn a_window_opened_to_wait_saves_its_last_note_before_closing() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, id) = waited_note(&directory);
    paste(&mut app, id, "kept\n");
    drop(app.update(Message::CloseTab(id)));
    // The chooser it opens is answered below.
    drop(app.update(Message::SaveClose));
    assert!(!app.exiting, "where to save it is still being asked");
    let destination = directory.path().join("kept.txt");
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "kept\n");
    assert!(app.tabs.is_empty() && app.exiting);
}

#[test]
fn a_window_opened_to_wait_stays_until_a_new_notice_is_read() {
    let directory = tempfile::tempdir().unwrap();
    let (mut app, id) = waited_note(&directory);
    app.push_notice("The older version is kept in a.old.".into());
    drop(app.update(Message::CloseTab(id)));
    assert!(app.tabs.is_empty());
    assert!(!app.exiting);
    drop(app.update(Message::Dismiss));
    assert!(app.exiting);
}

/// Closing the list leaves its notices there, but they have been read.
#[test]
fn a_window_opened_to_wait_closes_over_notices_already_read() {
    let control = || widget::Id::new(NOTICES_CONTROL_ID);
    for newer in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, id) = waited_note(&directory);
        app.push_notice("Couldn't save b.txt.".into());
        drop(app.update(Message::Notices));
        assert!(app.notices_open);
        drop(app.update(Message::DismissNotices(control())));
        assert!(app.notice.is_some() && !app.exiting);
        if newer {
            app.push_notice("The older version is kept in a.old.".into());
        }
        drop(app.update(Message::CloseTab(id)));
        assert!(app.tabs.is_empty());
        assert_eq!(app.exiting, !newer);
        if newer {
            drop(app.update(Message::Notices));
            drop(app.update(Message::DismissNotices(control())));
            assert!(app.exiting, "reading it is enough");
        }
    }
}

/// Choosing again closes the list that said why the chooser was back, which
/// the person may have answered without reading what else is in it.
#[test]
fn a_waiting_window_keeps_a_notice_when_a_list_closes_by_itself() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    app.last_tab = launched::LastTab::Closes { told: None };
    app.push_notice("Couldn't save b.txt.".into());
    drop(app.save_as(id));
    let copy = root.with_file_name("copy.txt");
    std::fs::write(&copy, "theirs").unwrap();
    drop(app.update(Message::SavedAs(id, Ok(Some(copy.clone())), None)));
    assert!(app.notices_open);
    let agreed = file_version(&copy);
    let task = app.update(Message::SavedAs(id, Ok(Some(copy.clone())), agreed));
    run_tasks(&mut app, task);
    assert!(!app.notices_open);

    drop(app.update(Message::CloseTab(app.active.unwrap())));
    assert!(app.tabs.is_empty());
    assert!(!app.exiting, "nobody has opened that notice");
    drop(app.update(Message::Notices));
    drop(app.update(Message::DismissNotices(widget::Id::new(NOTICES_CONTROL_ID))));
    assert!(app.exiting);
}

#[test]
fn an_ordinary_window_stays_open_without_tabs() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    drop(app.update(Message::CloseTab(id)));
    assert!(app.tabs.is_empty());
    assert!(!app.exiting);
}

/// An ordinary save over a file an agent wrote meanwhile is refused each
/// time, so the prompt has to offer the one that isn't.
#[test]
fn closing_over_a_newer_file_asks_before_replacing_it() {
    let (_directory, root) = plain_folder();
    let configuration = tempfile::tempdir().unwrap();
    let mut app = configured(&configuration);
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let on_disk = || std::fs::read_to_string(root.join("a.txt")).unwrap();
    paste(&mut app, id, "unsaved ");
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(app.closing, Some(id));
    assert_eq!(app.close_prompt_focus(id), Some("ceditor.close.save"));
    assert!(!app.closing_overwrites(app.tab(id).unwrap()));

    // It changes while the prompt offers an ordinary save.
    std::fs::write(root.join("a.txt"), "agent\n").unwrap();
    let save = app.update(Message::SaveClose);
    run_tasks(&mut app, save);
    assert_eq!(on_disk(), "agent\n");
    assert_eq!(app.closing, Some(id), "the prompt is still asking");
    assert!(!app.close_confirmed);
    let tab = app.tab(id).unwrap();
    assert!(app.closing_overwrites(tab));
    assert!(
        tab.runtime
            .newer_on_disk()
            .or(tab.runtime.save_error())
            .is_some()
    );
    assert_eq!(app.close_prompt_focus(id), Some("ceditor.close.cancel"));

    let overwrite = app.update(Message::OverwriteClose);
    run_tasks(&mut app, overwrite);
    assert_eq!(on_disk(), "unsaved saved\n");
    assert!(app.tab(id).is_none());
    assert_eq!(app.closing, None);
}

#[test]
fn cancelling_save_and_close_keeps_the_note_and_its_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "keep me\n");
    let scratch = app.untitled_scratch_path(id).unwrap();
    drop(app.update(Message::CloseTab(id)));
    drop(app.update(Message::SaveClose));
    // An autosave finishing while the chooser is up must find nothing
    // confirmed to close.
    assert!(!app.close_confirmed);
    app.notice = Some("An earlier save failed".into());
    drop(app.finish_save_as(id, Ok(None)));
    assert_eq!(app.closing, Some(id), "the prompt is still asking");
    assert_eq!(app.notice.as_deref(), Some("An earlier save failed"));
    assert!(app.tab(id).is_some());
    assert_eq!(app.untitled_text(id), "keep me\n");
    drop(app.update(Message::CancelClose));
    assert!(app.tab(id).is_some());
    assert!(scratch.exists());
}

/// The prompt that asked for the save says why it failed, and says it once.
#[test]
fn a_failed_save_and_close_says_why_in_its_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "keep me\n");
    let said = |app: &Editor| {
        let tab = app.tab(id).unwrap();
        app.close_notice(tab).map(std::borrow::Cow::into_owned)
    };
    let nowhere = directory.path().join("missing").join("note.txt");
    let among_notes = app.untitled_root().unwrap().join("note.txt");
    drop(app.update(Message::CloseTab(id)));
    for (chosen, expected) in [
        (nowhere.clone(), "note.txt"),
        (among_notes, "outside Untitled notes"),
    ] {
        drop(app.update(Message::SaveClose));
        assert_eq!(said(&app), None, "the next try clears it");
        drop(app.finish_save_as(id, Ok(Some(chosen))));
        assert_eq!(app.closing, Some(id));
        let reason = said(&app).unwrap();
        assert!(reason.contains(expected), "{reason}");
        assert_eq!(app.notices_text(), None, "not said twice");
        assert_eq!(app.untitled_text(id), "keep me\n");
    }

    // Cancelling takes it back, also for the next time it asks.
    drop(app.update(Message::CancelClose));
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(said(&app), None);
    drop(app.update(Message::CancelClose));

    // With no prompt open, it is an answer in the notices.
    drop(app.save_as(id));
    drop(app.finish_save_as(id, Ok(Some(nowhere))));
    assert_eq!(said(&app), None);
    assert!(app.notices_open);
    assert!(app.notices_text().unwrap().contains("note.txt"));
}

/// The chooser asks again beside the prompt, which says why it is back.
#[test]
fn a_file_changed_since_it_was_chosen_is_explained_in_the_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "mine\n");
    drop(app.update(Message::CloseTab(id)));
    drop(app.update(Message::SaveClose));
    let destination = directory.path().join("taken.txt");
    std::fs::write(&destination, "theirs\n").unwrap();
    // The chooser named a new file, and one is there by now.
    drop(app.update(Message::SavedAs(id, Ok(Some(destination.clone())), None)));
    assert!(app.pending_save_as.get(&id).unwrap().close);
    let tab = app.tab(id).unwrap();
    assert!(app.close_notice(tab).unwrap().contains("taken.txt"));
    assert_eq!(app.notices_text(), None);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "theirs\n");
}

#[test]
fn save_and_close_while_a_saved_note_opens_closes_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "done\n");
    drop(app.save_as(id));
    let destination = directory.path().join("done.txt");
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    drop(app.update(Message::CloseTab(id)));
    drop(app.update(Message::SaveClose));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "done\n");
    assert!(app.tabs.is_empty());
    assert_eq!(app.closing, None);
}

#[test]
fn discarding_a_saved_note_while_its_file_opens_closes_it() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "kept\n");
    let scratch = app.untitled_scratch_path(id).unwrap();
    drop(app.save_as(id));
    let destination = directory.path().join("kept.txt");
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    drop(app.update(Message::CloseTab(id)));
    drop(app.update(Message::DiscardClose));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "kept\n");
    assert!(app.tabs.is_empty(), "the discarded note is not reopened");
    assert_eq!(app.closing, None);
    assert!(!scratch.exists());
}

#[test]
fn a_note_saved_as_keeps_what_was_typed_while_its_file_opened() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "first\n");
    let scratch = app.untitled_scratch_path(id);
    drop(app.save_as(id));
    let destination = directory.path().join("later.txt");
    drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
    paste(&mut app, id, "second\n");
    let note = SavedNote {
        original: None,
        card: id,
        selection_epoch: app.selection_epoch,
        scratch,
        path: destination.clone(),
        text: "first\n".into(),
        view: crate::preferences::TabView::default(),
        waits: 0,
        unconfirmed: false,
    };
    drop(app.open_saved_note(note, Editor::resolve_open(destination.clone())));
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "first\nsecond\n"
    );
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.tab_is_untitled(&app.tabs[0]));
}

#[test]
fn a_note_saved_as_leaves_what_something_else_wrote_there_since() {
    for as_it_lands in [false, true] {
        leaves_what_something_else_wrote(as_it_lands);
    }
}

fn leaves_what_something_else_wrote(as_it_lands: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "first\n");
    drop(app.save_as(id));
    let destination = directory.path().join("later.txt");
    let saved = app.finish_save_as(id, Ok(Some(destination.clone())));
    paste(&mut app, id, "second\n");
    if as_it_lands {
        write_as_the_save_lands(&destination);
    } else {
        std::fs::write(&destination, "newer\n").unwrap();
    }
    run_tasks(&mut app, saved);

    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "newer\n");
    assert_eq!(app.untitled_text(id), "first\nsecond\n");
    assert!(app.notice.as_deref().unwrap().contains("later.txt"));
}

fn paste(app: &mut Editor, id: CardId, text: &str) {
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                text.into(),
            ))),
        })),
    );
}

#[test]
fn save_as_keeps_edits_made_while_the_chooser_is_open() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "before the chooser\n");
    let scratch = app.untitled_scratch_path(id).unwrap();
    drop(app.save_as(id));
    // The system chooser leaves the editor usable, and a paste requested
    // before it opened can land while it is up.
    paste(&mut app, id, "while choosing\n");

    let destination = directory.path().join("note.md");
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    run_tasks(&mut app, task);

    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "before the chooser\nwhile choosing\n"
    );
    assert!(app.tab(id).is_none());
    assert!(!scratch.exists());
    assert!(app.pending_save_as.is_empty());
}

#[test]
fn save_as_saves_the_chosen_note_after_its_tab_opens_another() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    let first = app.untitled_scratch_path(id).unwrap();
    std::fs::write(&first, "first note\n").unwrap();
    load_selected(&mut app, id);
    drop(app.save_as(id));

    let second = first.with_file_name("Untitled 2");
    std::fs::write(&second, "second note\n").unwrap();
    let request = app.tab(id).unwrap().next_open;
    drop(app.request_file(id, "Untitled 2".into()));
    drop(app.update(Message::FileResolved(
        id,
        request,
        Ok(second.clone().into()),
    )));
    load_selected(&mut app, id);
    assert_eq!(app.untitled_text(id), "second note\n");

    let destination = directory.path().join("first.md");
    let task = app.finish_save_as(id, Ok(Some(destination.clone())));
    run_tasks(&mut app, task);

    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "first note\n"
    );
    assert!(app.tab(id).is_some(), "the tab now shows a different note");
    assert_eq!(std::fs::read_to_string(&second).unwrap(), "second note\n");
    // The saved note moved to its file, which opened in a tab of its own.
    assert!(!first.exists());
    assert!(app.tabs.iter().any(|tab| tab.title == "first.md"));
}

#[test]
fn concurrent_save_as_choosers_each_save_their_own_note() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    let mut notes = Vec::new();
    for text in ["first\n", "second\n"] {
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, text);
        drop(app.save_as(id));
        notes.push(id);
    }
    // A second chooser for a note that already has one is not opened.
    drop(app.save_as(notes[0]));
    assert_eq!(app.pending_save_as.len(), 2);

    for (index, id) in notes.iter().enumerate() {
        let destination = directory.path().join(format!("{index}.md"));
        let task = app.finish_save_as(*id, Ok(Some(destination)));
        run_tasks(&mut app, task);
    }

    assert_eq!(
        std::fs::read_to_string(directory.path().join("0.md")).unwrap(),
        "first\n"
    );
    assert_eq!(
        std::fs::read_to_string(directory.path().join("1.md")).unwrap(),
        "second\n"
    );
    // Each note became its file, in its own tab.
    assert_eq!(
        app.tabs
            .iter()
            .map(|tab| tab.title.as_str())
            .collect::<Vec<_>>(),
        ["0.md", "1.md"]
    );
}

#[test]
fn cancelling_window_close_keeps_tabs_settled_before_the_prompt() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("clean.txt"), "clean\n").unwrap();
    std::fs::write(directory.path().join("dirty.txt"), "saved\n").unwrap();
    let mut app = configured(&directory);
    app.owns_session = true;
    // Without autosave, closing asks what to do with the edits.
    app.settings.editor_auto_save = false;
    let root = directory.path().to_str().unwrap();
    let clean = add(&mut app, root, Some("clean.txt"));
    load_selected(&mut app, clean);
    let dirty = add(&mut app, root, Some("dirty.txt"));
    load_selected(&mut app, dirty);
    paste(&mut app, dirty, "unsaved ");
    assert!(app.tab(dirty).unwrap().runtime.is_dirty());
    flush_session(&mut app);
    let session = app.session();

    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(dirty));
    assert_eq!(
        app.tabs.len(),
        2,
        "no tab closes before every tab is settled"
    );

    drop(app.update(Message::CancelClose));
    assert!(!app.exiting);
    assert_eq!(
        app.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
        vec![clean, dirty]
    );
    assert!(app.tab(dirty).unwrap().runtime.is_dirty());
    assert_eq!(app.session(), session);

    // Settling the remaining tab finishes the shutdown.
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(dirty));
    drop(app.update(Message::DiscardClose));
    assert!(app.tabs.is_empty());
    assert_eq!(
        std::fs::read_to_string(directory.path().join("dirty.txt")).unwrap(),
        "saved\n"
    );
}

/// The chooser asked whether to replace the file, so nothing here refuses it.
#[test]
fn save_as_replaces_the_file_the_chooser_asked_about() {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "mine\n");
    let destination = directory.path().join("existing.md");
    std::fs::write(&destination, "original\n").unwrap();
    let private = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(&destination, private).unwrap();
    drop(app.save_as(id));
    let agreed = file_version(&destination);
    let task = app.update(Message::SavedAs(id, Ok(Some(destination.clone())), agreed));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "mine\n");
    let mode = std::fs::metadata(&destination).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
    assert!(!app.sourced_notices.contains_key(&NoticeSource::SaveAs));
    assert!(app.tab(id).is_none(), "the note is now that file");
}

/// Only the version the reader agreed to replace is replaced: of a file that
/// changed since, or came since, the chooser asks again.
#[test]
fn save_as_asks_again_about_a_file_that_changed_since() {
    for existed in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "mine\n");
        let destination = directory.path().join("existing.md");
        if existed {
            std::fs::write(&destination, "original\n").unwrap();
        }
        drop(app.save_as(id));
        let agreed = file_version(&destination);
        assert_eq!(agreed.is_some(), existed);
        let staged = directory.path().join("staged");
        std::fs::write(&staged, "newer\n").unwrap();
        std::fs::rename(&staged, &destination).unwrap();
        // The chooser it opens again is answered below.
        drop(app.update(Message::SavedAs(id, Ok(Some(destination.clone())), agreed)));
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "newer\n");
        assert_eq!(app.untitled_text(id), "mine\n");
        assert!(app.pending_save_as.contains_key(&id), "it asks again");
        assert!(app.notices_text().unwrap().contains("existing.md"));

        let agreed = file_version(&destination);
        let task = app.update(Message::SavedAs(id, Ok(Some(destination.clone())), agreed));
        run_tasks(&mut app, task);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "mine\n");
        assert!(!app.sourced_notices.contains_key(&NoticeSource::SaveAs));
    }
}

/// Has another program write "newer" as this thread's next save lands, after
/// the last look at `file`.
fn write_as_the_save_lands(file: &Path) {
    let file = file.to_path_buf();
    cagents::repository::editor_file::fixture_before_exchange(move || {
        std::fs::write(file, "newer\n").unwrap();
    });
}

/// The files beside `file` that saves left there, by name and text.
fn left_beside(file: &Path) -> Vec<(String, String)> {
    std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file() && entry.path() != file)
        .map(|entry| {
            let name = entry.file_name().into_string().unwrap();
            (name, std::fs::read_to_string(entry.path()).unwrap())
        })
        .collect()
}

#[test]
fn save_as_asks_again_about_a_file_written_as_the_save_lands() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "mine\n");
    let destination = directory.path().join("existing.md");
    std::fs::write(&destination, "original\n").unwrap();
    drop(app.save_as(id));
    let agreed = file_version(&destination);
    write_as_the_save_lands(&destination);
    // The chooser it opens again is not answered.
    drop(app.update(Message::SavedAs(id, Ok(Some(destination.clone())), agreed)));
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "newer\n");
    assert_eq!(app.untitled_text(id), "mine\n");
    assert!(app.pending_save_as.contains_key(&id), "it asks again");
    assert!(app.notices_text().unwrap().contains("existing.md"));
}

/// Nothing else names the version left beside the file, so the window that
/// was closing stays open to do it.
#[test]
fn a_version_save_as_left_beside_the_file_is_named() {
    for saved in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let chosen = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        app.owns_session = true;
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "mine\n");
        let destination = chosen.path().canonicalize().unwrap().join("existing.md");
        std::fs::write(&destination, "original\n").unwrap();
        drop(app.update(Message::CloseWindow));
        assert_eq!(app.closing, Some(id));
        drop(app.update(Message::SaveClose));

        let agreed = file_version(&destination);
        write_as_the_save_lands(&destination);
        // Either the files can't be exchanged back, or a third version has
        // the name by then.
        let fault = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (held, newest) = (fault.clone(), destination.clone());
        cagents::repository::editor_file::fixture_after_exchange(move || {
            if saved {
                *held.borrow_mut() = Some(cagents::fs_safety::fixture_no_exchange());
            } else {
                let staged = newest.with_extension("staged");
                std::fs::write(&staged, "newest\n").unwrap();
                std::fs::rename(staged, newest).unwrap();
            }
        });
        let task = app.update(Message::SavedAs(id, Ok(Some(destination.clone())), agreed));
        drop(fault.take());

        let text = if saved { "mine\n" } else { "newest\n" };
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), text);
        let left = left_beside(&destination);
        let [(name, kept)] = &left[..] else {
            panic!("{left:?}");
        };
        assert_eq!(kept, "newer\n");
        let notice = app.notices_text().unwrap();
        assert!(notice.contains(name), "{notice}");
        assert!(notice.contains(destination.to_str().unwrap()), "{notice}");
        if saved {
            assert!(!app.exiting, "the window stays open to say it");
            run_tasks(&mut app, task);
            assert!(app.tabs.is_empty(), "the note was saved and closed");
            assert_eq!(app.closing, None);
            assert!(app.notices_text().unwrap().contains(name));
        } else {
            assert_eq!(app.untitled_text(id), "mine\n");
        }
    }
}

/// Nothing is made where a link leads to no file, and the notice says so
/// rather than that something changed.
#[test]
fn save_as_onto_a_link_that_leads_nowhere_says_so() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    paste(&mut app, id, "mine\n");
    let destination = directory.path().join("link.md");
    std::os::unix::fs::symlink("gone.md", &destination).unwrap();
    drop(app.save_as(id));
    let agreed = file_version(&destination);
    // The chooser it opens again isn't answered.
    drop(app.update(Message::SavedAs(id, Ok(Some(destination.clone())), agreed)));
    assert!(destination.is_symlink() && !destination.exists());
    assert_eq!(app.untitled_text(id), "mine\n");
    let said = app.notices_text().unwrap();
    assert!(
        said.contains("is a link to a file that doesn't exist"),
        "{said}"
    );
    assert!(!said.contains("changed after"), "{said}");
}

#[test]
fn saving_an_untitled_tab_requests_a_destination() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    let task = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    drop(task);
    assert!(app.tab(id).is_some());
    assert!(app.tab_is_untitled(app.tab(id).unwrap()));
    assert!(app.pending_save_as.contains_key(&id));
}

#[test]
fn window_close_keeps_untitled_scratch_files_for_restore() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.owns_session = true;
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    let scratch = app.untitled_scratch_path(id).unwrap();
    std::fs::write(&scratch, "keep me\n").unwrap();
    load_selected(&mut app, id);
    assert!(app.untitled_has_content(id));
    assert!(!app.tab(id).unwrap().runtime.blocks_navigation());
    // The navigation write went to the blocking pool; flush it so the
    // assertion below reads real bytes.
    flush_session(&mut app);
    drop(app.update(Message::CloseWindow));
    assert!(scratch.is_file());
    assert_eq!(std::fs::read_to_string(&scratch).unwrap(), "keep me\n");
    let session = crate::preferences::load_session(&app.settings_path).unwrap();
    assert_eq!(session.paths, vec![scratch]);
}

fn choose_language(app: &mut Editor, id: CardId, language: Option<DocumentLanguage>) {
    drop(
        app.update(Message::Repository(RepositoryAction::ChooseLanguage {
            card: id,
            language,
        })),
    );
}

fn shown_language(app: &Editor, id: CardId) -> Option<DocumentLanguage> {
    Editor::tab_language(app.tab(id).unwrap())
}

#[test]
fn an_untitled_note_keeps_its_chosen_language_across_sessions() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    let scratch = app.untitled_scratch_path(id).unwrap();
    load_selected(&mut app, id);
    choose_language(&mut app, id, Some(DocumentLanguage::PlainText));
    let session = app.session();
    assert_eq!(session.paths, vec![scratch]);
    assert_eq!(session.languages, vec![Some(DocumentLanguage::PlainText)]);

    // The next session reopens the note with the choice, and a new note
    // beside it starts without one.
    let opened = Editor::resolve_startup(session.startup_paths(true));
    let mut restored = configured(&directory);
    restored.restoring_session = true;
    drop(restored.update(Message::SessionOpened(0, opened, Vec::new())));
    let note = restored.active.unwrap();
    assert_eq!(
        shown_language(&restored, note),
        Some(DocumentLanguage::PlainText)
    );
    assert_eq!(restored.session(), session);
    drop(restored.update(Message::NewTab));
    assert_eq!(shown_language(&restored, restored.active.unwrap()), None);

    // Handing the note back to its content forgets the choice.
    choose_language(&mut app, id, None);
    assert!(app.session().languages.is_empty());
}

#[test]
fn a_tab_keeps_only_the_language_of_the_note_it_shows() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    let first = app.untitled_scratch_path(id).unwrap();
    load_selected(&mut app, id);
    choose_language(&mut app, id, Some(DocumentLanguage::Markdown));

    let second = first.with_file_name("Untitled 2");
    std::fs::write(&second, "second note\n").unwrap();
    let request = app.tab(id).unwrap().next_open;
    drop(app.request_file(id, "Untitled 2".into()));
    drop(app.update(Message::FileResolved(
        id,
        request,
        Ok(second.clone().into()),
    )));
    load_selected(&mut app, id);
    // The note the tab left is not what the session reopens it on, so
    // its choice does not come back after a restart.
    assert_eq!(app.session().paths, vec![second]);
    assert!(app.session().languages.is_empty());

    // Back on the first note, the tab still holds what was chosen there.
    let request = app.tab(id).unwrap().next_open;
    drop(app.request_file(id, "Untitled".into()));
    drop(app.update(Message::FileResolved(id, request, Ok(first.into()))));
    load_selected(&mut app, id);
    assert_eq!(
        app.session().languages,
        vec![Some(DocumentLanguage::Markdown)]
    );
}

#[test]
fn save_as_keeps_a_chosen_language_its_new_name_does_not_decide() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    // Markdown by its content, but the reader said plain text.
    paste(&mut app, id, "## Plan\n\n- **ship** it\n");
    choose_language(&mut app, id, Some(DocumentLanguage::PlainText));
    drop(app.save_as(id));
    let destination = directory.path().join("notes");
    let task = app.finish_save_as(id, Ok(Some(destination)));
    run_tasks(&mut app, task);
    let saved = app.active.unwrap();
    assert_eq!(app.tab(saved).unwrap().title, "notes");
    assert_eq!(
        shown_language(&app, saved),
        Some(DocumentLanguage::PlainText)
    );
}

#[test]
fn save_as_writes_after_the_untitled_tab_is_closed() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "still save me\n".into(),
            ))),
        })),
    );
    drop(app.save_as(id));
    drop(app.update(Message::CloseTab(id)));
    drop(app.update(Message::DiscardClose));
    assert!(app.tabs.is_empty());
    let destination = directory.path().join("survived.txt");
    drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
    assert_eq!(
        std::fs::read_to_string(&destination).unwrap(),
        "still save me\n"
    );
}

#[test]
fn save_as_during_exit_continues_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    app.owns_session = true;
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    load_selected(&mut app, id);
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "exiting\n".into(),
            ))),
        })),
    );
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(id));
    drop(app.save_as(id));
    let destination = directory.path().join("exited.txt");
    drop(app.finish_save_as(id, Ok(Some(destination.clone()))));
    assert_eq!(std::fs::read_to_string(&destination).unwrap(), "exiting\n");
    assert!(app.tabs.is_empty());
    assert!(app.exiting);
    assert_eq!(app.session().paths, Vec::<PathBuf>::new());
}

fn changed_path(
    path: &str,
    old: Option<&str>,
    area: cagents::repository::ChangeArea,
    kind: cagents::repository::ChangeKind,
) -> cagents::repository::ChangedPath {
    use cagents::repository::{ChangedPath, RepoPath};
    ChangedPath {
        path: RepoPath::parse(path).unwrap(),
        old_path: old.map(|path| RepoPath::parse(path).unwrap()),
        area,
        kind,
        conflict: None,
        submodule: false,
        added_lines: Some(1),
        removed_lines: Some(0),
        index_oid: None,
        link: None,
    }
}

fn changes_snapshot(
    entries: Vec<cagents::repository::ChangedPath>,
) -> cagents::repository::RepositorySnapshot {
    use cagents::repository::{RepositorySnapshot, StatusSnapshot, WorkingFiles};
    RepositorySnapshot {
        status: StatusSnapshot {
            entries,
            ..StatusSnapshot::default()
        },
        files: WorkingFiles::default(),
        remotes: Vec::new(),
        local_refs: Vec::new(),
        remote_refs: Vec::new(),
        remote_heads: Vec::new(),
        operation: None,
        upstream_replaced: 0,
        upstream_others: None,
        created_base: None,
    }
}

fn open_git(
    app: &mut Editor,
    root: &Path,
    file: Option<&str>,
    entries: Vec<cagents::repository::ChangedPath>,
) -> CardId {
    drop(app.add(
        Opened {
            root: root.to_path_buf(),
            file: file.map(PathBuf::from),
            snapshot: Some(Arc::new(changes_snapshot(entries))),
            language: None,
            symlinks: Vec::new(),
        },
        true,
    ));
    app.sidebar_panel = WorktreePanel::Changes;
    app.active.unwrap()
}

fn open_change(app: &mut Editor, id: CardId, path: &str, area: cagents::repository::ChangeArea) {
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .cloned()
        .unwrap();
    drop(app.update(Message::Sidebar(SidebarAction::OpenChange {
        key,
        path: RepoPath::parse(path).unwrap(),
        area,
    })));
}

/// Custom widget ids that name more than one node. A repeated custom id
/// aborts the process on the next draw.
fn duplicate_custom_ids(element: &mut Element<'_, Message>) -> Vec<String> {
    use cosmic::iced::advanced::widget::Tree;
    use cosmic::iced::core::id::Internal;
    use std::collections::HashMap;

    fn tally(tree: &Tree, out: &mut HashMap<String, usize>) {
        if let Some(cosmic::iced::core::id::Id(Internal::Custom(_, name))) = &tree.id {
            *out.entry(name.to_string()).or_default() += 1;
        }
        for child in &tree.children {
            tally(child, out);
        }
    }

    let mut counts = HashMap::new();
    tally(&Tree::new(element.as_widget_mut()), &mut counts);
    let mut repeated = counts
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    repeated.sort();
    repeated
}

#[test]
fn clicking_a_deleted_change_opens_its_diff() {
    use cagents::repository::{ChangeArea, ChangeKind};
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    let id = open_git(
        &mut app,
        directory.path(),
        None,
        vec![changed_path(
            "gone.txt",
            None,
            ChangeArea::Unstaged,
            ChangeKind::Deleted,
        )],
    );
    open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
    let runtime = &app.tab(id).unwrap().runtime;
    let context = runtime.inspector_context();
    assert_eq!(context.surface, "Diff");
    assert_eq!(
        context.selected_path.as_deref(),
        Some(Path::new("gone.txt"))
    );
    assert_eq!(context.diff_basis, Some("Unstaged"));
    assert_eq!(context.diff_state, Some("Loading"));
    assert!(runtime.comparison_old_path().is_none());
    assert!(app.tab(id).unwrap().pending_file.is_none());
    assert!(app.notices_text().is_none());
    let repeated = duplicate_custom_ids(&mut app.view());
    assert!(
        repeated.is_empty(),
        "the changes-to-diff frame mounts {repeated:?} more than once"
    );
}

#[test]
fn open_tabs_mount_once_in_the_header_center() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
    let mut app = editor();
    let id = open_git(&mut app, root, Some("notes.txt"), Vec::new());
    file_loaded(&mut app, id, root, "notes.txt");
    assert_eq!(app.tab(id).unwrap().title, "notes.txt");
    assert_eq!(
        app.header_center().len(),
        1,
        "the open tab strip lives in the header center"
    );
    let repeated = duplicate_custom_ids(&mut app.view());
    assert!(
        repeated.is_empty(),
        "the header tab strip mounts {repeated:?} more than once"
    );
}

#[test]
fn line_height_setting_applies_to_open_buffers_within_range() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
    let mut app = editor();
    let id = open_git(&mut app, root, Some("notes.txt"), Vec::new());
    file_loaded(&mut app, id, root, "notes.txt");
    drop(app.update(Message::LineHeightChanged("1.8".into())));
    assert_eq!(app.settings.terminal_line_height, 1.8);
    assert_eq!(app.line_height_draft, "1.8");
    drop(app.update(Message::LineHeightChanged("wide".into())));
    drop(app.update(Message::LineHeightChanged("5.0".into())));
    assert_eq!(app.settings.terminal_line_height, 1.8);
    assert_eq!(app.line_height_draft, "5.0");

    // Resetting shows the height it put back, not what was typed.
    app.settings_writable = true;
    drop(app.update(Message::ResetSettings));
    drop(app.update(Message::ResetSettings));
    let default = AppSettings::default().terminal_line_height;
    assert_eq!(app.settings.terminal_line_height, default);
    assert_eq!(app.line_height_draft, default.to_string());
}

#[test]
fn clicking_a_renamed_change_opens_the_diff_against_its_old_path() {
    use cagents::repository::{ChangeArea, ChangeKind};
    let directory = tempfile::tempdir().unwrap();
    let mut app = editor();
    let id = open_git(
        &mut app,
        directory.path(),
        None,
        vec![changed_path(
            "renamed.txt",
            Some("original.txt"),
            ChangeArea::Staged,
            ChangeKind::Renamed,
        )],
    );
    open_change(&mut app, id, "renamed.txt", ChangeArea::Staged);
    let runtime = &app.tab(id).unwrap().runtime;
    let context = runtime.inspector_context();
    assert_eq!(context.surface, "Diff");
    assert_eq!(
        context.selected_path.as_deref(),
        Some(Path::new("renamed.txt"))
    );
    assert_eq!(context.diff_basis, Some("Staged"));
    assert_eq!(
        runtime.comparison_old_path().as_deref(),
        Some(Path::new("original.txt"))
    );
    assert!(app.notices_text().is_none());
}

#[test]
fn a_change_row_waits_for_autosave_or_opens_beside_unsaved_edits() {
    use cagents::repository::{ChangeArea, ChangeKind};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
    let mut app = editor();
    app.settings.editor_auto_save = false;
    let id = open_git(
        &mut app,
        root,
        Some("notes.txt"),
        vec![changed_path(
            "gone.txt",
            None,
            ChangeArea::Unstaged,
            ChangeKind::Deleted,
        )],
    );
    file_loaded(&mut app, id, root, "notes.txt");
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "typed".into(),
            ))),
        })),
    );
    assert!(app.tab(id).unwrap().runtime.blocks_navigation());
    open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
    let runtime = &app.tab(id).unwrap().runtime;
    assert_eq!(runtime.selected_path(), Some(Path::new("notes.txt")));
    assert_eq!(runtime.inspector_context().surface, "Editor");
    // The change opens in a tab beside these edits, once its folder is
    // read, saying why.
    assert_eq!(
        app.notice.take().as_deref(),
        Some("Opened gone.txt in a new tab; notes.txt has unsaved edits.")
    );
    assert!(app.tab(id).unwrap().pending_file.is_none());

    // With autosave, the change waits on the save it starts.
    let tab = app.tab_mut(id).unwrap();
    tab.runtime.set_auto_save(true);
    open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
    let pending = app.tab(id).unwrap().pending_file.as_ref().unwrap();
    assert_eq!(pending.change, Some(ChangeArea::Unstaged));
    assert!(pending.awaits_save);
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("notes.txt"))
    );
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
}

#[test]
fn opening_a_change_tracks_that_file_instead_of_the_one_already_open() {
    use cagents::repository::{ChangeArea, ChangeKind};
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
    let mut app = editor();
    let id = open_git(
        &mut app,
        root,
        Some("notes.txt"),
        vec![changed_path(
            "gone.txt",
            None,
            ChangeArea::Unstaged,
            ChangeKind::Deleted,
        )],
    );
    file_loaded(&mut app, id, root, "notes.txt");
    assert_eq!(app.tab(id).unwrap().title, "notes.txt");
    let epoch = app.selection_epoch;
    open_change(&mut app, id, "gone.txt", ChangeArea::Unstaged);
    let tab = app.tab(id).unwrap();
    assert!(app.selection_epoch != epoch);
    assert_eq!(tab.title, "gone.txt");
    assert_eq!(
        tab.owned_file.as_deref(),
        Some(root.join("gone.txt").as_path())
    );
    assert_eq!(
        app.session().paths,
        vec![root.join("gone.txt")],
        "a restart would otherwise reopen the file that was open before the click"
    );
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(
        app.tab(id)
            .unwrap()
            .pending_file
            .as_ref()
            .map(|pending| pending.path.as_path()),
        Some(Path::new("notes.txt")),
        "the previous file is no longer considered the one this tab has open"
    );
    let request = app.tab(id).unwrap().pending_file.as_ref().unwrap().request;
    drop(app.update(Message::FileResolved(
        id,
        request,
        Ok(root.join("notes.txt").into()),
    )));
    drop(app.update(Message::Navigate(Direction::Forward)));
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.title, "gone.txt");
    assert!(tab.runtime.shows_diff());
    assert_eq!(
        tab.runtime.selected_diff_basis(),
        &DiffBasis::IndexToWorktree
    );
}

/// A repository tab on its folder, and another holding `notes.txt`, which
/// both list as changed. The folder tab is in front.
fn a_changed_file_open_in_another_tab(root: &Path) -> (Editor, CardId, CardId) {
    use cagents::repository::{ChangeArea, ChangeKind};
    std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
    let entries = || {
        vec![changed_path(
            "notes.txt",
            None,
            ChangeArea::Unstaged,
            ChangeKind::Modified,
        )]
    };
    let mut app = editor();
    app.settings.editor_auto_save = false;
    let owner = open_git(&mut app, root, Some("notes.txt"), entries());
    file_loaded(&mut app, owner, root, "notes.txt");
    let folder = open_git(&mut app, root, None, entries());
    files_loaded(&mut app, folder);
    assert_ne!(owner, folder);
    (app, folder, owner)
}

#[test]
fn a_change_opens_in_the_tab_that_already_has_its_file() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (mut app, folder, owner) = a_changed_file_open_in_another_tab(root);
    open_change(&mut app, folder, "notes.txt", ChangeArea::Unstaged);
    assert_eq!(app.active, Some(owner));
    assert!(app.tab(owner).unwrap().runtime.shows_diff());
    let clicked = app.tab(folder).unwrap();
    assert_eq!(
        clicked.runtime.selected_path(),
        None,
        "a second copy opened"
    );
    assert!(clicked.owned_file.is_none());
    // Back returns to the folder the change was chosen in.
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(folder));
}

#[test]
fn a_change_to_a_file_with_unsaved_edits_elsewhere_shows_those_edits() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (mut app, folder, owner) = a_changed_file_open_in_another_tab(root);
    paste(&mut app, owner, "typed ");
    open_change(&mut app, folder, "notes.txt", ChangeArea::Unstaged);
    assert_eq!(app.active, Some(owner));
    let tab = app.tab(owner).unwrap();
    assert!(tab.runtime.is_dirty());
    assert_eq!(tab.runtime.editor_text().as_deref(), Some("typed alpha\n"));
    assert_eq!(app.tab(folder).unwrap().runtime.selected_path(), None);
}

#[test]
fn back_to_a_change_another_tab_took_over_goes_to_that_tab() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let (mut app, folder, owner) = a_changed_file_open_in_another_tab(root);
    drop(app.update(Message::CloseTab(owner)));
    // The change is read here, then left for the folder.
    open_change(&mut app, folder, "notes.txt", ChangeArea::Unstaged);
    drop(
        app.update(Message::Repository(RepositoryAction::BackToFiles {
            card: folder,
        })),
    );
    assert_eq!(app.tab(folder).unwrap().runtime.selected_path(), None);
    // Its file opens in a tab of its own meanwhile.
    let taken = open_git(
        &mut app,
        root,
        Some("notes.txt"),
        vec![changed_path(
            "notes.txt",
            None,
            ChangeArea::Unstaged,
            cagents::repository::ChangeKind::Modified,
        )],
    );
    file_loaded(&mut app, taken, root, "notes.txt");
    drop(app.update(Message::Select(folder)));
    // Back over the two selections to the change itself.
    for _ in 0..2 {
        drop(app.update(Message::Navigate(Direction::Back)));
    }
    assert_eq!(app.active, Some(folder));
    drop(app.update(Message::Navigate(Direction::Back)));
    assert_eq!(app.active, Some(taken));
    assert_eq!(
        app.tab(folder).unwrap().runtime.selected_path(),
        None,
        "a second copy opened"
    );
    // The step was taken: Forward leads to where Back was pressed.
    drop(app.update(Message::Navigate(Direction::Forward)));
    assert_eq!(app.active, Some(folder));
}

/// A plain folder with `a.txt` and `b.txt`, nested in a private parent
/// as a real checkout is, and a tab open on `a.txt` with an unsaved
/// edit.
fn dirty_tab(auto_save: bool) -> (tempfile::TempDir, PathBuf, Editor, CardId) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("folder");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.txt"), "alpha").unwrap();
    std::fs::write(root.join("b.txt"), "beta").unwrap();
    let mut app = editor();
    app.settings.editor_auto_save = auto_save;
    // A real read: a save writes only over the file it attested.
    let task = app.add(
        Opened {
            root: root.clone(),
            file: Some("a.txt".into()),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        },
        true,
    );
    run_tasks(&mut app, task);
    let id = app.active.unwrap();
    assert_eq!(
        app.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("alpha")
    );
    drop(
        app.update(Message::Repository(RepositoryAction::EditorAction {
            card: id,
            action: widget::text_editor::Action::Edit(widget::text_editor::Edit::Paste(Arc::new(
                "typed ".into(),
            ))),
        })),
    );
    assert!(app.tab(id).unwrap().runtime.blocks_navigation());
    (parent, root, app, id)
}

#[test]
fn autosave_saves_the_file_being_left_and_then_opens_the_one_asked_for() {
    let (_parent, root, mut app, id) = dirty_tab(true);
    let task = app.request_file(id, "b.txt".into());
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    assert!(
        app.tab(id)
            .unwrap()
            .pending_file
            .as_ref()
            .unwrap()
            .awaits_save
    );
    run_tasks(&mut app, task);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed alpha"
    );
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("b.txt")));
    assert_eq!(tab.title, "b.txt");
    assert_eq!(app.tabs.len(), 1);
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    // Back returns to the file that was saved on the way out.
    let task = app.update(Message::Navigate(Direction::Back));
    run_tasks(&mut app, task);
    assert_eq!(
        app.tab(id).unwrap().runtime.editor_text().as_deref(),
        Some("typed alpha")
    );
}

#[test]
fn a_save_that_fails_on_the_way_out_keeps_the_file_and_says_why() {
    use std::os::unix::fs::PermissionsExt;
    let (_parent, root, mut app, id) = dirty_tab(true);
    let task = app.request_file(id, "b.txt".into());
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    run_tasks(&mut app, task);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    if std::fs::read_to_string(root.join("a.txt")).unwrap() != "alpha" {
        // Running as a user permissions do not stop; nothing to observe.
        return;
    }
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.runtime.is_dirty());
    assert!(tab.pending_file.is_none());
    assert!(
        app.notice
            .as_deref()
            .is_some_and(|notice| notice.contains("b.txt wasn't opened")),
        "{:?}",
        app.notice
    );
}

#[test]
fn without_autosave_another_file_opens_beside_the_unsaved_one() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    add(&mut app, root.to_str().unwrap(), None);
    app.activate(id);
    let task = app.request_file(id, "b.txt".into());
    assert_eq!(
        app.notice.as_deref(),
        Some("Opened b.txt in a new tab; a.txt has unsaved edits.")
    );
    run_tasks(&mut app, task);
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.tabs[0].id, id);
    let beside = &app.tabs[1];
    assert_eq!(app.active, Some(beside.id));
    assert_eq!(beside.runtime.selected_path(), Some(Path::new("b.txt")));
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "alpha"
    );
}

#[test]
fn a_line_opened_over_unsaved_edits_lands_after_the_save_or_beside_them() {
    let target = LineTarget {
        line: 3,
        column: Some(2),
    };
    for auto_save in [true, false] {
        let (_parent, root, mut app, id) = dirty_tab(auto_save);
        std::fs::write(root.join("b.txt"), "one\ntwo\nthree\n").unwrap();
        let task = app.request_file_at(id, "b.txt".into(), Some(target));
        run_tasks(&mut app, task);
        let opened = app.active.unwrap();
        assert_eq!(opened == id, auto_save, "autosave {auto_save}");
        assert_eq!(
            app.tab(opened).unwrap().runtime.selected_path(),
            Some(Path::new("b.txt"))
        );
        assert_eq!(caret(&app, opened), Some((3, 2)), "autosave {auto_save}");
    }
}

#[test]
fn closing_with_autosave_saves_and_closes_without_asking() {
    let (_parent, root, mut app, id) = dirty_tab(true);
    let task = app.update(Message::CloseTab(id));
    assert_eq!(app.closing, None, "no Save or Discard prompt");
    run_tasks(&mut app, task);
    assert!(app.tabs.is_empty());
    assert_eq!(app.closing, None);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed alpha"
    );
    assert!(!app.closed_tabs.is_empty());
}

#[test]
fn closing_two_files_of_one_folder_saves_both_without_asking() {
    use cosmic::iced::futures::StreamExt;
    let (_parent, root, mut app, first) = dirty_tab(true);
    let task = app.add(
        Opened {
            root: root.clone(),
            file: Some("b.txt".into()),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        },
        true,
    );
    run_tasks(&mut app, task);
    let second = app.active.unwrap();
    assert_ne!(first, second);
    paste(&mut app, second, "typed ");
    let closes = Task::batch([
        app.update(Message::CloseTab(first)),
        app.update(Message::CloseTab(second)),
    ]);
    let saves = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut saves = Vec::new();
            let mut due = iced::runtime::task::into_stream(closes).unwrap();
            while let Some(action) = due.next().await {
                if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                    saves.push(app.update(message));
                }
            }
            saves
        });
    // The second waits for the first rather than being refused.
    for id in [first, second] {
        assert!(app.tab(id).unwrap().runtime.is_saving());
    }
    run_tasks(&mut app, Task::batch(saves));
    assert_eq!(app.closing, None);
    assert!(app.tabs.is_empty());
    for (file, text) in [("a.txt", "typed alpha"), ("b.txt", "typed beta")] {
        assert_eq!(std::fs::read_to_string(root.join(file)).unwrap(), text);
    }
}

/// Runs `task` as [`run_tasks`] does, pasting `typed` into `id` once,
/// right after the first autosave starts: typing while it runs.
fn run_tasks_typing_during_save(app: &mut Editor, task: Task<Message>, id: CardId, typed: &str) {
    use cosmic::iced::futures::StreamExt;
    let mut typing = Some(typed);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut pending = vec![task];
            while let Some(task) = pending.pop() {
                let Some(mut stream) = iced::runtime::task::into_stream(task) else {
                    continue;
                };
                while let Some(action) = stream.next().await {
                    let iced::runtime::Action::Output(cosmic::Action::App(message)) = action else {
                        continue;
                    };
                    let due = matches!(
                        message,
                        Message::Repository(RepositoryAction::AutoSaveDue { .. })
                    );
                    pending.push(app.update(message));
                    if due
                        && app.tab(id).is_some_and(|tab| tab.runtime.is_saving())
                        && let Some(typed) = typing.take()
                    {
                        paste(app, id, typed);
                    }
                }
            }
        });
    assert!(typing.is_none(), "no save started");
}

/// Makes `id`'s next save be refused, as when ceditor cannot place file
/// recovery for it: the tab already answers to another recovery window.
fn refuse_saves(app: &mut Editor, id: CardId) {
    let elsewhere: cagents_ui_kit::operation_recovery::Shared = Default::default();
    if !app
        .tab_mut(id)
        .unwrap()
        .runtime
        .configure_save_recovery(elsewhere, Vec::new())
    {
        // Bound to the window's by an earlier save: the window moves on.
        app.operation_recovery = Default::default();
    }
}

/// `dirty_tab` on a read-only file, whose save was refused, with `copy.txt`
/// beside its folder chosen in the Save as chooser. The task opens the copy.
fn saved_as_copy() -> (tempfile::TempDir, PathBuf, Editor, CardId, Task<Message>) {
    let (parent, root, mut app, id) = dirty_tab(false);
    let file = root.join("a.txt");
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    run_tasks(&mut app, save);
    assert!(app.tab(id).unwrap().runtime.save_error().is_some());
    drop(app.update(Message::Repository(RepositoryAction::SaveAs { card: id })));
    assert!(app.pending_save_as.contains_key(&id));
    let copy = root.with_file_name("copy.txt");
    let opening = app.finish_save_as(id, Ok(Some(copy.clone())));
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed alpha");
    assert!(
        app.tab(id).unwrap().runtime.is_dirty(),
        "the edits stay until the copy is open"
    );
    (parent, copy, app, id, opening)
}

fn text_in(app: &Editor, id: CardId) -> Option<String> {
    app.tab(id).unwrap().runtime.editor_text()
}

#[test]
fn a_file_that_cannot_be_saved_goes_on_as_another_file() {
    let (_parent, copy, mut app, id, opening) = saved_as_copy();
    run_tasks(&mut app, opening);

    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.tabs[0].id, id);
    let opened = app.tabs[1].id;
    assert_eq!(app.active, Some(opened));
    assert_eq!(app.tabs[1].shown_file(), Some(copy.as_path()));
    assert_eq!(text_in(&app, opened).as_deref(), Some("typed alpha"));
    // The first file is back at what is on disk, and says no more of the
    // save that failed. One undo brings the edits back there too.
    let tab = app.tab(id).unwrap();
    assert!(!tab.runtime.is_dirty());
    assert_eq!(tab.runtime.save_error(), None);
    assert_eq!(text_in(&app, id).as_deref(), Some("alpha"));
    drop(app.update(Message::Repository(RepositoryAction::Undo { card: id })));
    assert_eq!(text_in(&app, id).as_deref(), Some("typed alpha"));
    assert!(app.tab(id).unwrap().runtime.is_dirty());
}

#[test]
fn what_is_typed_while_the_copy_opens_goes_into_it() {
    let (_parent, copy, mut app, id, opening) = saved_as_copy();
    paste(&mut app, id, "more ");
    run_tasks(&mut app, opening);
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed more alpha");
    assert!(!app.tab(id).unwrap().runtime.is_dirty());
}

/// The edits leave the first file only once the copy on disk holds them.
#[test]
fn edits_stay_in_the_file_when_the_copy_does_not_hold_them() {
    // Something else writes the copy, with and without more typed here.
    for typed in [false, true] {
        let (_parent, copy, mut app, id, opening) = saved_as_copy();
        if typed {
            paste(&mut app, id, "more ");
        }
        std::fs::write(&copy, "newer\n").unwrap();
        run_tasks(&mut app, opening);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "newer\n");
        assert!(app.tab(id).unwrap().runtime.is_dirty(), "typed: {typed}");
        let expected = if typed {
            "typed more alpha"
        } else {
            "typed alpha"
        };
        assert_eq!(text_in(&app, id).as_deref(), Some(expected));
        let notices = app.notices_text().unwrap();
        assert!(notices.contains("still in a.txt"), "{notices}");
    }

    // The copy is gone before it opens.
    let (_parent, copy, mut app, id, opening) = saved_as_copy();
    std::fs::remove_file(&copy).unwrap();
    run_tasks(&mut app, opening);
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(text_in(&app, id).as_deref(), Some("typed alpha"));
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    let notices = app.notices_text().unwrap();
    assert!(notices.contains("still in a.txt"), "{notices}");
}

#[test]
fn a_cancelled_or_failed_save_as_leaves_the_file_as_it_was() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let nowhere = root.join("missing").join("copy.txt");
    for chosen in [Ok(None), Err("no chooser".into()), Ok(Some(nowhere))] {
        drop(app.save_as(id));
        let task = app.finish_save_as(id, chosen);
        run_tasks(&mut app, task);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(text_in(&app, id).as_deref(), Some("typed alpha"));
        assert!(app.tab(id).unwrap().runtime.is_dirty());
        assert!(app.pending_save_as.is_empty());
    }
    let notices = app.notices_text().unwrap();
    assert!(notices.contains("no chooser"), "{notices}");
    assert!(notices.contains("copy.txt"), "{notices}");
    assert!(notices.contains("another place with Save as."), "{notices}");
}

#[test]
fn a_save_still_running_keeps_the_edits_in_the_file() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let copy = root.with_file_name("copy.txt");
    std::fs::write(&copy, "typed alpha").unwrap();
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    assert!(app.tab(id).unwrap().runtime.is_saving());
    let note = SavedNote {
        original: Some(root.join("a.txt")),
        card: id,
        selection_epoch: app.selection_epoch,
        scratch: None,
        path: copy.clone(),
        text: "typed alpha".into(),
        view: crate::preferences::TabView::default(),
        // It has waited for that save as long as it does.
        waits: 100,
        unconfirmed: false,
    };
    drop(app.open_saved_note(note, Editor::resolve_open(copy)));
    assert_eq!(app.tabs.len(), 2);
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    assert_eq!(text_in(&app, id).as_deref(), Some("typed alpha"));
    run_tasks(&mut app, save);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed alpha"
    );
}

/// Choosing the file itself, or a link to it, is Ctrl+S.
#[cfg(unix)]
#[test]
fn a_file_saved_as_itself_is_saved() {
    for through_link in [false, true] {
        let (_parent, root, mut app, id) = dirty_tab(false);
        let file = root.join("a.txt");
        let link = root.with_file_name("link.txt");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        drop(app.save_as(id));
        let chosen = if through_link { &link } else { &file };
        let task = app.finish_save_as(id, Ok(Some(chosen.clone())));
        run_tasks(&mut app, task);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "typed alpha");
        assert!(link.is_symlink());
        assert_eq!(app.tabs.len(), 1);
        assert!(!app.tab(id).unwrap().runtime.is_dirty());
    }
}

/// The other tab's own edits could still replace the copy on disk.
#[test]
fn edits_stay_while_the_chosen_file_has_edits_of_its_own() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let copy = root.with_file_name("copy.txt");
    std::fs::write(&copy, "theirs").unwrap();
    let open = app.add(Editor::resolve_open(copy.clone()).unwrap(), true);
    run_tasks(&mut app, open);
    let other = app.active.unwrap();
    assert_ne!(other, id);
    paste(&mut app, other, "unsaved ");

    drop(app.save_as(id));
    app.pending_save_as.get_mut(&id).unwrap().replaces = file_version(&copy);
    let task = app.finish_save_as(id, Ok(Some(copy.clone())));
    drop(task);
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed alpha");
    let note = SavedNote {
        original: Some(root.join("a.txt")),
        card: id,
        selection_epoch: app.selection_epoch,
        scratch: None,
        path: copy.clone(),
        text: "typed alpha".into(),
        view: crate::preferences::TabView::default(),
        waits: 0,
        unconfirmed: false,
    };
    let resolved = Editor::resolve_open(copy);
    drop(app.update(Message::NoteSaved(Box::new(note), resolved)));
    assert_eq!(app.tabs.len(), 2);
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    assert_eq!(text_in(&app, other).as_deref(), Some("unsaved theirs"));
    let notices = app.notices_text().unwrap();
    assert!(notices.contains("its tab has other text"), "{notices}");
}

/// Where the copy is and where the edits are is one message.
#[test]
fn a_copy_in_a_tab_that_stays_behind_is_told_once() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let copy = root.with_file_name("copy.txt");
    std::fs::write(&copy, "theirs").unwrap();
    let open = app.add(Editor::resolve_open(copy.clone()).unwrap(), true);
    run_tasks(&mut app, open);
    drop(app.save_as(id));
    let agreed = file_version(&copy);
    let opening = app.update(Message::SavedAs(id, Ok(Some(copy.clone())), agreed));
    // The person goes back to the first file before the copy opens.
    drop(app.update(Message::Select(id)));
    run_tasks(&mut app, opening);
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, Some(id));
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    let told = format!(
        "Saved {}. Your unsaved edits are still in a.txt too.",
        copy.display()
    );
    assert_eq!(app.notices_text(), Some(told));
}

/// The edits go only once the person has the copy in front of them, as text.
#[test]
fn edits_stay_when_the_copy_is_not_shown() {
    for behind in [false, true] {
        let (_parent, copy, mut app, id, opening) = saved_as_copy();
        if behind {
            app.settings_open = true;
        } else {
            let file = std::fs::OpenOptions::new().write(true).open(&copy).unwrap();
            file.set_len(9 * 1024 * 1024).unwrap();
        }
        run_tasks(&mut app, opening);
        assert_eq!(app.tabs.len(), 2);
        assert!(app.tab(id).unwrap().runtime.is_dirty(), "behind: {behind}");
        assert_eq!(text_in(&app, id).as_deref(), Some("typed alpha"));
        assert!(app.saved_copies.is_empty());
        let notices = app.notices_text().unwrap();
        assert!(notices.contains("copy.txt"), "{notices}");
        assert!(notices.contains("still in a.txt"), "{notices}");
        assert_eq!(notices.contains("show it"), !behind, "{notices}");
    }
}

/// A crash could still take the copy, so the edits keep their recovery.
#[test]
fn edits_stay_when_the_disk_did_not_confirm_the_copy() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let copy = root.with_file_name("copy.txt");
    drop(app.save_as(id));
    NEXT_FILE_UNCONFIRMED.set(true);
    let opening = app.finish_save_as(id, Ok(Some(copy)));
    run_tasks(&mut app, opening);
    assert_eq!(app.tabs.len(), 2);
    assert!(app.tab(id).unwrap().runtime.is_dirty());
    let notices = app.notices_text().unwrap();
    assert!(notices.contains("confirm it"), "{notices}");
}

/// A crash could still take the file, so the note and its scratch file stay,
/// also when closing the tab or the window asked for the save.
#[test]
fn a_note_stays_when_the_disk_did_not_confirm_its_file() {
    for closing in [None, Some(false), Some(true)] {
        let directory = tempfile::tempdir().unwrap();
        let mut app = configured(&directory);
        drop(app.update(Message::NewTab));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        paste(&mut app, id, "mine\n");
        let scratch = app.untitled_scratch_path(id).unwrap();
        let destination = directory.path().join("note.txt");
        match closing {
            None => drop(app.save_as(id)),
            Some(window) => {
                drop(app.update(if window {
                    Message::CloseWindow
                } else {
                    Message::CloseTab(id)
                }));
                assert_eq!(app.closing, Some(id));
                drop(app.update(Message::SaveClose));
            }
        }
        NEXT_FILE_UNCONFIRMED.set(true);
        let saved = app.update(Message::SavedAs(id, Ok(Some(destination.clone())), None));
        run_tasks(&mut app, saved);

        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "mine\n");
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.untitled_text(id), "mine\n");
        assert!(scratch.exists(), "closing: {closing:?}");
        assert!(app.opening_saved_notes.is_empty());
        let said = if closing.is_some() {
            assert_eq!(app.closing, Some(id));
            let tab = app.tab(id).unwrap();
            app.close_notice(tab).unwrap().into_owned()
        } else {
            app.notices_text().unwrap()
        };
        assert!(said.contains("confirm it"), "{said}");
        assert!(said.contains("still in the note"), "{said}");
    }
}

/// Such a save left no edits to put in another file.
#[test]
fn a_close_after_an_unconfirmed_save_offers_no_save_as() {
    let (_parent, _root, mut app, id) = dirty_tab(false);
    app.tab_mut(id).unwrap().runtime = RepositoryRuntime::post_persist_warning_fixture(id);
    let runtime = &app.tab(id).unwrap().runtime;
    assert!(runtime.save_error().is_some());
    assert!(!runtime.can_abandon_unsaved_changes());
    app.closing = Some(id);
    let names = dialog_names(&app);
    assert!(!names.iter().any(|name| name == "Save as…"), "{names:?}");
}

/// The prompt would otherwise go on asking as if nothing had been saved.
#[test]
fn a_copy_that_leaves_the_edits_is_named_in_the_close_prompt() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let copy = root.with_file_name("copy.txt");
    std::fs::write(&copy, "theirs").unwrap();
    let open = app.add(Editor::resolve_open(copy.clone()).unwrap(), true);
    run_tasks(&mut app, open);
    // Its own edits could still replace the copy on disk.
    let other = app.active.unwrap();
    paste(&mut app, other, "unsaved ");
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(app.closing, Some(id));
    drop(app.update(Message::SaveCloseAs));
    let agreed = file_version(&copy);
    drop(app.update(Message::SavedAs(id, Ok(Some(copy.clone())), agreed)));
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed alpha");
    assert_eq!(app.closing, Some(id));
    let tab = app.tab(id).unwrap();
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        app.close_notice(tab).as_deref(),
        Some(
            "Saved copy.txt. a.txt still has its unsaved edits: discard them, or cancel and choose."
        )
    );
}

#[test]
fn a_close_whose_save_failed_can_save_as_another_file() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    let offered = |app: &Editor| dialog_names(app).iter().any(|name| name == "Save as…");
    drop(app.update(Message::CloseTab(id)));
    assert!(!offered(&app), "nothing has failed yet");
    let file = root.join("a.txt");
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    let save = app.update(Message::SaveClose);
    run_tasks(&mut app, save);
    assert_eq!(app.closing, Some(id));
    assert!(offered(&app));

    drop(app.update(Message::SaveCloseAs));
    let copy = root.with_file_name("copy.txt");
    let close = app.update(Message::SavedAs(id, Ok(Some(copy.clone())), None));
    run_tasks(&mut app, close);
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed alpha");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha");
    assert!(app.tab(id).is_none());
    assert_eq!(app.closing, None);
}

/// Why the chooser is back is an answer, which cancelling it doesn't take
/// away, and which doesn't keep the copy behind it.
#[test]
fn a_chooser_that_asks_again_says_why_until_it_is_answered() {
    for cancelled in [true, false] {
        let (_parent, root, mut app, id) = dirty_tab(false);
        drop(app.save_as(id));
        let copy = root.with_file_name("copy.txt");
        std::fs::write(&copy, "theirs").unwrap();
        drop(app.update(Message::SavedAs(id, Ok(Some(copy.clone())), None)));
        assert!(app.notices_open);
        let agreed = file_version(&copy);
        let chosen = (!cancelled).then(|| copy.clone());
        let task = app.update(Message::SavedAs(id, Ok(chosen), agreed));
        run_tasks(&mut app, task);
        assert_eq!(app.notices_open, cancelled);
        assert_eq!(app.tab(id).unwrap().runtime.is_dirty(), cancelled);
        if cancelled {
            let notices = app.notices_text().unwrap();
            assert!(notices.contains("changed after you chose it"), "{notices}");
        } else {
            assert_eq!(app.notices_text(), None);
            let shown = app.current().unwrap().shown_file();
            assert_eq!(shown, Some(copy.as_path()));
        }
    }
}

/// A chooser answered after the tab went on to another file saves the text
/// it was opened for, and leaves the tab alone.
#[test]
fn a_copy_of_a_file_its_tab_has_left_opens_on_its_own() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    drop(app.save_as(id));
    let save = app.update(Message::Repository(RepositoryAction::Save {
        card: id,
        overwrite: false,
    }));
    run_tasks(&mut app, save);
    let next = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, next);
    paste(&mut app, id, "kept ");
    let copy = root.with_file_name("copy.txt");
    let task = app.finish_save_as(id, Ok(Some(copy.clone())));
    run_tasks(&mut app, task);
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed alpha");
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(text_in(&app, id).as_deref(), Some("kept beta"));
    assert!(app.tab(id).unwrap().runtime.is_dirty());
}

#[test]
fn saving_as_another_file_answers_the_prompt_that_holds_the_window_open() {
    let (_parent, root, mut app, id) = dirty_tab(false);
    drop(app.save_as(id));
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(id));
    // Cancelled, the chooser leaves the prompt as it was.
    drop(app.finish_save_as(id, Ok(None)));
    assert_eq!(app.closing, Some(id));
    assert!(app.exiting);

    let (_parent, other_root, mut other, card) = dirty_tab(false);
    drop(other.save_as(card));
    drop(other.update(Message::CloseWindow));
    let copy = other_root.with_file_name("copy.txt");
    drop(other.finish_save_as(card, Ok(Some(copy.clone()))));
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "typed alpha");
    assert!(other.tabs.is_empty(), "the window closes");
    for root in [root, other_root] {
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "alpha"
        );
    }
}

#[test]
fn the_save_as_chord_asks_where_unless_a_dialog_is_open() {
    let (_parent, _root, mut app, id) = dirty_tab(false);
    let mut chord = character_key("s", keyboard::key::Code::KeyS);
    let keyboard::Event::KeyPressed { modifiers, .. } = &mut chord else {
        unreachable!("a press");
    };
    *modifiers = keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT;
    assert_eq!(app.pressed_shortcut(&chord), Some(EditorShortcut::SaveAs));
    app.settings_open = true;
    drop(app.update(Message::Key(chord.clone(), false)));
    assert!(app.pending_save_as.is_empty());
    app.settings_open = false;
    drop(app.update(Message::Key(chord, false)));
    assert!(app.pending_save_as.contains_key(&id));
}

#[test]
fn typing_while_leaving_saves_again_and_then_opens() {
    let (_parent, root, mut app, id) = dirty_tab(true);
    let task = app.request_file(id, "b.txt".into());
    run_tasks_typing_during_save(&mut app, task, id, "more ");
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed more alpha"
    );
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("b.txt")));
    assert_eq!(app.tabs.len(), 1);
}

#[test]
fn a_refused_save_opens_the_file_beside_the_edits() {
    let (_parent, root, mut app, id) = dirty_tab(true);
    refuse_saves(&mut app, id);
    let task = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, task);
    assert_eq!(app.tabs.len(), 2);
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.runtime.is_dirty());
    assert!(tab.pending_file.is_none());
    assert_eq!(
        app.tabs[1].runtime.selected_path(),
        Some(Path::new("b.txt"))
    );
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "alpha"
    );
}

#[test]
fn back_over_a_refused_save_refuses_rather_than_opening_beside() {
    let (_parent, _root, mut app, id) = dirty_tab(true);
    // Visit b.txt and come back, saving on the way.
    let task = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, task);
    let task = app.update(Message::Navigate(Direction::Back));
    run_tasks(&mut app, task);
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("a.txt"))
    );
    paste(&mut app, id, "again ");
    refuse_saves(&mut app, id);
    app.notice = None;
    let task = app.update(Message::Navigate(Direction::Forward));
    run_tasks(&mut app, task);
    assert_eq!(app.tabs.len(), 1, "history opens nothing beside");
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        app.notice.as_deref(),
        Some("Save or discard changes in a.txt before navigating.")
    );
}

/// A folder tab with `a.txt` opened from it and edited, which autosave
/// still owes a save.
fn edited_file_opened_from_its_folder() -> (tempfile::TempDir, PathBuf, Editor, CardId) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().canonicalize().unwrap().join("folder");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(root.join("a.txt"), "saved\n").unwrap();
    std::fs::write(root.join("b.txt"), "beta\n").unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    app.settings.editor_auto_save = true;
    app.tab_mut(id).unwrap().runtime.set_auto_save(true);
    let open = app.request_file(id, "a.txt".into());
    run_tasks(&mut app, open);
    paste(&mut app, id, "typed ");
    assert!(app.tab(id).unwrap().runtime.blocks_navigation());
    (parent, root, app, id)
}

#[test]
fn back_to_the_folder_waits_for_the_file_to_be_saved() {
    let (_parent, root, mut app, id) = edited_file_opened_from_its_folder();
    let back = app.update(Message::Navigate(Direction::Back));
    // Until then the tab is still the file's, and pressing Back again asks
    // for nothing more.
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert_eq!(tab.title, "a.txt");
    assert_eq!(tab.shown_file(), Some(root.join("a.txt").as_path()));
    drop(app.update(Message::Navigate(Direction::Back)));
    run_tasks_typing_during_save(&mut app, back, id, "more ");
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), None);
    assert!(tab.owned_file.is_none());
    assert_eq!(tab.title, root.file_name().unwrap().to_string_lossy());
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed more saved\n"
    );
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
    let forward = app.update(Message::Navigate(Direction::Forward));
    run_tasks(&mut app, forward);
    assert_eq!(app.tab(id).unwrap().title, "a.txt");
}

#[test]
fn back_to_the_folder_goes_ahead_once_quick_open_closes() {
    for close in [Message::CloseQuickOpen, Message::QuickOpen] {
        let (_parent, _root, mut app, id) = edited_file_opened_from_its_folder();
        let back = app.update(Message::Navigate(Direction::Back));
        drop(app.update(Message::QuickOpen));
        run_tasks(&mut app, back);
        let tab = app.tab(id).unwrap();
        assert!(!tab.runtime.blocks_navigation(), "the save landed");
        assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
        let closed = app.update(close);
        run_tasks(&mut app, closed);
        assert!(app.quick_open.is_none());
        assert_eq!(app.tab(id).unwrap().runtime.selected_path(), None);
    }
}

#[test]
fn a_choice_in_quick_open_supersedes_a_step_back_to_the_folder() {
    for (query, pick, shown) in [
        (":1", None, "a.txt"),
        ("", Some("a.txt"), "a.txt"),
        ("", Some("b.txt"), "b.txt"),
    ] {
        let (_parent, _root, mut app, id) = edited_file_opened_from_its_folder();
        let back = app.update(Message::Navigate(Direction::Back));
        drop(app.update(Message::QuickOpen));
        drop(app.update(Message::QuickOpenQueryChanged(query.into())));
        run_tasks(&mut app, back);
        let picked = app.update(Message::QuickOpenPick(pick.map(PathBuf::from)));
        run_tasks(&mut app, picked);
        assert!(app.quick_open.is_none());
        let selected = |app: &Editor| {
            let path = app.tab(id).unwrap().runtime.selected_path();
            path.map(Path::to_path_buf)
        };
        assert_eq!(selected(&app), Some(shown.into()));
        // Nor does a later save take the reader away.
        paste(&mut app, id, "more ");
        let save = app.save_now(id);
        run_tasks(&mut app, save);
        assert!(!app.tab(id).unwrap().runtime.is_dirty());
        assert_eq!(selected(&app), Some(shown.into()));
    }
}

#[test]
fn a_file_dialogs_late_answer_opens_behind_a_choice_in_quick_open() {
    for (query, pick) in [(":2", None), ("", Some("a.txt")), ("", Some("b.txt"))] {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().canonicalize().unwrap().join("folder");
        std::fs::create_dir(&root).unwrap();
        for file in ["a.txt", "b.txt"] {
            std::fs::write(root.join(file), "one\ntwo\n").unwrap();
        }
        let chosen = parent.path().join("chosen.txt");
        std::fs::write(&chosen, "chosen\n").unwrap();
        let mut app = editor();
        let id = open_real_folder(&mut app, &root, None);
        let open = app.request_file(id, "a.txt".into());
        run_tasks(&mut app, open);

        drop(app.update(Message::Choose(false)));
        let answer = Message::Chosen(app.selection_epoch, Ok(Some(chosen)));
        drop(app.update(Message::QuickOpen));
        drop(app.update(Message::QuickOpenQueryChanged(query.into())));
        let picked = app.update(Message::QuickOpenPick(pick.map(PathBuf::from)));
        run_tasks(&mut app, picked);
        let opened = app.update(answer);
        run_tasks(&mut app, opened);
        assert_eq!(app.tabs.len(), 2, "{query:?} {pick:?}");
        assert_eq!(app.active, Some(id), "{query:?} {pick:?}");
    }
}

#[test]
fn a_file_dialogs_late_answer_says_that_the_file_is_open_already() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let shown = open_real_folder(&mut app, &root, Some("a.txt"));
    let other = open_real_folder(&mut app, &root.join("sub"), Some("b.txt"));

    for (front, told) in [
        (other, Some("a.txt is already open in another tab.")),
        (shown, None),
    ] {
        app.notice = None;
        drop(app.update(Message::Choose(false)));
        let answer = Message::Chosen(app.selection_epoch, Ok(Some(root.join("a.txt"))));
        // The reader goes elsewhere before the dialog answers.
        for id in [shown, other, front] {
            drop(app.update(Message::Select(id)));
        }
        let opened = app.update(answer);
        run_tasks(&mut app, opened);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active, Some(front));
        assert_eq!(app.notice.as_deref(), told);
    }
}

#[test]
fn back_to_the_folder_over_a_refused_save_keeps_the_file_and_the_step() {
    let (_parent, _root, mut app, id) = edited_file_opened_from_its_folder();
    refuse_saves(&mut app, id);
    let back = app.update(Message::Navigate(Direction::Back));
    run_tasks(&mut app, back);
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.title, "a.txt");
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("a.txt")));
    assert!(tab.runtime.is_dirty());
    assert_eq!(
        app.notice.as_deref(),
        Some("Save or discard changes in a.txt before navigating.")
    );
    let runtime = &mut app.tab_mut(id).unwrap().runtime;
    assert!(runtime.abandon_unsaved_changes());
    let back = app.update(Message::Navigate(Direction::Back));
    run_tasks(&mut app, back);
    assert_eq!(app.tab(id).unwrap().runtime.selected_path(), None);
}

#[test]
fn choosing_a_file_supersedes_a_step_back_to_the_folder() {
    let (_parent, root, mut app, id) = edited_file_opened_from_its_folder();
    let back = app.update(Message::Navigate(Direction::Back));
    let open = app.request_file(id, "b.txt".into());
    run_tasks(&mut app, Task::batch([back, open]));
    let tab = app.tab(id).unwrap();
    assert_eq!(tab.runtime.selected_path(), Some(Path::new("b.txt")));
    assert_eq!(tab.title, "b.txt");
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed saved\n"
    );
}

#[test]
fn closing_over_a_refused_save_asks_instead() {
    let (_parent, _root, mut app, id) = dirty_tab(true);
    refuse_saves(&mut app, id);
    let task = app.update(Message::CloseTab(id));
    run_tasks(&mut app, task);
    assert_eq!(app.closing, Some(id));
    let tab = app.tab(id).unwrap();
    assert!(!tab.close_when_saved, "a later save must not close the tab");
    assert!(tab.runtime.is_dirty());
}

#[test]
fn closing_over_a_failed_save_asks_with_its_error() {
    use std::os::unix::fs::PermissionsExt;
    let (_parent, root, mut app, id) = dirty_tab(true);
    let task = app.update(Message::CloseTab(id));
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    run_tasks(&mut app, task);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    if std::fs::read_to_string(root.join("a.txt")).unwrap() != "alpha" {
        // Running as a user permissions do not stop; nothing to observe.
        return;
    }
    assert_eq!(app.closing, Some(id));
    let tab = app.tab(id).unwrap();
    assert!(!tab.close_when_saved);
    assert!(tab.runtime.save_error().is_some());
}

#[test]
fn closing_while_an_open_waits_on_the_save_just_closes() {
    let (_parent, root, mut app, id) = dirty_tab(true);
    let open = app.request_file(id, "b.txt".into());
    let close = app.update(Message::CloseTab(id));
    run_tasks(&mut app, Task::batch([open, close]));
    assert!(app.tabs.is_empty());
    assert_eq!(app.closing, None);
    assert_eq!(
        std::fs::read_to_string(root.join("a.txt")).unwrap(),
        "typed alpha"
    );
}

#[test]
fn cancelling_window_close_keeps_edits_already_discarded() {
    let (_parent, root, mut app, first) = dirty_tab(false);
    let task = app.add(
        Opened {
            root: root.clone(),
            file: Some("b.txt".into()),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        },
        true,
    );
    run_tasks(&mut app, task);
    let second = app.active.unwrap();
    paste(&mut app, second, "typed ");
    drop(app.update(Message::CloseWindow));
    assert_eq!(app.closing, Some(first));
    drop(app.update(Message::DiscardClose));
    assert_eq!(app.closing, Some(second));
    drop(app.update(Message::CancelClose));
    let runtime = &app.tab(first).unwrap().runtime;
    assert!(runtime.is_dirty());
    assert_eq!(runtime.editor_text().as_deref(), Some("typed alpha"));

    // The next close asks about both again, and discards them once every
    // answer is in.
    drop(app.update(Message::CloseWindow));
    for id in [first, second] {
        assert_eq!(app.closing, Some(id));
        drop(app.update(Message::DiscardClose));
    }
    assert!(app.tabs.is_empty());
    for (file, text) in [("a.txt", "alpha"), ("b.txt", "beta")] {
        assert_eq!(std::fs::read_to_string(root.join(file)).unwrap(), text);
    }
}

#[test]
fn closing_the_window_saves_autosaved_tabs_rather_than_asking() {
    let (_parent, root, mut app, first) = dirty_tab(true);
    let task = app.add(
        Opened {
            root: root.clone(),
            file: Some("b.txt".into()),
            snapshot: None,
            language: None,
            symlinks: Vec::new(),
        },
        true,
    );
    run_tasks(&mut app, task);
    let second = app.active.unwrap();
    assert_ne!(first, second);
    paste(&mut app, second, "typed ");
    let task = app.update(Message::CloseWindow);
    assert_eq!(app.closing, None, "no Save or Discard prompt");
    run_tasks(&mut app, task);
    assert!(app.tabs.is_empty());
    assert_eq!(app.closing, None);
    for (name, text) in [("a.txt", "typed alpha"), ("b.txt", "typed beta")] {
        assert_eq!(std::fs::read_to_string(root.join(name)).unwrap(), text);
    }
}

#[test]
fn closing_without_autosave_still_asks() {
    let (_parent, _root, mut app, id) = dirty_tab(false);
    drop(app.update(Message::CloseTab(id)));
    assert_eq!(app.closing, Some(id));
}

#[test]
fn reopening_a_closed_tab_puts_it_back_where_it_was_on_its_file() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("folder");
    std::fs::create_dir_all(root.join("src")).unwrap();
    for name in ["a.txt", "src/b.txt", "c.txt"] {
        std::fs::write(root.join(name), name).unwrap();
    }
    let root = root.canonicalize().unwrap();
    let mut app = editor();
    let folder = root.to_str().unwrap();
    let ids: Vec<_> = ["a.txt", "src/b.txt", "c.txt"]
        .into_iter()
        .map(|file| add(&mut app, folder, Some(file)))
        .collect();
    drop(app.update(Message::CloseTab(ids[1])));
    assert_eq!(app.tabs.len(), 2);
    let task = app.update(Message::ReopenClosedTab);
    run_tasks(&mut app, task);
    assert_eq!(app.tabs.len(), 3);
    let reopened = &app.tabs[1];
    assert_eq!(app.active, Some(reopened.id));
    // The folder the tab had, not the file's own directory.
    assert_eq!(reopened.runtime.descriptor.worktree, root);
    assert_eq!(
        reopened.runtime.selected_path(),
        Some(Path::new("src/b.txt"))
    );
    assert!(app.closed_tabs.is_empty());
    // Nothing left to reopen does nothing.
    let task = app.update(Message::ReopenClosedTab);
    run_tasks(&mut app, task);
    assert_eq!(app.tabs.len(), 3);
}

#[test]
fn a_closed_tab_whose_file_is_gone_reopens_on_its_folder() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("folder");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("a.txt"), "a").unwrap();
    let root = root.canonicalize().unwrap();
    let mut app = editor();
    let id = add(&mut app, root.to_str().unwrap(), Some("a.txt"));
    load_selected(&mut app, id);
    drop(
        app.tab_mut(id)
            .unwrap()
            .runtime
            .restore_find(id, "a".into()),
    );
    drop(app.update(Message::CloseTab(id)));
    std::fs::remove_file(root.join("a.txt")).unwrap();
    let task = app.update(Message::ReopenClosedTab);
    run_tasks(&mut app, task);
    assert_eq!(app.tabs.len(), 1);
    let reopened = &app.tabs[0];
    assert_eq!(reopened.runtime.descriptor.worktree, root);
    assert_eq!(reopened.runtime.selected_path(), None);
    // Find stays closed for whichever file is chosen next.
    assert_eq!(reopened.pending_find, None);
    assert!(app.notices_text().is_none(), "{:?}", app.notices_text());
}

#[test]
fn a_reopened_tab_shows_its_file_as_it_was_left() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("folder");
    std::fs::create_dir_all(&root).unwrap();
    let lines: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    for name in ["code.txt", "notes.md", "last.txt"] {
        std::fs::write(root.join(name), &lines).unwrap();
    }
    let root = root.canonicalize().unwrap();
    let mut app = editor();
    let ids: Vec<_> = ["code.txt", "notes.md", "last.txt"]
        .into_iter()
        .map(|file| {
            let id = add(&mut app, root.to_str().unwrap(), Some(file));
            load_selected(&mut app, id);
            id
        })
        .collect();
    drop(app.update(Message::Select(ids[0])));
    drop(app.go_to_line_here(
        ids[0],
        LineTarget {
            line: 120,
            column: Some(3),
        },
    ));
    let code = &mut app.tab_mut(ids[0]).unwrap().runtime;
    drop(code.restore_find(ids[0], "line 12".into()));
    drop(app.update(Message::CloseTab(ids[0])));
    let task = app.update(Message::ReopenClosedTab);
    run_tasks(&mut app, task);
    // Back at its place in the strip, not on the tab that was last.
    let code = &app.tabs[0].runtime;
    assert_eq!(code.selected_path(), Some(Path::new("code.txt")));
    let caret = code
        .navigation()
        .and_then(|navigation| navigation.editor)
        .map(|editor| (editor.caret.line, editor.caret.column));
    assert_eq!(caret, Some((119, 2)));
    assert_eq!(code.find_query(), Some("line 12"));

    drop(app.update(Message::Select(ids[1])));
    let notes = &mut app.tab_mut(ids[1]).unwrap().runtime;
    drop(notes.preview_at(ids[1], 520.0));
    drop(app.update(Message::CloseTab(ids[1])));
    let task = app.update(Message::ReopenClosedTab);
    run_tasks(&mut app, task);
    let notes = &app.tabs[1].runtime;
    assert_eq!(notes.selected_path(), Some(Path::new("notes.md")));
    assert!(notes.preview_surface_visible());
    assert_eq!(notes.preview_scroll(), Some(520.0));
}

#[test]
fn untitled_notes_are_not_remembered_for_reopening() {
    let directory = tempfile::tempdir().unwrap();
    let mut app = configured(&directory);
    drop(app.update(Message::NewTab));
    let id = app.active.unwrap();
    drop(app.update(Message::CloseTab(id)));
    assert!(app.tabs.iter().all(|tab| tab.id != id));
    assert!(app.closed_tabs.is_empty());
}

#[test]
fn page_keys_step_through_the_strip_and_alt_digits_jump_to_a_place() {
    use keyboard::Modifiers;
    let mut app = editor();
    let ids: Vec<_> = (0..4)
        .map(|index| add(&mut app, "/workspace", Some(&format!("{index}.rs"))))
        .collect();
    let press = |app: &mut Editor, event: keyboard::Event| {
        drop(app.update(Message::Key(event, false)));
        app.active.unwrap()
    };
    let next = named_key(keyboard::key::Named::PageDown, Modifiers::CTRL);
    let previous = named_key(keyboard::key::Named::PageUp, Modifiers::CTRL);
    assert_eq!(press(&mut app, next.clone()), ids[0], "wraps to the first");
    assert_eq!(
        press(&mut app, previous.clone()),
        ids[3],
        "wraps to the last"
    );
    assert_eq!(press(&mut app, previous.clone()), ids[2]);
    let digit = |digit: &str, code| {
        let event = character_key(digit, code);
        let keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            location,
            text,
            repeat,
            ..
        } = event
        else {
            unreachable!()
        };
        keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            location,
            modifiers: Modifiers::ALT,
            text,
            repeat,
        }
    };
    assert_eq!(
        press(&mut app, digit("1", keyboard::key::Code::Digit1)),
        ids[0]
    );
    assert_eq!(
        press(&mut app, digit("9", keyboard::key::Code::Digit9)),
        ids[3],
        "Alt+9 is the last tab"
    );
    assert_eq!(
        press(&mut app, digit("2", keyboard::key::Code::Digit2)),
        ids[1]
    );
    // Strip order, not the order tabs were used in.
    assert_eq!(press(&mut app, next.clone()), ids[2]);
    // A text field typed the digit; the tab stays.
    drop(app.update(Message::Key(digit("1", keyboard::key::Code::Digit1), true)));
    assert_eq!(app.active, Some(ids[2]));
    // With Shift the chord is the buffer's.
    let mut shifted = digit("1", keyboard::key::Code::Digit1);
    if let keyboard::Event::KeyPressed { modifiers, .. } = &mut shifted {
        *modifiers |= Modifiers::SHIFT;
    }
    assert_eq!(press(&mut app, shifted), ids[2]);
    // The digit row counts where its unshifted keys type symbols.
    let azerty = keyboard::Event::KeyPressed {
        key: keyboard::Key::Character("&".into()),
        modified_key: keyboard::Key::Character("&".into()),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Digit1),
        location: keyboard::Location::Standard,
        modifiers: Modifiers::ALT,
        text: None,
        repeat: false,
    };
    assert_eq!(press(&mut app, azerty), ids[0]);
    drop(app.update(Message::GoToTab(2)));
    // A dialog keeps the keyboard.
    app.settings_open = true;
    assert_eq!(press(&mut app, next), ids[2]);
    assert_eq!(
        press(&mut app, digit("1", keyboard::key::Code::Digit1)),
        ids[2]
    );
}

/// A saved tab with no view, reopened with `focus`.
fn restored_tab(focus: bool, opened: Result<Opened, String>) -> RestoredTab {
    RestoredTab {
        focus,
        view: None,
        opened,
    }
}

#[test]
fn every_failed_session_entry_is_reported() {
    let mut app = editor();
    drop(app.update(Message::SessionOpened(
        0,
        vec![restored_tab(false, Err("/gone/one: missing".into()))],
        vec![(None, Err("/gone/two: missing".into()))],
    )));
    let notice = app.notice.as_deref().unwrap();
    assert!(notice.starts_with("2 files or folders couldn't be opened"));
    assert!(notice.contains("/gone/one: missing"));
    assert!(notice.contains("/gone/two: missing"));
}

/// Copy image in a tab showing a picture copies the pixels the tab decoded,
/// as PNG, and says so once the clipboard has them, or that it doesn't; an
/// encode a later copy superseded copies nothing.
#[test]
fn copy_image_copies_the_pixels_a_tab_shows() {
    let directory = git_fixture();
    let root = directory.path();
    image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 200]))
        .save(root.join("chart.png"))
        .unwrap();
    let mut app = editor();
    let card = open_real_git(&mut app, root, Some("chart.png"));
    assert!(app.tab(card).unwrap().runtime.shown_image().is_some());

    let mut copied = None;
    let task = app.update(Message::Repository(RepositoryAction::CopyImage { card }));
    run_tasks_observing(&mut app, task, |message| {
        if let Message::ImageEncoded(_, result) = message {
            copied = Some(result.clone());
        }
    });
    let png = copied.expect("the image is encoded").unwrap();
    let decoded = image::load_from_memory_with_format(png.bytes(), image::ImageFormat::Png)
        .unwrap()
        .into_rgba8();
    assert_eq!(decoded.dimensions(), (3, 2));
    assert!(decoded.pixels().all(|pixel| pixel.0 == [10, 20, 30, 200]));
    assert_ne!(
        app.notices_text().as_deref(),
        Some("Copied image"),
        "the clipboard hasn't answered"
    );

    let copy = app.clipboard_copy;
    drop(app.update(Message::ImageWritten(copy, Ok(()))));
    assert_eq!(app.notices_text().as_deref(), Some("Copied image"));
    let unfocused = Err(iced::runtime::clipboard::WriteError::Unfocused);
    drop(app.update(Message::ImageWritten(copy, unfocused)));
    assert_eq!(
        app.notices_text().as_deref(),
        Some("The image wasn't copied because this window lost focus first. Copy it again.")
    );

    drop(app.update(Message::Dismiss));
    let stale = copy - 1;
    drop(app.update(Message::ImageEncoded(stale, Ok(png))));
    drop(app.update(Message::ImageWritten(stale, Ok(()))));
    assert_eq!(app.notices_text(), None);
}

#[test]
fn external_links_route_through_shared_system_url_opener() {
    let mut app = editor();
    let opened = Arc::new(std::sync::Mutex::new(Vec::new()));
    app.system_url_opener =
        cagents_ui_kit::file_manager::SystemUrlOpener::Recording(Arc::clone(&opened));
    let url = cagents_ui_kit::file_manager::Url::parse("https://example.com/pull/42").unwrap();
    let task = app.open_external_link(url.clone());
    run_tasks_observing(&mut app, task, |_| {});
    assert_eq!(*opened.lock().unwrap(), vec![url]);
    assert_eq!(app.notices_text(), None);
}

/// #7841: Escape gives up the keyboard in the standalone editor's buffer
/// without losing its place in the Tab order, so Tab moves to the control
/// after the buffer and Shift+Tab to the one before it, as in the
/// workspace, rather than to either end of the window.
#[test]
fn escape_then_tab_moves_on_from_the_buffer() {
    use cosmic::iced::advanced::clipboard;
    use cosmic::iced::advanced::widget::{Id, Operation, operation::focusable};
    use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
    use cosmic::iced::{Event, Point, Rectangle, Size, mouse};

    /// The Tab stops in order, and the focused one.
    #[derive(Default)]
    struct Stops {
        order: Vec<Option<Id>>,
        focused: Option<Id>,
    }
    impl Operation for Stops {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&Id>,
            _: Rectangle,
            state: &mut dyn focusable::Focusable,
        ) {
            if state.is_focus_stop() || state.is_focused() {
                self.order.push(id.cloned());
            }
            if state.is_focused() {
                self.focused = id.cloned();
            }
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    std::fs::write(root.join("notes.txt"), "alpha\n").unwrap();
    let mut app = editor();
    let id = open_git(&mut app, root, Some("notes.txt"), Vec::new());
    file_loaded(&mut app, id, root, "notes.txt");
    let buffer = cagents_ui_kit::repository_widget::editor_focus_id(id);
    let mut renderer = cagents_ui_kit::ui_controls::accessibility_probe::headless_renderer();
    for (modifiers, step) in [
        (keyboard::Modifiers::empty(), 1),
        (keyboard::Modifiers::SHIFT, -1),
    ] {
        let mut ui = UserInterface::build(
            app.view(),
            Size::new(1200.0, 800.0),
            Cache::new(),
            &mut renderer,
        );
        ui.operate(&renderer, &mut focusable::focus::<()>(buffer.clone()));
        let mut stops = Stops::default();
        ui.operate(&renderer, &mut stops);
        assert_eq!(
            stops.focused.as_ref(),
            Some(&buffer),
            "the buffer took focus"
        );
        let at = stops
            .order
            .iter()
            .position(|stop| stop.as_ref() == Some(&buffer))
            .expect("the buffer is a Tab stop");
        // Either end wraps, as the window's own traversal does.
        let count = stops.order.len() as isize;
        let expected = stops.order[(at as isize + step).rem_euclid(count) as usize].clone();
        for event in [
            named_key(keyboard::key::Named::Escape, keyboard::Modifiers::empty()),
            named_key(keyboard::key::Named::Tab, modifiers),
        ] {
            let _ = ui.update(
                &[Event::Keyboard(event)],
                mouse::Cursor::Available(Point::new(1.0, 1.0)),
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
        }
        let mut after = Stops::default();
        ui.operate(&renderer, &mut after);
        assert!(expected.is_some(), "{modifiers:?}: the next stop has an id");
        assert_eq!(after.focused, expected, "{modifiers:?}");
    }
}

#[test]
fn a_restored_session_reopens_each_file_where_and_how_it_was_left() {
    use cagents::model::EditorPosition;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let code = root.join("code.rs");
    let notes = root.join("notes.md");
    let lines: String = (1..=200).map(|line| format!("line {line}\n")).collect();
    std::fs::write(&code, &lines).unwrap();
    let md_body: String = (1..=80)
        .map(|i| format!("## Section {i}\n\nparagraph needle {i}\n\n"))
        .collect();
    std::fs::write(&notes, format!("# Notes\n\n{md_body}")).unwrap();
    let mut app = configured(&directory);
    let mut ids = Vec::new();
    for path in [&code, &notes] {
        drop(app.update(Message::DocumentOpened(
            0,
            None,
            Editor::resolve_open(path.clone()),
        )));
        let id = app.active.unwrap();
        load_selected(&mut app, id);
        ids.push(id);
    }
    drop(app.go_to_line_here(
        ids[0],
        LineTarget {
            line: 120,
            column: Some(3),
        },
    ));
    drop(
        app.tab_mut(ids[0])
            .unwrap()
            .runtime
            .restore_find(ids[0], "line 12".into()),
    );
    drop(
        app.tab_mut(ids[1])
            .unwrap()
            .runtime
            .preview_at(ids[1], 520.0),
    );
    drop(
        app.tab_mut(ids[1])
            .unwrap()
            .runtime
            .restore_find(ids[1], "needle".into()),
    );
    let session = app.session();
    let views: Vec<_> = session
        .views
        .iter()
        .cloned()
        .map(|view| view.unwrap())
        .collect();
    assert_eq!(views.len(), 2);
    assert_eq!(
        views[0].editor.unwrap().caret,
        EditorPosition {
            line: 119,
            column: 2
        }
    );
    assert!(!views[0].preview);
    assert_eq!(views[0].preview_scroll, None);
    assert_eq!(views[0].find.as_deref(), Some("line 12"));
    assert!(views[1].preview);
    assert_eq!(views[1].preview_scroll, Some(520.0));
    assert_eq!(views[1].find.as_deref(), Some("needle"));

    // Before either file has loaded, the session still records where they
    // were left: a tab never visited keeps its preview scroll and Find query.
    let opened = Editor::resolve_startup(session.startup_paths(true));
    let mut restored = configured(&directory);
    restored.restoring_session = true;
    drop(restored.update(Message::SessionOpened(0, opened, Vec::new())));
    assert_eq!(restored.session().views, session.views);

    let restored_ids: Vec<_> = restored.tabs.iter().map(|tab| tab.id).collect();
    // Load BOTH tabs while notes.md stays active and code.rs remains an
    // unvisited background tab: the session must still retain both tabs'
    // views verbatim even after background FileLoaded.
    load_selected(&mut restored, restored_ids[1]);
    load_selected(&mut restored, restored_ids[0]);
    assert_eq!(restored.session().views, session.views);
    let notes_tab = &restored.tab(restored_ids[1]).unwrap().runtime;
    assert!(
        notes_tab.preview_surface_visible(),
        "the active Markdown file is previewed as it was left"
    );
    assert_eq!(notes_tab.preview_scroll(), Some(520.0));
    assert_eq!(notes_tab.find_query(), Some("needle"));

    // Switching via Message::Select onto the already-loaded background tab
    // applies its pending Find without moving its caret, while closing Find on
    // the outgoing tab (preserving notes.md's Preview scroll).
    drop(restored.update(Message::Select(restored_ids[0])));
    let code_tab = &restored.tab(restored_ids[0]).unwrap().runtime;
    assert_eq!(
        code_tab
            .navigation()
            .and_then(|navigation| navigation.editor)
            .map(|editor| editor.caret),
        Some(EditorPosition {
            line: 119,
            column: 2
        })
    );
    assert!(code_tab.editable_surface_visible());
    assert_eq!(code_tab.find_query(), Some("line 12"));
    let notes_tab = &restored.tab(restored_ids[1]).unwrap().runtime;
    assert_eq!(notes_tab.preview_scroll(), Some(520.0));
    assert_eq!(
        notes_tab.find_query(),
        None,
        "switching tabs dismisses Find on the outgoing tab"
    );

    // Closing the active tab to reveal an already-loaded background restored
    // tab applies its deferred Preview scroll and Find via post-update hook.
    let mut closing_active = configured(&directory);
    closing_active.restoring_session = true;
    let mut active_first = session.clone();
    active_first.active = Some(0);
    drop(closing_active.update(Message::SessionOpened(
        0,
        Editor::resolve_startup(active_first.startup_paths(true)),
        Vec::new(),
    )));
    let close_ids: Vec<_> = closing_active.tabs.iter().map(|tab| tab.id).collect();
    load_selected(&mut closing_active, close_ids[0]);
    load_selected(&mut closing_active, close_ids[1]);
    assert_eq!(closing_active.active, Some(close_ids[0]));
    drop(closing_active.update(Message::CloseTab(close_ids[0])));
    assert_eq!(closing_active.active, Some(close_ids[1]));
    let revealed = &closing_active.tab(close_ids[1]).unwrap().runtime;
    assert!(revealed.preview_surface_visible());
    assert_eq!(revealed.preview_scroll(), Some(520.0));
    assert_eq!(revealed.find_query(), Some("needle"));

    // Wheel-only preview scroll persists when focus leaves the window.
    closing_active.owns_session = true;
    closing_active.saved_session = closing_active.session();
    drop(
        closing_active
            .tab_mut(close_ids[1])
            .unwrap()
            .runtime
            .preview_at(close_ids[1], 740.0),
    );
    let main_window = window::Id::unique();
    closing_active.core.set_main_window_id(Some(main_window));
    let save_task = closing_active.update(Message::WindowFocused(main_window, false));
    assert!(
        save_task.units() > 0,
        "focus loss must queue session save when preview scroll changed"
    );
    assert_eq!(
        closing_active.saved_session.views[0]
            .as_ref()
            .and_then(|v| v.preview_scroll),
        Some(740.0)
    );

    // Navigating away from a never-visited restored tab clears pending preview
    // scroll and pending Find so they do not leak onto another file.
    let mut fresh = configured(&directory);
    fresh.restoring_session = true;
    drop(fresh.update(Message::SessionOpened(
        0,
        Editor::resolve_startup(active_first.startup_paths(true)),
        Vec::new(),
    )));
    let background_id = fresh.tabs[1].id;
    assert_ne!(fresh.active, Some(background_id));
    assert_eq!(
        fresh.tab(background_id).unwrap().pending_preview_scroll,
        Some(520.0)
    );
    assert_eq!(
        fresh.tab(background_id).unwrap().pending_find.as_deref(),
        Some("needle")
    );
    drop(fresh.request_file(background_id, PathBuf::from("code.rs")));
    assert_eq!(
        fresh.tab(background_id).unwrap().pending_preview_scroll,
        None
    );
    assert_eq!(fresh.tab(background_id).unwrap().pending_find, None);
}

#[test]
fn the_window_reopens_at_the_size_it_was_left_unless_that_size_is_unusable() {
    use crate::preferences::WindowGeometry;
    let mut app = editor();
    app.settings.ui_scale = 1.5;
    let size = iced::Size::new(800.0, 600.0);
    app.window_size = size;
    drop(app.update(Message::WindowState(size, false)));
    let normal = WindowGeometry {
        width: 1200.0,
        height: 900.0,
        maximized: false,
    };
    assert_eq!(app.session().window, Some(normal));

    // Maximizing keeps the size to return to; an answer about a size the
    // window has since left changes nothing.
    let maximized = iced::Size::new(1700.0, 1000.0);
    app.window_size = maximized;
    drop(app.update(Message::WindowState(maximized, true)));
    drop(app.update(Message::WindowState(size, false)));
    assert_eq!(
        app.session().window,
        Some(WindowGeometry {
            maximized: true,
            ..normal
        })
    );

    assert_eq!(
        opening_window(Some(WindowGeometry {
            maximized: true,
            ..normal
        })),
        (iced::Size::new(1200.0, 900.0), true)
    );
    assert_eq!(opening_window(None), (DEFAULT_WINDOW_SIZE, false));

    // A size from a larger display shrinks to fit the one the window opened
    // on, which reports its size in the window's units.
    let mut fitted = editor();
    fitted.core.set_main_window_id(Some(window::Id::unique()));
    fitted.settings.ui_scale = 2.0;
    fitted.window_normal_size = iced::Size::new(3000.0, 1000.0);
    drop(fitted.update(Message::MonitorSize(Some(iced::Size::new(960.0, 540.0)))));
    let fit = fitted.window_normal_size;
    assert!((fit.width - 1728.0).abs() < 0.01 && (fit.height - 972.0).abs() < 0.01);
    drop(fitted.update(Message::MonitorSize(Some(iced::Size::new(960.0, 540.0)))));
    assert_eq!(fitted.window_normal_size, fit);
    assert_eq!(
        opening_window(Some(WindowGeometry {
            width: 10.0,
            height: f32::MAX,
            maximized: false
        })),
        (
            iced::Size::new(
                MINIMUM_WINDOW_SIZE.width,
                crate::preferences::WindowGeometry::LARGEST
            ),
            false
        )
    );
    assert_eq!(
        opening_window(Some(WindowGeometry {
            width: f32::NAN,
            height: 600.0,
            maximized: true
        })),
        (DEFAULT_WINDOW_SIZE, false)
    );
}

/// Runs `task` and every follow-up message it produces while applying all widget
/// focus operations in order against the active tab's rendered file rows and
/// `controls`, returning the final focused file row and/or named control.
fn run_tasks_tracking_focus(
    app: &mut Editor,
    task: Task<Message>,
    controls: &[widget::Id],
) -> (Option<RepoPath>, Option<widget::Id>) {
    use cosmic::iced::futures::StreamExt;
    let mut focused_row: Option<RepoPath> = None;
    let mut focused_control: Option<widget::Id> = None;
    let mut pending = vec![task];
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            while let Some(task) = pending.pop() {
                if let Some(mut stream) = iced::runtime::task::into_stream(task) {
                    while let Some(action) = stream.next().await {
                        match action {
                            iced::runtime::Action::Output(cosmic::Action::App(message)) => {
                                pending.push(app.update(message));
                            }
                            iced::runtime::Action::Widget(operation) => {
                                let Some(tab) = app.current() else {
                                    continue;
                                };
                                let Some(key) = tab.navigation.active_worktree() else {
                                    continue;
                                };
                                let rows: Vec<RepoPath> = tab
                                    .sidebar
                                    .source_control
                                    .as_ref()
                                    .map(|source| {
                                        let flat_query = tab.navigation.files_query().trim();
                                        let candidates = match &source.file_search {
                                            sidebar::FileSearch::Ready { query, files, .. }
                                                if !flat_query.is_empty()
                                                    && query
                                                        .trim()
                                                        .eq_ignore_ascii_case(flat_query) =>
                                            {
                                                files.as_slice()
                                            }
                                            _ => source.files.as_slice(),
                                        };
                                        candidates
                                            .iter()
                                            .filter(|row| {
                                                sidebar::file_row_page_for(
                                                    &tab.navigation,
                                                    source,
                                                    &row.path,
                                                )
                                                .is_some()
                                            })
                                            .map(|row| row.path.clone())
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let single =
                                    iced::Task::batch([iced::runtime::task::widget(operation)]);
                                let (row, control) =
                                    sidebar::test_support::focused_file_row_or_control(
                                        single, key, &rows, controls,
                                    );
                                if row.is_some() || control.is_some() {
                                    focused_row = row;
                                    focused_control = control;
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });
    (focused_row, focused_control)
}

fn submit_file_dialog_tracking_focus(
    app: &mut Editor,
    name: Option<&str>,
    controls: &[widget::Id],
) -> (Option<RepoPath>, Option<widget::Id>) {
    if let Some(name) = name {
        drop(app.update(Message::FileNameChanged(name.into())));
    }
    let task = app.update(Message::SubmitFileOperation);
    run_tasks_tracking_focus(app, task, controls)
}

#[test]
fn cancelling_file_dialogs_returns_focus_to_the_originating_sidebar_row_or_header_control() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(id),
        sidebar::new_entry_control_id(&key, false),
        sidebar::new_entry_control_id(&key, true),
        sidebar::files_filter_focus_id(&key),
    ];

    // Cancel Rename (F2 on a.txt) -> returns focus to a.txt row.
    file_command(&mut app, id, "a.txt", FileCommand::Rename);
    let cancel = app.update(Message::CancelFileOperation);
    let (row, control) = run_tasks_tracking_focus(&mut app, cancel, &controls);
    assert_eq!(row, Some(RepoPath::parse("a.txt").unwrap()));
    assert_eq!(control, None);

    // Cancel Delete on sub folder -> returns focus to sub row.
    file_command(&mut app, id, "sub", FileCommand::Delete);
    let cancel = app.update(Message::CancelFileOperation);
    let (row, control) = run_tasks_tracking_focus(&mut app, cancel, &controls);
    assert_eq!(row, Some(RepoPath::parse("sub").unwrap()));
    assert_eq!(control, None);

    // Cancel folder-menu New File in sub -> returns focus to sub row.
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: Some(RepoPath::parse("sub").unwrap()),
        directory: false,
    })));
    let cancel = app.update(Message::CancelFileOperation);
    let (row, control) = run_tasks_tracking_focus(&mut app, cancel, &controls);
    assert_eq!(row, Some(RepoPath::parse("sub").unwrap()));
    assert_eq!(control, None);

    // Cancel header New Folder -> returns focus to header New Folder button.
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: None,
        directory: true,
    })));
    let cancel = app.update(Message::CancelFileOperation);
    let (row, control) = run_tasks_tracking_focus(&mut app, cancel, &controls);
    assert_eq!(row, None);
    assert_eq!(control, Some(sidebar::new_entry_control_id(&key, true)));
}

#[test]
fn renaming_open_file_and_duplicating_focus_the_new_sidebar_row_without_stealing_into_editor() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(id),
        sidebar::new_entry_control_id(&key, false),
        sidebar::new_entry_control_id(&key, true),
    ];

    // Renaming the currently open file must focus renamed.txt in the sidebar
    // and must not let FileLoaded steal focus into the editor buffer.
    file_command(&mut app, id, "a.txt", FileCommand::Rename);
    let (row, control) =
        submit_file_dialog_tracking_focus(&mut app, Some("renamed.txt"), &controls);
    assert_eq!(row, Some(RepoPath::parse("renamed.txt").unwrap()));
    assert_eq!(
        control, None,
        "FileLoaded after rename must not steal focus back into the editor"
    );
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
    assert!(app.tab(id).unwrap().suppress_editor_focus.is_none());
    assert_eq!(
        app.tab(id).unwrap().runtime.selected_path(),
        Some(Path::new("renamed.txt"))
    );

    // Duplicating focuses the newly created copy row.
    file_command(&mut app, id, "renamed.txt", FileCommand::CopyFile);
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, Some("copy.txt"), &controls);
    assert_eq!(row, Some(RepoPath::parse("copy.txt").unwrap()));
    assert_eq!(control, None);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
}

#[test]
fn deleting_entries_focuses_surviving_neighbor_parent_or_header_and_respects_close_prompt() {
    let (_directory, root) = plain_folder();
    std::fs::write(root.join("sub/c.txt"), "c\n").unwrap();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let task = app.update(Message::Sidebar(SidebarAction::ToggleDirectory {
        key: key.clone(),
        path: RepoPath::parse("sub").unwrap(),
    }));
    run_tasks(&mut app, task);
    let controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(id),
        sidebar::new_entry_control_id(&key, false),
        sidebar::new_entry_control_id(&key, true),
        widget::Id::new("ceditor.close.save"),
        widget::Id::new("ceditor.close.cancel"),
    ];

    // Delete first sibling in sub (sub/b.txt) -> focuses next sibling sub/c.txt.
    file_command(&mut app, id, "sub/b.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, Some(RepoPath::parse("sub/c.txt").unwrap()));
    assert_eq!(control, None);

    // Delete sole remaining child in sub (sub/c.txt) -> focuses parent folder sub.
    file_command(&mut app, id, "sub/c.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, Some(RepoPath::parse("sub").unwrap()));
    assert_eq!(control, None);

    // Delete folder sub -> focuses remaining sibling a.txt.
    file_command(&mut app, id, "sub", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, Some(RepoPath::parse("a.txt").unwrap()));
    assert_eq!(control, None);

    // Delete sole root file a.txt -> falls back to header New file button.
    file_command(&mut app, id, "a.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, None);
    assert_eq!(control, Some(sidebar::new_entry_control_id(&key, false)));

    // Deleting a dirty open file opens the close prompt and must NOT steal
    // focus away from ceditor.close.save to the sidebar.
    std::fs::write(root.join("dirty.txt"), "saved\n").unwrap();
    let refresh = app.refresh(id);
    run_tasks(&mut app, refresh);
    let open = app.request_file(id, PathBuf::from("dirty.txt"));
    run_tasks(&mut app, open);
    paste(&mut app, id, "unsaved ");
    file_command(&mut app, id, "dirty.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(app.closing, Some(id));
    assert_eq!(row, None);
    assert_eq!(control, Some(widget::Id::new("ceditor.close.save")));
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
}

#[test]
fn new_folder_and_new_file_focus_created_entry_across_nested_plain_and_git_folders() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(id),
        sidebar::new_entry_control_id(&key, false),
        sidebar::new_entry_control_id(&key, true),
    ];

    // Nested New Folder in a plain folder waits for DirectoryListed and focuses it.
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: None,
        directory: true,
    })));
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, Some("alpha/beta"), &controls);
    assert_eq!(row, Some(RepoPath::parse("alpha/beta").unwrap()));
    assert_eq!(control, None);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    // Nested New File focuses the new file row without letting FileLoaded steal
    // focus into the editor buffer.
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: Some(RepoPath::parse("alpha/beta").unwrap()),
        directory: false,
    })));
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, Some("note.md"), &controls);
    assert_eq!(row, Some(RepoPath::parse("alpha/beta/note.md").unwrap()));
    assert_eq!(control, None);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
    assert!(app.tab(id).unwrap().suppress_editor_focus.is_none());

    // Empty New Folder in a Git repo isn't listed by `git ls-files`; once the
    // refreshed Snapshot lands, pending focus settles cleanly to the opener.
    let git_dir = git_fixture();
    let git_id = open_real_git(&mut app, git_dir.path(), Some("tracked.txt"));
    let git_key = app
        .tab(git_id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let git_controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(git_id),
        sidebar::new_entry_control_id(&git_key, false),
        sidebar::new_entry_control_id(&git_key, true),
    ];
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: git_key.clone(),
        parent: None,
        directory: true,
    })));
    let (row, control) =
        submit_file_dialog_tracking_focus(&mut app, Some("empty-dir"), &git_controls);
    assert_eq!(row, None);
    assert_eq!(
        control,
        Some(sidebar::new_entry_control_id(&git_key, true)),
        "an unlisted empty folder in Git falls back to the opener control"
    );
    assert!(app.tab(git_id).unwrap().pending_sidebar_focus.is_none());
}

#[test]
fn pending_sidebar_focus_is_dropped_when_sidebar_hides_or_context_moves() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();

    // Collapsed sidebar before cancel/settle emits no focus operation.
    file_command(&mut app, id, "a.txt", FileCommand::Rename);
    app.sidebar_open = false;
    let cancel = app.update(Message::CancelFileOperation);
    let (row, control) = run_tasks_tracking_focus(
        &mut app,
        cancel,
        &[sidebar::new_entry_control_id(&key, false)],
    );
    assert_eq!((row, control), (None, None));

    // ToggleSidebar off clears pending focus.
    app.sidebar_open = true;
    let pending = file_operations::PendingSidebarFocus::for_appear(
        key.clone(),
        RepoPath::parse("a.txt").unwrap(),
        None,
        file_operations::FileDialogOpener::Row(RepoPath::parse("a.txt").unwrap()),
        &app.tab(id).unwrap().navigation,
        false,
        true,
        false,
    );
    app.tab_mut(id).unwrap().pending_sidebar_focus = Some(pending);
    drop(app.update(Message::ToggleSidebar));
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    // Switching sidebar panel away from Files clears pending focus.
    app.sidebar_open = true;
    let pending = file_operations::PendingSidebarFocus::for_appear(
        key.clone(),
        RepoPath::parse("a.txt").unwrap(),
        None,
        file_operations::FileDialogOpener::Row(RepoPath::parse("a.txt").unwrap()),
        &app.tab(id).unwrap().navigation,
        true,
        true,
        false,
    );
    app.tab_mut(id).unwrap().pending_sidebar_focus = Some(pending);
    drop(
        app.update(Message::Sidebar(SidebarAction::SetWorktreePanel {
            panel: WorktreePanel::Changes,
        })),
    );
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    // Typing in the Files filter, opening Find, or opening a modal clears pending focus.
    let arm = |app: &mut Editor| {
        let pending = file_operations::PendingSidebarFocus::for_appear(
            key.clone(),
            RepoPath::parse("a.txt").unwrap(),
            None,
            file_operations::FileDialogOpener::Row(RepoPath::parse("a.txt").unwrap()),
            &app.tab(id).unwrap().navigation,
            true,
            true,
            false,
        );
        app.tab_mut(id).unwrap().pending_sidebar_focus = Some(pending);
    };
    arm(&mut app);
    drop(
        app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
            key: key.clone(),
            query: "a".into(),
        })),
    );
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    arm(&mut app);
    drop(app.update(Message::FindInFile));
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    arm(&mut app);
    drop(app.update(Message::Settings));
    assert!(app.settings_open);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
}

#[test]
fn enter_on_renamed_or_new_open_file_moves_focus_to_editor_and_active_clean_delete_focuses_neighbor()
 {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();
    let controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(id),
        sidebar::new_entry_control_id(&key, false),
        sidebar::files_filter_focus_id(&key),
    ];

    // Rename open file -> focus lands on sidebar row b.txt (not editor).
    file_command(&mut app, id, "a.txt", FileCommand::Rename);
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, Some("b.txt"), &controls);
    assert_eq!(row, Some(RepoPath::parse("b.txt").unwrap()));
    assert_eq!(control, None);

    // Pressing Enter (SidebarAction::OpenFile) on that already-open row moves
    // keyboard focus into the editor buffer rather than being a dead key.
    let open = app.update(Message::Sidebar(SidebarAction::OpenFile {
        key: key.clone(),
        path: RepoPath::parse("b.txt").unwrap(),
    }));
    let (row, control) = run_tasks_tracking_focus(&mut app, open, &controls);
    assert_eq!(row, None);
    assert_eq!(
        control,
        Some(cagents_ui_kit::repository_widget::editor_focus_id(id))
    );

    // Deleting the active clean open file (b.txt) returns focus to the
    // surviving sibling (sub) cleanly without stale double-load misfire.
    file_command(&mut app, id, "b.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, Some(RepoPath::parse("sub").unwrap()));
    assert_eq!(control, None);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
}

#[test]
fn filtered_delete_returns_focus_to_filter_and_dirty_new_file_opens_beside_with_sidebar_focus() {
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, Some("a.txt"));
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();

    // Open filter for "a.txt" and cancel header New Folder -> returns focus to
    // the originating header button rather than the filter input.
    drop(
        app.update(Message::Sidebar(SidebarAction::ToggleFilesFilter {
            key: key.clone(),
        })),
    );
    let search = app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: "a.txt".into(),
    }));
    run_tasks(&mut app, search);
    let controls = [
        cagents_ui_kit::repository_widget::editor_focus_id(id),
        sidebar::new_entry_control_id(&key, false),
        sidebar::new_entry_control_id(&key, true),
        sidebar::files_filter_focus_id(&key),
    ];
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: None,
        directory: true,
    })));
    let cancel = app.update(Message::CancelFileOperation);
    let (row, control) = run_tasks_tracking_focus(&mut app, cancel, &controls);
    assert_eq!(row, None);
    assert_eq!(control, Some(sidebar::new_entry_control_id(&key, true)));

    // Delete the sole matching file under filter "a.txt" -> returns focus to
    // the active filter input rather than the header button.
    file_command(&mut app, id, "a.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, None);
    assert_eq!(control, Some(sidebar::files_filter_focus_id(&key)));

    // Filtered plain folder with a COLLAPSED ancestor (`sub` is not expanded):
    // search finds `sub/b.txt`. Renaming inside `sub` must settle on `sub/b2.txt`
    // without waiting for an unlisted collapsed `sub` directory; renaming out of
    // the filter falls back to the filter input (not deleted `sub/b2.txt`);
    // deleting under the filter also settles cleanly on the filter input.
    assert!(
        !app.tab(id)
            .unwrap()
            .navigation
            .directory_is_expanded(&RepoPath::parse("sub").unwrap())
    );
    let search = app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: "b".into(),
    }));
    run_tasks(&mut app, search);
    file_command(&mut app, id, "sub/b.txt", FileCommand::Rename);
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, Some("b2.txt"), &controls);
    assert_eq!(row, Some(RepoPath::parse("sub/b2.txt").unwrap()));
    assert_eq!(control, None);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    let search = app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: "b2".into(),
    }));
    run_tasks(&mut app, search);
    file_command(&mut app, id, "sub/b2.txt", FileCommand::Rename);
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, Some("zzz.txt"), &controls);
    assert_eq!(row, None);
    assert_eq!(control, Some(sidebar::files_filter_focus_id(&key)));
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    let search = app.update(Message::Sidebar(SidebarAction::FilesQueryChanged {
        key: key.clone(),
        query: "zzz".into(),
    }));
    run_tasks(&mut app, search);
    file_command(&mut app, id, "sub/zzz.txt", FileCommand::Delete);
    app.file_dialog.as_mut().unwrap().permanent = true;
    let (row, control) = submit_file_dialog_tracking_focus(&mut app, None, &controls);
    assert_eq!(row, None);
    assert_eq!(control, Some(sidebar::files_filter_focus_id(&key)));
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());

    // Recreate sub/b.txt for the dirty-tab check below.
    std::fs::write(root.join("sub/b.txt"), "restored").unwrap();

    // Clear filter, make the active tab dirty with autosave off, then create a
    // New File -> opens beside in a new tab and focuses its sidebar row.
    drop(
        app.update(Message::Sidebar(SidebarAction::ToggleFilesFilter {
            key: key.clone(),
        })),
    );
    let open = app.request_file(id, PathBuf::from("sub/b.txt"));
    run_tasks(&mut app, open);
    app.tab_mut(id).unwrap().runtime.set_auto_save(false);
    paste(&mut app, id, "dirty ");
    assert!(app.tab(id).unwrap().runtime.blocks_navigation());
    drop(app.update(Message::Sidebar(SidebarAction::NewEntry {
        key: key.clone(),
        parent: None,
        directory: false,
    })));
    let (row, _control) = submit_file_dialog_tracking_focus(&mut app, Some("beside.txt"), &[]);
    assert_ne!(
        app.active,
        Some(id),
        "new file opens in a new tab beside dirty tab"
    );
    let new_id = app.active.unwrap();
    assert_eq!(row, Some(RepoPath::parse("beside.txt").unwrap()));
    assert!(app.tab(new_id).unwrap().pending_sidebar_focus.is_none());
    assert!(app.tab(new_id).unwrap().suppress_editor_focus.is_none());
}

#[test]
fn out_of_order_nested_directory_listed_preserves_deep_entry_and_waits_for_all_parents() {
    use cagents_ui_kit::repository_widget::{AsyncIdentity, RepositoryFile};
    let (_directory, root) = plain_folder();
    let mut app = editor();
    let id = open_real_folder(&mut app, &root, None);
    let key = app
        .tab(id)
        .unwrap()
        .navigation
        .active_worktree()
        .unwrap()
        .clone();

    // Expand alpha and alpha/beta, arm Appear("alpha/beta/note.md").
    for dir in ["alpha", "alpha/beta"] {
        app.tab_mut(id)
            .unwrap()
            .navigation
            .apply(&SidebarAction::ToggleDirectory {
                key: key.clone(),
                path: RepoPath::parse(dir).unwrap(),
            });
    }
    let pending = file_operations::PendingSidebarFocus::for_appear(
        key.clone(),
        RepoPath::parse("alpha/beta/note.md").unwrap(),
        None,
        file_operations::FileDialogOpener::HeaderNewEntry { directory: false },
        &app.tab(id).unwrap().navigation,
        false,
        false,
        false,
    );
    app.tab_mut(id).unwrap().pending_sidebar_focus = Some(pending);
    let worktree = app.tab(id).unwrap().runtime.descriptor.worktree.clone();
    let mut generation = 0u64;
    for candidate in 0..=16 {
        let probe = AsyncIdentity {
            card: id,
            worktree: worktree.clone(),
            path: PathBuf::from("."),
            generation: candidate,
        };
        if app.tab(id).unwrap().runtime.accepts_file_list(&probe) {
            generation = candidate;
            break;
        }
    }
    let dir_identity = |dir: &str| AsyncIdentity {
        card: id,
        worktree: worktree.clone(),
        path: PathBuf::from(dir),
        generation,
    };

    // Deep child listing arrives BEFORE parent listing -> must NOT settle early.
    let deep = app.update(Message::Repository(RepositoryAction::DirectoryListed {
        identity: dir_identity("alpha/beta"),
        result: Ok(vec![RepositoryFile {
            path: PathBuf::from("alpha/beta/note.md"),
            ..RepositoryFile::default()
        }]),
    }));
    let (row, control) = run_tasks_tracking_focus(&mut app, deep, &[]);
    assert_eq!((row, control), (None, None));
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_some());

    // Parent listing arrives SECOND -> must preserve alpha/beta/note.md and
    // settle focus directly onto alpha/beta/note.md.
    let parent = app.update(Message::Repository(RepositoryAction::DirectoryListed {
        identity: dir_identity("alpha"),
        result: Ok(vec![
            RepositoryFile {
                path: PathBuf::from("alpha/aaa.txt"),
                ..RepositoryFile::default()
            },
            RepositoryFile {
                path: PathBuf::from("alpha/beta"),
                directory: true,
                ..RepositoryFile::default()
            },
        ]),
    }));
    let (row, control) = run_tasks_tracking_focus(&mut app, parent, &[]);
    assert_eq!(row, Some(RepoPath::parse("alpha/beta/note.md").unwrap()));
    assert_eq!(control, None);
    assert!(app.tab(id).unwrap().pending_sidebar_focus.is_none());
}
