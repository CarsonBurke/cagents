use super::*;
use std::{
    process::{Command, Output},
    sync::Mutex,
};

type Interceptor = Box<dyn FnMut(&CommandSpec) + Send>;

use crate::repository::test_fixture::isolated_fixture_case;

#[derive(Default)]
struct NativeExecutor {
    interceptor: Mutex<Option<Interceptor>>,
    fetch_failure: Mutex<Option<Result<ProcessOutput, ProcessFailure>>>,
}

impl ProcessExecutor for NativeExecutor {
    fn execute(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        if let Some(interceptor) = &mut *self.interceptor.lock().unwrap() {
            interceptor(command);
        }
        if command.arguments.iter().any(|argument| argument == "fetch")
            && let Some(failure) = self.fetch_failure.lock().unwrap().take()
        {
            return failure;
        }
        let inherited_count = command
            .environment
            .get(OsStr::new("GIT_CONFIG_COUNT"))
            .cloned()
            .unwrap_or_else(|| "0".into());
        let mut isolated = command.clone();
        for (name, _) in std::env::vars_os() {
            if name.as_encoded_bytes().starts_with(b"GIT_") {
                isolated = isolated.env_remove(name);
            }
        }
        // The controlled map is applied after removals by CommandSpec. Keep
        // the synthetic fetch endpoint/count and original retained FD scopes.
        let command = isolated
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_COUNT", inherited_count)
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.test");
        SystemProcessExecutor.execute(&command, cancellation)
    }
}

fn run_git(directory: &Path, args: &[&str]) -> Output {
    let mut command = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            command.env_remove(name);
        }
    }
    let output = command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "init.templateDir=",
            "-c",
            "commit.gpgsign=false",
            // Its background run would prune a worktree a test is adding.
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
        ])
        .arg("-C")
        .arg(directory)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_COUNT", "0")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.test")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.test")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_text(directory: &Path, args: &[&str]) -> String {
    String::from_utf8(run_git(directory, args).stdout)
        .unwrap()
        .trim_end_matches('\n')
        .to_owned()
}

struct Fixture {
    temporary: tempfile::TempDir,
    root: PathBuf,
    bare: PathBuf,
    original: Oid,
    executor: Arc<NativeExecutor>,
    service: RepositoryService<NativeExecutor>,
}

impl Fixture {
    fn new(tracked: bool) -> Self {
        let temporary = crate::test_fixture::tempdir().unwrap();
        let root = temporary.path().join("checkout");
        let bare = temporary.path().join("remote.git");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&bare).unwrap();
        run_git(&root, &["init", "--initial-branch=feature"]);
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        run_git(&bare, &["init", "--bare", "--initial-branch=feature"]);
        fs::write(root.join("file"), "old\n").unwrap();
        fs::write(root.join("other"), "unchanged\n").unwrap();
        fs::write(root.join(".gitignore"), "secret\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-qm", "old"]);
        run_git(
            &root,
            &[
                "remote",
                "add",
                "origin",
                "https://fixture.invalid/owner/repo.git",
            ],
        );
        run_git(
            &root,
            &[
                "config",
                &format!("url.file://{}/.insteadOf", bare.display()),
                "https://fixture.invalid/owner/repo.git",
            ],
        );
        run_git(&root, &["push", "origin", "feature"]);
        if tracked {
            run_git(
                &root,
                &["branch", "--set-upstream-to=origin/feature", "feature"],
            );
        }
        let original = Oid::parse_object(git_text(&root, &["rev-parse", "HEAD"])).unwrap();
        let executor = Arc::new(NativeExecutor::default());
        let service = RepositoryService::new("git", executor.clone());
        Self {
            temporary,
            root,
            bare,
            original,
            executor,
            service,
        }
    }

    fn request(&self, expected_head: Oid) -> ExistingPrCheckoutRequest {
        ExistingPrCheckoutRequest {
            repository: self.root.clone(),
            worktree: self.root.clone(),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            head_repository: GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
            head_branch: ValidatedBranchName::parse("feature").unwrap(),
            head_branch_deleted: false,
            expected_head,
            remote: "origin".into(),
            tracking: PrCheckoutTracking::RemoteBranch,
        }
    }

    fn advance(&self, configure: impl FnOnce(&Path)) -> Oid {
        let producer = self.temporary.path().join("producer");
        run_git(
            self.temporary.path(),
            &[
                "clone",
                self.bare.to_str().unwrap(),
                producer.to_str().unwrap(),
            ],
        );
        configure(&producer);
        run_git(&producer, &["add", "--all"]);
        run_git(&producer, &["commit", "-qm", "advance"]);
        run_git(&producer, &["push"]);
        Oid::parse_object(git_text(&producer, &["rev-parse", "HEAD"])).unwrap()
    }

    fn intercept(&self, action: impl FnMut(&CommandSpec) + Send + 'static) {
        *self.executor.interceptor.lock().unwrap() = Some(Box::new(action));
    }

    fn prepare(&self, request: &ExistingPrCheckoutRequest) -> ExistingPrCheckoutPlan {
        self.service
            .prepare_existing_pr_checkout(request, &CancellationToken::default())
            .unwrap()
    }

    fn apply(
        &self,
        plan: &ExistingPrCheckoutPlan,
    ) -> Result<VerifiedPrCheckout, PrCheckoutFailure> {
        self.service
            .reconcile_existing_pr_checkout(plan, &CancellationToken::default())
    }
}

fn is_effect(command: &CommandSpec) -> bool {
    command
        .environment
        .get(OsStr::new("CAGENTS_PR_MODE"))
        .is_some_and(|mode| mode == "effect")
}

/// Wrap only the synthetic operation's hook, preserving its actual native
/// phase argument and stdin before invoking the production script unchanged.
fn observe_transaction_phases(fixture: &Fixture) {
    let mut wrapped = false;
    fixture.intercept(move |command| {
        if !wrapped
            && command
                .environment
                .contains_key(OsStr::new("CAGENTS_PR_MODE"))
        {
            wrapped = true;
            let private = Path::new(&command.environment[OsStr::new("CAGENTS_PR_PRIVATE")]);
            let hook = private.join("reference-transaction");
            fs::rename(&hook, private.join("observed-transaction")).unwrap();
            fs::write(
                &hook,
                r#"#!/bin/sh
set -eu
evidence="$CAGENTS_PR_WORKTREE/.git/observed-$CAGENTS_PR_MODE-$1"
/bin/cat > "$evidence"
printf '%s:%s\n' "$CAGENTS_PR_MODE" "$1" >> "$CAGENTS_PR_WORKTREE/.git/observed-phases"
exec /bin/sh "$CAGENTS_PR_PRIVATE/observed-transaction" "$@" < "$evidence"
"#,
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        }
    });
}

#[test]
fn native_transaction_phases_preserve_current_and_fast_forward_checkouts() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(native_transaction_phases_preserve_current_and_fast_forward_checkouts)
    )) {
        return;
    }
    for advance in [false, true] {
        let fixture = Fixture::new(true);
        let expected = if advance {
            fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap())
        } else {
            fixture.original.clone()
        };
        if !advance {
            fs::write(fixture.root.join("other"), "local draft\n").unwrap();
        }
        let plan = fixture.prepare(&fixture.request(expected.clone()));
        observe_transaction_phases(&fixture);
        let verified = fixture.apply(&plan).unwrap();
        assert_eq!(verified.head(), &expected);
        let phases = fs::read_to_string(fixture.root.join(".git/observed-phases")).unwrap();
        eprintln!("actual native transaction phases (advance={advance}): {phases}");
        assert!(phases.lines().any(|phase| phase == "probe:prepared"));
        // Earlier Git versions emit no preparing notification. When native
        // Git emits it, retain proof that symbolic HEAD was still unresolved.
        if phases.lines().any(|phase| phase == "probe:preparing") {
            let preparing =
                fs::read_to_string(fixture.root.join(".git/observed-probe-preparing")).unwrap();
            let prepared =
                fs::read_to_string(fixture.root.join(".git/observed-probe-prepared")).unwrap();
            assert!(preparing.lines().any(|line| line.ends_with(" HEAD")));
            assert!(
                prepared
                    .lines()
                    .any(|line| line.ends_with(" refs/heads/feature"))
            );
            assert!(
                phases.find("probe:preparing").unwrap() < phases.find("probe:prepared").unwrap()
            );
        }
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            expected.as_str()
        );
        assert_eq!(
            fs::read(fixture.root.join("file")).unwrap(),
            if advance {
                b"new\n".as_slice()
            } else {
                b"old\n".as_slice()
            }
        );
        if !advance {
            assert_eq!(
                fs::read(fixture.root.join("other")).unwrap(),
                b"local draft\n"
            );
        }
    }
}

#[test]
fn preparing_notifications_preserve_policy_refusal_without_prepared_proof() {
    let temporary = crate::test_fixture::tempdir().unwrap();
    let hook = temporary.path().join("transaction");
    fs::write(&hook, include_bytes!("transaction.sh")).unwrap();
    let policy = temporary.path().join("policy");
    fs::write(&policy, "#!/bin/sh\n[ \"$1\" = preparing ] || exit 2\n/bin/cat > \"$CAGENTS_PR_PRIVATE/policy-input\"\nexit 7\n").unwrap();
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o700)).unwrap();
    let input = format!("{} {} HEAD\n", "0".repeat(40), "1".repeat(40));
    for (mode, success) in [("probe", true), ("effect", false)] {
        let mut child = Command::new("/bin/sh")
            .arg(&hook)
            .arg("preparing")
            .env("CAGENTS_PR_PRIVATE", temporary.path())
            .env("CAGENTS_PR_MODE", mode)
            .env("CAGENTS_PR_PREVIOUS_HOOK", &policy)
            .env("CAGENTS_PR_PREVIOUS_CONFIG", "")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.success(), success);
        assert!(!temporary.path().join("probe").exists());
        assert!(!temporary.path().join("effect-prepared").exists());
        assert_eq!(
            temporary.path().join("policy-input").exists(),
            mode == "effect"
        );
        assert_eq!(
            temporary.path().join("policy-failed").exists(),
            mode == "effect"
        );
        if mode == "effect" {
            assert_eq!(
                fs::read(temporary.path().join("policy-input")).unwrap(),
                input.as_bytes()
            );
            assert_eq!(
                fs::read(temporary.path().join("policy-failed")).unwrap(),
                b"preparing\n"
            );
        }
    }
    let unknown = Command::new("/bin/sh")
        .arg(&hook)
        .arg("unknown-phase")
        .output()
        .unwrap();
    assert!(
        !unknown.status.success(),
        "unknown phases must remain fail-closed"
    );
}

#[test]
fn native_prepared_config_guard_still_refuses_after_policy_edits() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(native_prepared_config_guard_still_refuses_after_policy_edits)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let expected = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let policy = fixture.root.join(".git/hooks/reference-transaction");
    fs::write(&policy, "#!/bin/sh\n/bin/cat >/dev/null\nif [ \"${CAGENTS_PR_MODE:-}\" = effect ] && [ \"$1\" = prepared ]; then printf '\\n[fixture]\\n concurrent = retained\\n' >> \"$CAGENTS_PR_WORKTREE/.git/config\"; fi\n").unwrap();
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o700)).unwrap();
    let plan = fixture.prepare(&fixture.request(expected));
    observe_transaction_phases(&fixture);
    let failure = fixture.apply(&plan).unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    let phases = fs::read_to_string(fixture.root.join(".git/observed-phases")).unwrap();
    assert!(phases.lines().any(|phase| phase == "effect:prepared"));
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "fixture.concurrent"]),
        "retained"
    );
}

#[test]
fn missing_tracking_is_confirmed_atomically_and_bare_push_updates_pr() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(missing_tracking_is_confirmed_atomically_and_bare_push_updates_pr)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    run_git(&fixture.root, &["config", "example.unrelated", "preserved"]);
    let path = fixture.root.join(".git/config");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let before = fs::read(&path).unwrap();
    let request = fixture.request(fixture.original.clone());
    let plan = fixture.prepare(&request);
    assert_eq!(plan.disposition(), PrCheckoutDisposition::RepairTracking);
    assert_eq!(
        fs::read(&path).unwrap(),
        before,
        "preparation must not repair tracking"
    );
    let verified = fixture.apply(&plan).unwrap();
    assert_eq!(verified.path(), fixture.root);
    assert_eq!(verified.head(), &fixture.original);
    assert_eq!(verified.upstream(), Some("refs/remotes/origin/feature"));
    assert_eq!(
        git_text(&fixture.root, &["config", "example.unrelated"]),
        "preserved"
    );
    let after = fs::metadata(&path).unwrap();
    assert_eq!(
        (after.uid(), after.gid(), after.mode() & 0o7777),
        (metadata.uid(), metadata.gid(), metadata.mode() & 0o7777)
    );
    fs::write(fixture.root.join("file"), "fix\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "fix review"]);
    run_git(&fixture.root, &["push"]);
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        git_text(&fixture.bare, &["rev-parse", "refs/heads/feature"])
    );
}

#[test]
fn advanced_pr_fast_forwards_existing_worktree_and_preserves_unrelated_ignored_tree() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            advanced_pr_fast_forwards_existing_worktree_and_preserves_unrelated_ignored_tree
        )
    )) {
        return;
    }
    for tracked in [false, true] {
        let fixture = Fixture::new(tracked);
        fs::create_dir(fixture.root.join("secret")).unwrap();
        fs::write(fixture.root.join("secret/kept"), "ignored local data\n").unwrap();
        let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
        let request = fixture.request(new.clone());
        let plan = fixture.prepare(&request);
        assert_eq!(
            plan.disposition(),
            if tracked {
                PrCheckoutDisposition::FastForward
            } else {
                PrCheckoutDisposition::FastForwardAndRepair
            }
        );
        let verified = fixture.apply(&plan).unwrap();
        assert_eq!(verified.head(), &new);
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            new.as_str()
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "origin/feature"]),
            new.as_str()
        );
        assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"new\n");
        assert_eq!(
            fs::read(fixture.root.join("secret/kept")).unwrap(),
            b"ignored local data\n"
        );
        assert!(git_text(&fixture.root, &["status", "--porcelain"]).is_empty());
    }
}

#[test]
fn repeated_current_checkout_is_verified_without_fetch_or_losing_local_edits() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(repeated_current_checkout_is_verified_without_fetch_or_losing_local_edits)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    fs::write(fixture.root.join("other"), "local edit\n").unwrap();
    let plan = fixture.prepare(&fixture.request(fixture.original.clone()));
    assert_eq!(plan.disposition(), PrCheckoutDisposition::AlreadyCurrent);
    fixture.intercept(|command| {
        assert!(!command.arguments.iter().any(|argument| argument == "fetch"))
    });
    fixture.apply(&plan).unwrap();
    assert_eq!(
        fs::read(fixture.root.join("other")).unwrap(),
        b"local edit\n"
    );
}

/// Reads use the monitor built into Git when the person turned it on, and the
/// transaction never does, but both must list the same configuration.
#[test]
fn a_running_file_monitor_does_not_refuse_the_checkout() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(a_running_file_monitor_does_not_refuse_the_checkout)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let global = fixture.temporary.path().join("gitconfig");
    fs::write(&global, "[core]\n\tfsmonitor = true\n").unwrap();
    // SAFETY: this process runs only this test, which has started no thread
    // that reads the environment.
    unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &global) };
    let monitor = fixture.root.join(".git/fsmonitor--daemon.ipc");
    let monitor = std::os::unix::net::UnixListener::bind(&monitor).unwrap();
    // It answers every question as Git's own does when it can't tell what
    // changed: a token, then `/` for everything, in one packet.
    std::thread::spawn(move || {
        let changed = "builtin:fixture:0\0/\0";
        let answer = format!("{:04x}{changed}0000", changed.len() + 4);
        for mut asked in monitor.incoming().flatten() {
            let mut question = Vec::new();
            let mut part = [0; 256];
            while !question.ends_with(b"0000") {
                match std::io::Read::read(&mut asked, &mut part) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => question.extend_from_slice(&part[..read]),
                }
            }
            let _ = std::io::Write::write_all(&mut asked, answer.as_bytes());
        }
    });
    let plan = fixture.prepare(&fixture.request(fixture.original.clone()));
    fixture.apply(&plan).unwrap();
}

#[test]
fn readonly_pr_branch_updates_exact_head_without_configuring_upstream() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(readonly_pr_branch_updates_exact_head_without_configuring_upstream)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    run_git(&fixture.root, &["branch", "-m", "pr/7"]);
    let new = fixture.advance(|root| fs::write(root.join("file"), "readonly new\n").unwrap());
    let mut request = fixture.request(new.clone());
    request.branch = ValidatedBranchName::parse("pr/7").unwrap();
    request.tracking = PrCheckoutTracking::ReadOnly;
    let verified = fixture.apply(&fixture.prepare(&request)).unwrap();
    assert_eq!(verified.head(), &new);
    assert_eq!(verified.upstream(), None);
    assert!(
        git_text(
            &fixture.root,
            &["for-each-ref", "--format=%(upstream)", "refs/heads/pr/7"]
        )
        .is_empty()
    );
}

#[test]
fn alias_branch_requires_explicit_upstream_push_mode_and_never_rewrites_policy() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(alias_branch_requires_explicit_upstream_push_mode_and_never_rewrites_policy)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    run_git(&fixture.root, &["branch", "-m", "alias"]);
    let mut request = fixture.request(fixture.original.clone());
    request.branch = ValidatedBranchName::parse("alias").unwrap();
    let before = fs::read(fixture.root.join(".git/config")).unwrap();
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout(&request, &CancellationToken::default())
            .unwrap_err()
            .detail
            .contains("push mode")
    );
    assert_eq!(fs::read(fixture.root.join(".git/config")).unwrap(), before);
    run_git(&fixture.root, &["config", "push.default", "upstream"]);
    fixture.apply(&fixture.prepare(&request)).unwrap();
    fs::write(fixture.root.join("file"), "alias fix\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "alias fix"]);
    run_git(&fixture.root, &["push"]);
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        git_text(&fixture.bare, &["rev-parse", "feature"])
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "push.default"]),
        "upstream"
    );
}

#[test]
fn partial_conflicting_and_push_override_configuration_refuses_without_mutation() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(partial_conflicting_and_push_override_configuration_refuses_without_mutation)
    )) {
        return;
    }
    for (key, value) in [
        ("branch.feature.remote", "origin"),
        ("branch.feature.merge", "refs/heads/feature"),
        ("branch.feature.pushRemote", "another"),
        ("remote.pushDefault", "another"),
        ("remote.origin.push", "refs/heads/other:refs/heads/other"),
        ("push.default", "matching"),
    ] {
        let fixture = Fixture::new(false);
        run_git(&fixture.root, &["config", key, value]);
        let before = fs::read(fixture.root.join(".git/config")).unwrap();
        assert!(
            fixture
                .service
                .prepare_existing_pr_checkout(
                    &fixture.request(fixture.original.clone()),
                    &CancellationToken::default()
                )
                .is_err(),
            "{key}"
        );
        assert_eq!(fs::read(fixture.root.join(".git/config")).unwrap(), before);
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
    }
}

#[test]
fn dirty_or_locally_ahead_checkout_refuses_and_preserves_every_edit() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(dirty_or_locally_ahead_checkout_refuses_and_preserves_every_edit)
    )) {
        return;
    }
    for staged in [false, true] {
        let fixture = Fixture::new(true);
        let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
        fs::write(fixture.root.join("other"), "local\n").unwrap();
        if staged {
            run_git(&fixture.root, &["add", "other"]);
        }
        assert!(
            fixture
                .service
                .prepare_existing_pr_checkout(&fixture.request(new), &CancellationToken::default())
                .unwrap_err()
                .detail
                .contains("local changes")
        );
        assert_eq!(fs::read(fixture.root.join("other")).unwrap(), b"local\n");
    }
    let fixture = Fixture::new(true);
    fs::write(fixture.root.join("file"), "local commit\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout(
                &fixture.request(fixture.original.clone()),
                &CancellationToken::default()
            )
            .unwrap_err()
            .detail
            .contains("ahead or has diverged")
    );
    assert_eq!(git_text(&fixture.root, &["rev-parse", "HEAD"]), local);
}

#[test]
fn hidden_submodule_edits_refuse_checkout_advance_without_changing_display_preferences() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            hidden_submodule_edits_refuse_checkout_advance_without_changing_display_preferences
        )
    )) {
        return;
    }
    for untracked in [false, true] {
        let fixture = Fixture::new(true);
        let source = fixture.temporary.path().join("submodule-source");
        fs::create_dir(&source).unwrap();
        run_git(&source, &["init", "--initial-branch=main"]);
        fs::write(source.join("tracked"), "original child\n").unwrap();
        run_git(&source, &["add", "tracked"]);
        run_git(&source, &["commit", "-qm", "child"]);
        run_git(
            &fixture.root,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                source.to_str().unwrap(),
                "module",
            ],
        );
        run_git(&fixture.root, &["commit", "-qam", "add child"]);
        run_git(&fixture.root, &["push", "origin", "feature"]);
        run_git(&fixture.root, &["config", "submodule.module.ignore", "all"]);
        let child = fixture.root.join("module");
        run_git(&child, &["config", "status.showUntrackedFiles", "no"]);
        let cancellation = CancellationToken::default();
        assert!(
            !fixture
                .service
                .status_for_removal(&fixture.root, &cancellation)
                .unwrap()
                .dirty
                .is_dirty(),
            "a genuinely clean submodule must not block safety admission"
        );
        let original = git_text(&fixture.root, &["rev-parse", "HEAD"]);
        let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
        let local = child.join(if untracked { "private-note" } else { "tracked" });
        fs::write(&local, "preserve local child data\n").unwrap();
        assert!(
            !fixture
                .service
                .status(&fixture.root, &cancellation)
                .unwrap()
                .dirty
                .is_dirty(),
            "ordinary status must retain the user's ignore preference"
        );
        let complete = fixture
            .service
            .status_for_removal(&fixture.root, &cancellation)
            .unwrap();
        assert_eq!(complete.dirty.submodule, 1);
        assert!(complete.dirty.is_dirty());
        assert!(
            fixture
                .service
                .prepare_existing_pr_checkout(&fixture.request(new), &cancellation)
                .unwrap_err()
                .detail
                .contains("local changes")
        );
        assert_eq!(fs::read(&local).unwrap(), b"preserve local child data\n");
        assert_eq!(
            git_text(&child, &["config", "--get", "status.showUntrackedFiles"]),
            "no"
        );
        assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
        assert_eq!(git_text(&fixture.root, &["rev-parse", "HEAD"]), original);
        assert_eq!(
            git_text(
                &fixture.root,
                &["config", "--get", "submodule.module.ignore"]
            ),
            "all"
        );
    }
}

#[test]
fn a_submodule_the_pr_replaces_with_a_file_keeps_its_repository() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(a_submodule_the_pr_replaces_with_a_file_keeps_its_repository)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    // A repository added in place keeps its history in its own folder.
    let child = fixture.root.join("module");
    fs::create_dir(&child).unwrap();
    run_git(&child, &["init", "--initial-branch=main"]);
    fs::write(child.join("tracked"), "child\n").unwrap();
    run_git(&child, &["add", "tracked"]);
    run_git(&child, &["commit", "-qm", "child"]);
    fs::write(
        fixture.root.join(".gitmodules"),
        "[submodule \"module\"]\n\tpath = module\n\turl = ./module\n",
    )
    .unwrap();
    run_git(&fixture.root, &["add", ".gitmodules", "module"]);
    run_git(&fixture.root, &["commit", "-qm", "add child"]);
    run_git(&fixture.root, &["push", "origin", "feature"]);
    let original = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    let new = fixture.advance(|root| {
        run_git(root, &["rm", "-q", "module"]);
        fs::write(root.join("module"), "a file\n").unwrap();
    });
    let request = fixture.request(new.clone());

    let failure = fixture.apply(&fixture.prepare(&request)).unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused, "{failure:?}");
    assert!(
        failure.detail.contains("replaces the submodule module"),
        "{failure:?}"
    );
    assert_eq!(git_text(&fixture.root, &["rev-parse", "HEAD"]), original);
    assert!(child.join(".git").is_dir());

    let moved = fixture.temporary.path().join("moved");
    fs::rename(&child, &moved).unwrap();
    fs::create_dir(&child).unwrap();
    let verified = fixture.apply(&fixture.prepare(&request)).unwrap();
    assert_eq!(verified.head(), &new);
    assert_eq!(fs::read(&child).unwrap(), b"a file\n");
    assert!(moved.join(".git").is_dir());
}

// Both the root and intermediate repository deliberately hide child changes.
// Only an explicit status in the selected populated leaf can observe them.
fn hidden_nested_checkout(fixture: &Fixture, linked: bool) -> (PathBuf, PathBuf) {
    let leaf_source = fixture.temporary.path().join("leaf-source");
    let child_source = fixture.temporary.path().join("child-source");
    for source in [&leaf_source, &child_source] {
        fs::create_dir(source).unwrap();
        run_git(source, &["init", "--initial-branch=main"]);
        fs::write(source.join("tracked"), "original child\n").unwrap();
        run_git(source, &["add", "tracked"]);
        run_git(source, &["commit", "-qm", "child"]);
    }
    run_git(
        &child_source,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            leaf_source.to_str().unwrap(),
            "nested",
        ],
    );
    run_git(&child_source, &["commit", "-qam", "nested child"]);
    run_git(
        &fixture.root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            child_source.to_str().unwrap(),
            "module",
        ],
    );
    run_git(&fixture.root, &["commit", "-qam", "add child"]);
    run_git(&fixture.root, &["push", "origin", "feature"]);
    run_git(&fixture.root, &["config", "submodule.module.ignore", "all"]);
    let worktree = if linked {
        let worktree = fixture.temporary.path().join("linked-checkout");
        run_git(&fixture.root, &["switch", "-c", "parking"]);
        run_git(
            &fixture.root,
            &["worktree", "add", worktree.to_str().unwrap(), "feature"],
        );
        worktree
    } else {
        fixture.root.clone()
    };
    run_git(
        &worktree,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    let child = worktree.join("module");
    let leaf = child.join("nested");
    run_git(&child, &["config", "submodule.nested.ignore", "all"]);
    run_git(&leaf, &["config", "status.showUntrackedFiles", "no"]);
    run_git(&leaf, &["config", "status.showStash", "true"]);
    fs::write(leaf.join("tracked"), "saved child work\n").unwrap();
    run_git(&leaf, &["stash", "push", "-qm", "saved for later"]);
    (worktree, leaf)
}

struct RestoredDirectoryPermissions {
    path: PathBuf,
    permissions: fs::Permissions,
}

impl RestoredDirectoryPermissions {
    fn capture(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            permissions: fs::metadata(path).unwrap().permissions(),
        }
    }

    fn restore(&self) {
        fs::set_permissions(&self.path, self.permissions.clone()).unwrap();
    }
}

impl Drop for RestoredDirectoryPermissions {
    fn drop(&mut self) {
        // Also restore during an assertion panic so TempDir can remove the
        // fixture, including when the native executor's interceptor panics.
        let _ = fs::set_permissions(&self.path, self.permissions.clone());
    }
}

fn deny_populated_directory_access(path: &Path) {
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(
        fs::read_dir(path)
            .expect_err(
                "permission fixture must actually deny directory reads; run as an ordinary UID"
            )
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        fs::read(path.join("tracked")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied,
        "privileged access must not count as exercising the unreadable-child regression"
    );
}

#[test]
fn recursive_submodule_census_refuses_unreadable_populated_children_at_preparation_and_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::recursive_submodule_census_refuses_unreadable_populated_children_at_preparation_and_effect"
    )) {
        return;
    }
    for nested in [false, true] {
        for late in [false, true] {
            let fixture = Fixture::new(true);
            let (worktree, leaf) = hidden_nested_checkout(&fixture, false);
            let child = worktree.join("module");
            let selected = if nested { &leaf } else { &child };
            fs::write(worktree.join("secret"), "preserve ignored root bytes\n").unwrap();
            let permissions = RestoredDirectoryPermissions::capture(selected);
            let heads: Vec<_> = [&worktree, &child, &leaf]
                .into_iter()
                .map(|path| git_text(path, &["rev-parse", "HEAD"]))
                .collect();
            let configurations: Vec<_> = [&worktree, &child, &leaf]
                .into_iter()
                .map(|path| {
                    let git_dir = git_text(path, &["rev-parse", "--absolute-git-dir"]);
                    let config = Path::new(&git_dir).join("config");
                    let bytes = fs::read(&config).unwrap();
                    (config, bytes)
                })
                .collect();
            let stash = git_text(&leaf, &["rev-parse", "refs/stash"]);
            let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
            let request = fixture.request(new);
            // Preparation and all Rust preflight checks see a readable, clean
            // hierarchy before the late native reference-transaction command.
            let plan = fixture.prepare(&request);
            let inject = {
                let selected = selected.to_owned();
                move || {
                    fs::write(selected.join("tracked"), "preserve tracked child work\n").unwrap();
                    fs::write(
                        selected.join("private-note"),
                        "preserve untracked child work\n",
                    )
                    .unwrap();
                    deny_populated_directory_access(&selected);
                }
            };
            let failure = if late {
                let injected = Arc::new(Mutex::new(false));
                let observed = injected.clone();
                let mut inject = Some(inject);
                fixture.intercept(move |command| {
                    if is_effect(command)
                        && let Some(inject) = inject.take()
                    {
                        inject();
                        *observed.lock().unwrap() = true;
                    }
                });
                let failure = fixture.apply(&plan).unwrap_err();
                assert!(
                    *injected.lock().unwrap(),
                    "denial must be injected at the final native effect, after Rust preflight"
                );
                failure
            } else {
                inject();
                fixture
                    .service
                    .prepare_existing_pr_checkout(&request, &CancellationToken::default())
                    .unwrap_err()
            };
            assert_eq!(failure.kind, PrCheckoutFailureKind::Refused, "{failure:?}");
            assert!(
                failure.detail.contains("Git could not inspect submodule")
                    && failure.detail.contains("worktree was kept")
                    && failure.detail.contains("permissions"),
                "refusal must explain the child access failure and recovery: {failure:?}"
            );
            permissions.restore();
            assert_eq!(fs::read(worktree.join("file")).unwrap(), b"old\n");
            assert_eq!(fs::read(worktree.join("other")).unwrap(), b"unchanged\n");
            assert_eq!(
                fs::read(worktree.join("secret")).unwrap(),
                b"preserve ignored root bytes\n"
            );
            for path in [&child, &leaf] {
                let expected: &[u8] = if path == selected {
                    b"preserve tracked child work\n"
                } else {
                    b"original child\n"
                };
                assert_eq!(fs::read(path.join("tracked")).unwrap(), expected);
            }
            assert_eq!(
                fs::read(selected.join("private-note")).unwrap(),
                b"preserve untracked child work\n"
            );
            for (path, head) in [&worktree, &child, &leaf].into_iter().zip(heads) {
                assert_eq!(git_text(path, &["rev-parse", "HEAD"]), head);
            }
            for (path, bytes) in configurations {
                assert_eq!(fs::read(path).unwrap(), bytes);
            }
            assert_eq!(git_text(&leaf, &["rev-parse", "refs/stash"]), stash);
        }
    }
}

#[test]
fn recursive_submodule_census_admits_deinitialized_clean_children() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::recursive_submodule_census_admits_deinitialized_clean_children"
    )) {
        return;
    }
    for nested in [false, true] {
        let fixture = Fixture::new(true);
        let (worktree, leaf) = hidden_nested_checkout(&fixture, false);
        let child = worktree.join("module");
        let selected = if nested { &leaf } else { &child };
        let git_dirs: Vec<_> = [&worktree, &child, &leaf]
            .into_iter()
            .map(|path| PathBuf::from(git_text(path, &["rev-parse", "--absolute-git-dir"])))
            .collect();
        let child_heads: Vec<_> = [&child, &leaf]
            .into_iter()
            .map(|path| git_text(path, &["rev-parse", "HEAD"]))
            .collect();
        let stash = git_text(&leaf, &["rev-parse", "refs/stash"]);
        let (parent, name) = if nested {
            (&child, "nested")
        } else {
            (&worktree, "module")
        };
        run_git(parent, &["submodule", "deinit", "--force", "--", name]);
        assert!(fs::read_dir(selected).unwrap().next().is_none());
        assert!(!selected.join(".git").exists());
        assert!(
            git_text(
                &worktree,
                &["status", "--porcelain=v1", "--ignore-submodules=none"]
            )
            .is_empty(),
            "the deinitialized control must be genuinely Git-clean"
        );
        let configurations: Vec<_> = git_dirs
            .iter()
            .map(|path| fs::read(path.join("config")).unwrap())
            .collect();
        let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
        let plan = fixture.prepare(&fixture.request(new.clone()));
        assert_eq!(fixture.apply(&plan).unwrap().head(), &new);
        assert_eq!(fs::read(worktree.join("file")).unwrap(), b"PR\n");
        // Direct deinit removes the nested core.worktree directory. Give
        // these ref-only reads an existing worktree without editing config.
        for (git_dir, head) in git_dirs.iter().skip(1).zip(child_heads) {
            assert_eq!(
                git_text(
                    &worktree,
                    &[
                        "--git-dir",
                        git_dir.to_str().unwrap(),
                        "--work-tree",
                        worktree.to_str().unwrap(),
                        "rev-parse",
                        "HEAD"
                    ]
                ),
                head
            );
        }
        assert_eq!(
            git_text(
                &worktree,
                &[
                    "--git-dir",
                    git_dirs[2].to_str().unwrap(),
                    "--work-tree",
                    worktree.to_str().unwrap(),
                    "rev-parse",
                    "refs/stash"
                ]
            ),
            stash
        );
        for (git_dir, bytes) in git_dirs.iter().zip(configurations) {
            assert_eq!(fs::read(git_dir.join("config")).unwrap(), bytes);
        }
        assert!(
            fs::read_dir(selected).unwrap().next().is_none(),
            "advancing the root must not initialize a deliberately deinitialized child"
        );
    }
}

#[test]
fn recursive_submodule_census_refuses_hidden_work_at_preparation_and_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::recursive_submodule_census_refuses_hidden_work_at_preparation_and_effect"
    )) {
        return;
    }
    for linked in [false, true] {
        for untracked in [false, true] {
            for late in [false, true] {
                let fixture = Fixture::new(true);
                let (worktree, leaf) = hidden_nested_checkout(&fixture, linked);
                let original = git_text(&worktree, &["rev-parse", "HEAD"]);
                let child_head = git_text(&leaf, &["rev-parse", "HEAD"]);
                let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
                let mut request = fixture.request(new);
                request.worktree = worktree.clone();
                // A clean selected child, including its saved stash, must admit.
                let plan = fixture.prepare(&request);
                let local = leaf.join(if untracked { "private-note" } else { "tracked" });
                if late {
                    let local = local.clone();
                    let mut injected = false;
                    fixture.intercept(move |command| {
                        if is_effect(command) && !injected {
                            fs::write(&local, "preserve nested work\n").unwrap();
                            injected = true;
                        }
                    });
                    let failure = fixture.apply(&plan).unwrap_err();
                    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused, "{failure:?}");
                } else {
                    fs::write(&local, "preserve nested work\n").unwrap();
                    assert!(
                        fixture
                            .service
                            .prepare_existing_pr_checkout(&request, &CancellationToken::default())
                            .unwrap_err()
                            .detail
                            .contains("local changes")
                    );
                }
                assert_eq!(fs::read(&local).unwrap(), b"preserve nested work\n");
                assert_eq!(fs::read(worktree.join("file")).unwrap(), b"old\n");
                assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
                assert_eq!(git_text(&worktree, &["rev-parse", "HEAD"]), original);
                assert_eq!(git_text(&leaf, &["rev-parse", "HEAD"]), child_head);
                assert_eq!(
                    git_text(&leaf, &["config", "--get", "status.showUntrackedFiles"]),
                    "no"
                );
                assert_eq!(
                    git_text(
                        &worktree.join("module"),
                        &["config", "--get", "submodule.nested.ignore"]
                    ),
                    "all"
                );
                assert_eq!(
                    git_text(&worktree, &["config", "--get", "submodule.module.ignore"]),
                    "all"
                );
            }
        }
    }
}

#[test]
fn recursive_checkout_census_preserves_clean_stashed_children_and_quoted_git_path() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::recursive_checkout_census_preserves_clean_stashed_children_and_quoted_git_path"
    )) {
        return;
    }
    for linked in [false, true] {
        let mut fixture = Fixture::new(true);
        let (worktree, leaf) = hidden_nested_checkout(&fixture, linked);
        let child_head = git_text(&leaf, &["rev-parse", "HEAD"]);
        let stash = git_text(&leaf, &["rev-parse", "refs/stash"]);
        let executable = fixture.temporary.path().join("configured git ; literal");
        fs::write(
            &executable,
            "#!/bin/sh\nprintf '%s\\n' \"$PWD\" >> \"${0%/*}/git-calls\"\nexec git \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.service = RepositoryService::new(executable, fixture.executor.clone());
        let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
        let mut request = fixture.request(new.clone());
        request.worktree = worktree.clone();
        let plan = fixture.prepare(&request);
        assert_eq!(fixture.apply(&plan).unwrap().head(), &new);
        assert_eq!(fs::read(worktree.join("file")).unwrap(), b"PR\n");
        assert_eq!(fs::read(leaf.join("tracked")).unwrap(), b"original child\n");
        assert_eq!(git_text(&leaf, &["rev-parse", "HEAD"]), child_head);
        assert_eq!(git_text(&leaf, &["rev-parse", "refs/stash"]), stash);
        assert_eq!(
            git_text(&leaf, &["config", "--get", "status.showStash"]),
            "true"
        );
        assert_eq!(
            git_text(&leaf, &["config", "--get", "status.showUntrackedFiles"]),
            "no"
        );
        assert_eq!(
            git_text(
                &worktree.join("module"),
                &["config", "--get", "submodule.nested.ignore"]
            ),
            "all"
        );
        assert!(
            fs::read_to_string(fixture.temporary.path().join("git-calls"))
                .unwrap()
                .lines()
                .any(|line| Path::new(line) == leaf),
            "the configured executable must run inside the nested child"
        );
    }
}

#[test]
fn recursive_census_refuses_redirected_child_worktrees_before_preparation_and_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::recursive_census_refuses_redirected_child_worktrees_before_preparation_and_effect"
    )) {
        return;
    }
    for ancestor in [false, true] {
        for late in [false, true] {
            let fixture = Fixture::new(true);
            let (worktree, leaf) = hidden_nested_checkout(&fixture, false);
            let original = git_text(&worktree, &["rev-parse", "HEAD"]);
            let child_head = git_text(&leaf, &["rev-parse", "HEAD"]);
            let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
            let request = fixture.request(new);
            let plan = fixture.prepare(&request);
            let alternate = if ancestor {
                leaf.parent().unwrap().to_owned()
            } else {
                let path = fixture.temporary.path().join("clean-alternate-child");
                fs::create_dir(&path).unwrap();
                fs::write(path.join("tracked"), "original child\n").unwrap();
                path
            };
            let inject = {
                let leaf = leaf.clone();
                let alternate = alternate.clone();
                move || {
                    fs::write(leaf.join("private-note"), "preserve selected child\n").unwrap();
                    run_git(
                        &leaf,
                        &["config", "core.worktree", alternate.to_str().unwrap()],
                    );
                }
            };
            if late {
                let mut inject = Some(inject);
                fixture.intercept(move |command| {
                    if is_effect(command)
                        && let Some(inject) = inject.take()
                    {
                        inject();
                    }
                });
                assert_eq!(
                    fixture.apply(&plan).unwrap_err().kind,
                    PrCheckoutFailureKind::Refused
                );
            } else {
                inject();
                assert_eq!(
                    fixture
                        .service
                        .prepare_existing_pr_checkout(&request, &CancellationToken::default())
                        .unwrap_err()
                        .kind,
                    PrCheckoutFailureKind::Refused
                );
            }
            assert_eq!(
                fs::read(leaf.join("private-note")).unwrap(),
                b"preserve selected child\n"
            );
            assert_eq!(fs::read(worktree.join("file")).unwrap(), b"old\n");
            assert_eq!(git_text(&worktree, &["rev-parse", "HEAD"]), original);
            assert_eq!(git_text(&leaf, &["rev-parse", "HEAD"]), child_head);
            assert_eq!(
                git_text(&leaf, &["config", "--get", "core.worktree"]),
                alternate.to_str().unwrap()
            );
        }
    }
}

#[test]
fn same_oid_branch_switch_at_effect_is_refused_under_native_ref_locks() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(same_oid_branch_switch_at_effect_is_refused_under_native_ref_locks)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    run_git(&fixture.root, &["branch", "other-branch"]);
    let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let plan = fixture.prepare(&fixture.request(new));
    let root = fixture.root.clone();
    let mut injected = false;
    fixture.intercept(move |command| {
        if is_effect(command) && !injected {
            injected = true;
            run_git(&root, &["symbolic-ref", "HEAD", "refs/heads/other-branch"]);
        }
    });
    let failure = fixture.apply(&plan).unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert_eq!(
        git_text(&fixture.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/other-branch"
    );
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "feature"]),
        fixture.original.as_str()
    );
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
}

#[test]
fn concurrent_config_edit_and_dirty_write_at_effect_are_preserved() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(concurrent_config_edit_and_dirty_write_at_effect_are_preserved)
    )) {
        return;
    }
    for config in [false, true] {
        let fixture = Fixture::new(true);
        let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
        let plan = fixture.prepare(&fixture.request(new));
        let root = fixture.root.clone();
        let mut injected = false;
        fixture.intercept(move |command| {
            if is_effect(command) && !injected {
                injected = true;
                if config {
                    run_git(&root, &["config", "example.concurrent", "retained"]);
                } else {
                    fs::write(root.join("file"), "concurrent user edit\n").unwrap();
                }
            }
        });
        let failure = fixture.apply(&plan).unwrap_err();
        assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        if config {
            assert_eq!(
                git_text(&fixture.root, &["config", "example.concurrent"]),
                "retained"
            );
        } else {
            assert_eq!(
                fs::read(fixture.root.join("file")).unwrap(),
                b"concurrent user edit\n"
            );
        }
    }
}

#[test]
fn ignored_collision_created_after_census_is_preserved_at_checkout_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(ignored_collision_created_after_census_is_preserved_at_checkout_effect)
    )) {
        return;
    }
    let mut fixture = Fixture::new(true);
    let new = fixture.advance(|root| {
        fs::write(root.join("secret"), "PR secret\n").unwrap();
        run_git(root, &["add", "--force", "secret"]);
    });
    let wrapper = fixture.temporary.path().join("late-collision-git");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
if [ "${CAGENTS_PR_MODE:-}" = effect ]; then
    for argument do
        if [ "$argument" = read-tree ] || [ "$argument" = checkout ]; then
            # This runs after the additions/xargs census, immediately before
            # the actual native checkout command. It models an ordinary build
            # or editor creating ignored data without taking Git's locks.
            printf 'late ignored local data\n' > "$CAGENTS_PR_WORKTREE_FD/secret"
            printf injected > "$0.entered"
            break
        fi
    done
fi
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    fixture.service = RepositoryService::new(&wrapper, fixture.executor.clone());
    let plan = fixture.prepare(&fixture.request(new));
    let before_index = fs::read(fixture.root.join(".git/index")).unwrap();
    let before_config = fs::read(fixture.root.join(".git/config")).unwrap();
    let result = fixture.apply(&plan);
    assert_eq!(
        fs::read(wrapper.with_extension("entered")).unwrap(),
        b"injected"
    );
    assert_eq!(
        fs::read(fixture.root.join("secret")).unwrap(),
        b"late ignored local data\n",
        "a clean census must not authorize overwriting data created before checkout"
    );
    assert!(
        result.is_err(),
        "the late collision must withhold verified success"
    );
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        fs::read(fixture.root.join(".git/index")).unwrap(),
        before_index
    );
    assert_eq!(
        fs::read(fixture.root.join(".git/config")).unwrap(),
        before_config
    );
}

#[test]
fn native_preserving_checkout_keeps_original_head_and_index_policy() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(native_preserving_checkout_keeps_original_head_and_index_policy)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "native new\n").unwrap());
    let policy = fixture.root.join(".git/index policy");
    fs::create_dir(&policy).unwrap();
    run_git(
        &fixture.root,
        &["config", "core.hooksPath", policy.to_str().unwrap()],
    );
    let hook = policy.join("post-index-change");
    fs::write(&hook, "#!/bin/sh\nset -eu\n[ \"${CAGENTS_PR_MODE:-}\" = effect ] || exit 0\nprintf '%s:%s:%s\\n' \"$1\" \"$2\" \"$(git config core.hooksPath)\" >> \"$CAGENTS_PR_GITDIR_FD/index-policy-events\"\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let checkout_hook = policy.join("post-checkout");
    fs::write(
        &checkout_hook,
        "#!/bin/sh\nprintf unexpected > \"$CAGENTS_PR_GITDIR_FD/post-checkout-ran\"\n",
    )
    .unwrap();
    fs::set_permissions(&checkout_hook, fs::Permissions::from_mode(0o700)).unwrap();
    let original_orig_head = fs::read(fixture.root.join(".git/ORIG_HEAD")).ok();
    let old_reflog = git_text(&fixture.root, &["reflog", "show", "--format=%H", "HEAD"]);
    let verified = fixture
        .apply(&fixture.prepare(&fixture.request(new.clone())))
        .unwrap();
    assert_eq!(verified.head(), &new);
    assert_eq!(
        git_text(&fixture.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(
        git_text(&fixture.root, &["write-tree"]),
        git_text(&fixture.root, &["rev-parse", &format!("{new}^{{tree}}")])
    );
    assert_eq!(
        fs::read(fixture.root.join(".git/ORIG_HEAD")).ok(),
        original_orig_head
    );
    assert!(!fixture.root.join(".git/SQUASH_MSG").exists());
    assert!(!fixture.root.join(".git/post-checkout-ran").exists());
    let events = fs::read_to_string(fixture.root.join(".git/index-policy-events")).unwrap();
    assert_eq!(
        events.lines().count(),
        1,
        "one native index publication: {events}"
    );
    assert!(
        events.trim_end().ends_with(policy.to_str().unwrap()),
        "original hooksPath remains active: {events}"
    );
    let reflog = git_text(&fixture.root, &["reflog", "show", "--format=%H", "HEAD"]);
    assert_eq!(reflog.lines().count(), old_reflog.lines().count() + 1);
    assert_eq!(reflog.lines().next(), Some(new.as_str()));
}

#[test]
fn preserving_checkout_can_advance_to_a_new_commit_with_the_same_tree() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(preserving_checkout_can_advance_to_a_new_commit_with_the_same_tree)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| {
        fs::write(root.join("file"), "intermediate\n").unwrap();
        run_git(root, &["commit", "-qam", "intermediate"]);
        fs::write(root.join("file"), "old\n").unwrap();
    });
    assert_ne!(new, fixture.original);
    assert_eq!(
        git_text(&fixture.bare, &["rev-parse", &format!("{new}^{{tree}}")]),
        git_text(
            &fixture.root,
            &["rev-parse", &format!("{}^{{tree}}", fixture.original)]
        )
    );
    let verified = fixture
        .apply(&fixture.prepare(&fixture.request(new.clone())))
        .unwrap();
    assert_eq!(verified.head(), &new);
    assert_eq!(
        git_text(&fixture.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
}

#[test]
fn unexpected_head_lock_probe_success_is_uncertain_and_never_runs_checkout() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(unexpected_head_lock_probe_success_is_uncertain_and_never_runs_checkout)
    )) {
        return;
    }
    let mut fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "native new\n").unwrap());
    let wrapper = fixture.temporary.path().join("unexpected-probe-git");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
if [ "${CAGENTS_PR_MODE:-}" = effect ]; then
    for argument do
        if [ "$argument" = --no-deref ]; then
            printf probe > "$0.entered"
            exit 0
        fi
        if [ "$argument" = checkout ]; then
            printf unexpected > "$0.checkout"
        fi
    done
fi
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    fixture.service = RepositoryService::new(&wrapper, fixture.executor.clone());
    let failure = fixture
        .apply(&fixture.prepare(&fixture.request(new)))
        .unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::PartialOrUnknown);
    assert_eq!(
        fs::read(wrapper.with_extension("entered")).unwrap(),
        b"probe"
    );
    assert!(!wrapper.with_extension("checkout").exists());
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        git_text(&fixture.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
}

#[test]
fn a_different_checkout_failure_cannot_publish_the_parent_reference() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(a_different_checkout_failure_cannot_publish_the_parent_reference)
    )) {
        return;
    }
    let mut fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "native new\n").unwrap());
    let wrapper = fixture.temporary.path().join("failed-after-checkout-git");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
set -eu
if [ "${CAGENTS_PR_MODE:-}" = effect ]; then
    for argument do
        if [ "$argument" = checkout ]; then
            code=0
            /usr/bin/git "$@" || code=$?
            printf 'different post-checkout command failure\n' >&2
            printf finished > "$0.finished"
            exit "$code"
        fi
    done
fi
exec /usr/bin/git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    fixture.service = RepositoryService::new(&wrapper, fixture.executor.clone());
    let failure = fixture
        .apply(&fixture.prepare(&fixture.request(new.clone())))
        .unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::PartialOrUnknown);
    assert_eq!(
        fs::read(wrapper.with_extension("finished")).unwrap(),
        b"finished"
    );
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        git_text(&fixture.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(
        git_text(&fixture.root, &["write-tree"]),
        git_text(&fixture.root, &["rev-parse", &format!("{new}^{{tree}}")])
    );
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"native new\n",
        "retain known partial checkout; never reset/replay"
    );
}

#[test]
fn cancellation_after_native_index_publication_retains_partial_state() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(cancellation_after_native_index_publication_retains_partial_state)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "native new\n").unwrap());
    let hooks = fixture.root.join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-index-change");
    fs::write(&hook, r#"#!/bin/sh
set -eu
[ "${CAGENTS_PR_MODE:-}" = effect ] || exit 0
printf paused > "$CAGENTS_PR_GITDIR_FD/checkout-paused"
/usr/bin/timeout 120 /bin/sh -c 'while [ ! -e "$CAGENTS_PR_GITDIR_FD/release-checkout" ]; do /bin/sleep 0.02; done'
"#).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let plan = fixture.prepare(&fixture.request(new.clone()));
    let cancel = CancellationToken::default();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            fixture
                .service
                .reconcile_existing_pr_checkout(&plan, &cancel)
        });
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        while !fixture.root.join(".git/checkout-paused").exists() {
            assert!(
                Instant::now() < deadline,
                "native index hook must be reached"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        cancel.cancel();
        fs::write(fixture.root.join(".git/release-checkout"), b"release").unwrap();
        let failure = worker.join().unwrap().unwrap_err();
        assert_eq!(failure.kind, PrCheckoutFailureKind::PartialOrUnknown);
    });
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        git_text(&fixture.root, &["symbolic-ref", "HEAD"]),
        "refs/heads/feature"
    );
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"native new\n"
    );
}

#[test]
fn ignored_collision_refuses_and_preserves_original_secret() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(ignored_collision_refuses_and_preserves_original_secret)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| {
        fs::write(root.join("secret"), "PR secret\n").unwrap();
        run_git(root, &["add", "--force", "secret"]);
    });
    fs::write(fixture.root.join("secret"), "local ignored secret\n").unwrap();
    let failure = fixture
        .apply(&fixture.prepare(&fixture.request(new)))
        .unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert!(
        failure
            .detail
            .starts_with("What is at secret here is in the way of a file the PR adds."),
        "{failure:?}"
    );
    assert_eq!(
        fs::read(fixture.root.join("secret")).unwrap(),
        b"local ignored secret\n"
    );
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
}

#[test]
fn ignored_symlink_ancestor_refuses_without_touching_its_external_target() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(ignored_symlink_ancestor_refuses_without_touching_its_external_target)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| {
        fs::create_dir(root.join("secret")).unwrap();
        fs::write(root.join("secret/incoming"), "PR data\n").unwrap();
        run_git(root, &["add", "--force", "secret/incoming"]);
    });
    let external = fixture.temporary.path().join("external");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("kept"), "external secret\n").unwrap();
    std::os::unix::fs::symlink(&external, fixture.root.join("secret")).unwrap();
    let failure = fixture
        .apply(&fixture.prepare(&fixture.request(new)))
        .unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert_eq!(
        fs::read(external.join("kept")).unwrap(),
        b"external secret\n"
    );
    assert!(!external.join("incoming").exists());
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
}

#[test]
fn a_confirmed_plan_never_carries_configuration_or_credential_urls() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(a_confirmed_plan_never_carries_configuration_or_credential_urls)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let secret = "fixture-authorization-sentinel";
    let token = "fixture-url-token-sentinel";
    run_git(&fixture.root, &["config", "http.extraHeader", secret]);
    run_git(
        &fixture.root,
        &[
            "config",
            "remote.origin.url",
            &format!("https://{token}@fixture.invalid/owner/repo.git"),
        ],
    );
    let plan = fixture.prepare(&fixture.request(fixture.original.clone()));
    // The plan is logged in application messages and, for a checkout on
    // another computer, sent to the window that confirms it.
    for shown in [format!("{plan:?}"), serde_json::to_string(&plan).unwrap()] {
        assert!(!shown.contains(secret), "{shown}");
        assert!(!shown.contains(token), "{shown}");
    }
    let evidence = RepositoryService::system("git")
        .recheck_existing_pr_checkout(
            plan.request(),
            plan.disposition(),
            &CancellationToken::new(),
        )
        .unwrap();
    let debug = format!("{evidence:?}");
    assert!(!debug.contains(secret));
    assert!(!debug.contains(token));
    // Derived Vec<u8> Debug prints decimal bytes, not the original secret.
    // Rejecting the complete byte-vector representation catches that leak.
    assert!(!debug.contains(&format!("{:?}", evidence.config)));
    assert!(debug.contains("config_bytes"));
}

#[test]
fn replacing_worktree_path_at_effect_never_updates_replacement_or_wrong_inode() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(replacing_worktree_path_at_effect_never_updates_replacement_or_wrong_inode)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "PR\n").unwrap());
    let plan = fixture.prepare(&fixture.request(new));
    let root = fixture.root.clone();
    let moved = fixture.temporary.path().join("moved-original");
    let original_path = moved.clone();
    let mut injected = false;
    fixture.intercept(move |command| {
        if is_effect(command) && !injected {
            injected = true;
            fs::rename(&root, &moved).unwrap();
            fs::create_dir(&root).unwrap();
            run_git(&root, &["init", "--initial-branch=replacement"]);
            fs::write(root.join("untouched"), "replacement data\n").unwrap();
        }
    });
    let failure = fixture.apply(&plan).unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert_eq!(
        fs::read(fixture.root.join("untouched")).unwrap(),
        b"replacement data\n"
    );
    assert_eq!(fs::read(original_path.join("file")).unwrap(), b"old\n");
    assert_eq!(
        git_text(&original_path, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert!(
        failure.detail.contains(original_path.to_str().unwrap()),
        "retained evidence must follow its actual directory"
    );
}

#[test]
fn direct_config_edit_during_staging_is_preserved_and_pair_is_not_published() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(direct_config_edit_during_staging_is_preserved_and_pair_is_not_published)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let plan = fixture.prepare(&fixture.request(fixture.original.clone()));
    let config = fixture.root.join(".git/config");
    let mut injected = false;
    fixture.intercept(move |command| {
        if !injected
            && command.arguments.iter().any(|arg| arg == "--add")
            && command
                .arguments
                .iter()
                .any(|arg| arg == "branch.feature.merge")
        {
            injected = true;
            fs::OpenOptions::new()
                .append(true)
                .open(&config)
                .unwrap()
                .write_all(b"\n# concurrent editor change\n")
                .unwrap();
        }
    });
    let failure = fixture.apply(&plan).unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    let config = fs::read_to_string(fixture.root.join(".git/config")).unwrap();
    assert!(config.contains("# concurrent editor change"));
    assert!(!config.contains("[branch \"feature\"]"));
}

#[test]
fn concurrent_private_config_snapshot_never_widens_the_named_lock_or_exposes_new_bytes() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            concurrent_private_config_snapshot_never_widens_the_named_lock_or_exposes_new_bytes
        )
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let config = fixture.root.join(".git/config");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    let plan = fixture.prepare(&fixture.request(fixture.original.clone()));
    let old = fs::read(&config).unwrap();
    let mut new = old.clone();
    new.extend_from_slice(b"\n[http]\n extraHeader = private-new-secret\n");
    let expected = new.clone();
    let lock = config.with_extension("lock");
    let changed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let checked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let changed_hook = changed.clone();
    let checked_hook = checked.clone();
    let config_hook = config.clone();
    effect::RECONCILIATION_TEST_HOOK.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move |phase| {
            if phase == "after_source_metadata" {
                fs::set_permissions(&config_hook, fs::Permissions::from_mode(0o600)).unwrap();
                fs::write(&config_hook, &new).unwrap();
                changed_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            } else if phase == "before_source_validation" {
                assert_eq!(fs::metadata(&lock).unwrap().mode() & 0o777, 0o600);
                let locked = fs::read_to_string(&lock).unwrap();
                assert!(
                    !locked.contains("private-new-secret"),
                    "new private bytes must never reach the old public lock"
                );
                checked_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }))
    });
    let result = fixture.apply(&plan);
    effect::RECONCILIATION_TEST_HOOK.with_borrow_mut(|hook| *hook = None);
    let failure = result.unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert!(changed.load(std::sync::atomic::Ordering::SeqCst));
    assert!(checked.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(fs::read(&config).unwrap(), expected);
    assert_eq!(fs::metadata(&config).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
}

#[test]
fn foreign_index_lock_is_preserved_without_publishing_tracking() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(foreign_index_lock_is_preserved_without_publishing_tracking)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let plan = fixture.prepare(&fixture.request(fixture.original.clone()));
    fs::write(
        fixture.root.join(".git/index.lock"),
        b"foreign lock evidence",
    )
    .unwrap();
    let failure = fixture.apply(&plan).unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    // A person can only get on by finding and deleting it.
    assert!(
        failure.detail.contains(".git/index.lock") && failure.detail.contains("has to be deleted"),
        "{failure:?}"
    );
    assert_eq!(
        fs::read(fixture.root.join(".git/index.lock")).unwrap(),
        b"foreign lock evidence"
    );
    assert!(
        !fs::read_to_string(fixture.root.join(".git/config"))
            .unwrap()
            .contains("[branch \"feature\"]")
    );
}

#[test]
fn original_policy_is_chained_with_its_hook_configuration_and_aborted_effects_are_honest() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            original_policy_is_chained_with_its_hook_configuration_and_aborted_effects_are_honest
        )
    )) {
        return;
    }
    for reject in ["none", "prepared", "committed"] {
        let fixture = Fixture::new(true);
        let new = fixture.advance(|root| fs::write(root.join("file"), "policy PR\n").unwrap());
        let policy = fixture.root.join(".git/policy quoted' path");
        fs::create_dir(&policy).unwrap();
        run_git(
            &fixture.root,
            &["config", "core.hooksPath", policy.to_str().unwrap()],
        );
        let hook = policy.join("reference-transaction");
        fs::write(&hook, format!("#!/bin/sh\nset -eu\ninput=$(/bin/cat)\nprintf '%s:%s\\n' \"$1\" \"$(git config core.hooksPath)\" >> \"$(git rev-parse --git-path policy-events)\"\nif [ \"$1\" = {reject} ] && printf '%s' \"$input\" | /usr/bin/grep -F ' refs/heads/feature' >/dev/null; then printf '%s\\n' 'fixture policy refusal' >&2; exit 1; fi\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let outcome = fixture.apply(&fixture.prepare(&fixture.request(new.clone())));
        let events = fs::read_to_string(fixture.root.join(".git/policy-events")).unwrap();
        assert!(
            events
                .lines()
                .all(|line| line.ends_with(policy.to_str().unwrap())),
            "original hooksPath must be restored for delegated Git: {events}"
        );
        match reject {
            "none" => {
                outcome.unwrap();
                assert_eq!(
                    git_text(&fixture.root, &["rev-parse", "HEAD"]),
                    new.as_str()
                );
            }
            "prepared" => {
                let failure = outcome.unwrap_err();
                assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
                assert!(
                    failure.detail.starts_with("fixture policy refusal."),
                    "{failure:?}"
                );
                assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
            }
            "committed" => {
                assert_eq!(
                    outcome.unwrap_err().kind,
                    PrCheckoutFailureKind::PartialOrUnknown
                );
                assert_eq!(
                    git_text(&fixture.root, &["rev-parse", "HEAD"]),
                    new.as_str()
                );
                assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"policy PR\n");
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn native_addition_guard_preserves_ignored_data_and_refuses_file_to_directory() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(native_addition_guard_preserves_ignored_data_and_refuses_file_to_directory)
    )) {
        return;
    }
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStringExt;
    let fixture = Fixture::new(true);
    #[cfg(target_os = "linux")]
    let odd = OsString::from_vec(b"odd\xff\n[] -entry".to_vec());
    // APFS rejects invalid UTF-8 filenames. Keep literal matching of
    // whitespace, glob metacharacters and non-ASCII text on macOS.
    #[cfg(target_os = "macos")]
    let odd = OsString::from("odd-雪\n[] -entry");
    let incoming = odd.clone();
    let new = fixture.advance(|root| {
        fs::create_dir(root.join("secret")).unwrap();
        fs::write(root.join("secret").join(incoming), b"PR\n").unwrap();
        run_git(root, &["add", "--force", "secret"]);
    });
    fs::create_dir(fixture.root.join("secret")).unwrap();
    fs::write(fixture.root.join("secret").join(&odd), b"user bytes\n").unwrap();
    assert_eq!(
        fixture
            .apply(&fixture.prepare(&fixture.request(new)))
            .unwrap_err()
            .kind,
        PrCheckoutFailureKind::Refused
    );
    assert_eq!(
        fs::read(fixture.root.join("secret").join(&odd)).unwrap(),
        b"user bytes\n"
    );

    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| {
        fs::remove_file(root.join("file")).unwrap();
        fs::create_dir(root.join("file")).unwrap();
        fs::write(root.join("file/child"), b"PR\n").unwrap();
    });
    let failure = fixture
        .apply(&fixture.prepare(&fixture.request(new)))
        .unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
}

#[test]
fn hooks_turned_off_leave_a_checkout_updatable() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(hooks_turned_off_leave_a_checkout_updatable)
    )) {
        return;
    }
    for hooks in ["/dev/null", ""] {
        let fixture = Fixture::new(true);
        let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
        run_git(&fixture.root, &["config", "core.hooksPath", hooks]);
        fixture
            .apply(&fixture.prepare(&fixture.request(new.clone())))
            .unwrap();
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            new.as_str(),
            "{hooks:?}"
        );
        assert_eq!(
            fs::read_to_string(fixture.root.join("file")).unwrap(),
            "new\n"
        );
        assert_eq!(
            git_text(&fixture.root, &["config", "--local", "core.hooksPath"]),
            hooks
        );
    }
}

#[test]
fn new_paths_with_newlines_and_globs_are_checked_and_installed_literally() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(new_paths_with_newlines_and_globs_are_checked_and_installed_literally)
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let path = "new []\n -entry";
    let new = fixture.advance(|root| fs::write(root.join(path), "literal\n").unwrap());
    fixture
        .apply(&fixture.prepare(&fixture.request(new)))
        .unwrap();
    assert_eq!(fs::read(fixture.root.join(path)).unwrap(), b"literal\n");
}

#[test]
fn truncated_or_over_limit_addition_census_refuses_before_checkout() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(truncated_or_over_limit_addition_census_refuses_before_checkout)
    )) {
        return;
    }
    for payload in ["printf x", "/usr/bin/head -c 16777217 /dev/zero"] {
        let mut fixture = Fixture::new(true);
        let new = fixture.advance(|root| fs::write(root.join("new-path"), "new\n").unwrap());
        let wrapper = fixture.temporary.path().join("bounded-git-wrapper");
        fs::write(&wrapper, format!("#!/bin/sh\nfor argument do if [ \"$argument\" = diff-tree ]; then {payload}; exit 0; fi; done\nexec /usr/bin/git \"$@\"\n")).unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        fixture.service = RepositoryService::new(&wrapper, fixture.executor.clone());
        let failure = fixture
            .apply(&fixture.prepare(&fixture.request(new)))
            .unwrap_err();
        assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
        assert!(!fixture.root.join("new-path").exists());
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
    }
}

#[test]
fn unsupported_native_transaction_refuses_before_any_checkout_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(unsupported_native_transaction_refuses_before_any_checkout_effect)
    )) {
        return;
    }
    let mut fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let wrapper = fixture.temporary.path().join("unsupported-git-wrapper");
    fs::write(&wrapper, "#!/bin/sh\nif [ \"${CAGENTS_PR_MODE:-}\" = probe ]; then printf '%s\\n' 'fixture: prepared reference transactions unavailable' >&2; exit 128; fi\nexec /usr/bin/git \"$@\"\n").unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    fixture.service = RepositoryService::new(&wrapper, fixture.executor.clone());
    let failure = fixture
        .apply(&fixture.prepare(&fixture.request(new)))
        .unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::Refused);
    assert!(
        failure.detail.contains("unavailable"),
        "unexpected detail: {}",
        failure.detail
    );
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"old\n");
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
}

/// Maintenance goes on in the background after the fetch that started it, and
/// would hold the lease that says whether the checkout is over.
#[test]
fn updating_a_checkout_starts_no_maintenance() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::updating_a_checkout_starts_no_maintenance"
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let plan = fixture.prepare(&fixture.request(new.clone()));
    let fetches = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&fetches);
    fixture.intercept(move |command| {
        if command.arguments.iter().any(|argument| argument == "fetch") {
            seen.lock().unwrap().push(command.arguments.clone());
        }
    });
    assert_eq!(fixture.apply(&plan).unwrap().head(), &new);
    let fetches = fetches.lock().unwrap();
    assert!(!fetches.is_empty());
    for fetch in fetches.iter() {
        assert!(
            fetch
                .iter()
                .any(|argument| argument == "--no-auto-maintenance"),
            "{fetch:?}"
        );
    }
}

#[test]
fn detached_policy_descendant_keeps_operation_running_and_protected_through_cancellation() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            detached_policy_descendant_keeps_operation_running_and_protected_through_cancellation
        )
    )) {
        return;
    }
    detached_policy_descendant_is_retained_through_settlement(true);
}

#[test]
fn retained_checkout_lease_refuses_success_without_claiming_a_known_holder() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(retained_checkout_lease_refuses_success_without_claiming_a_known_holder)
    )) {
        return;
    }
    detached_policy_descendant_is_retained_through_settlement(false);
}

fn detached_policy_descendant_is_retained_through_settlement(cancelled: bool) {
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let policy = fixture.root.join(".git/descendant-policy");
    fs::create_dir(&policy).unwrap();
    run_git(
        &fixture.root,
        &["config", "core.hooksPath", policy.to_str().unwrap()],
    );
    let hook = policy.join("reference-transaction");
    fs::write(&hook, "#!/bin/sh\nset -eu\ninput=$(/bin/cat)\nif [ \"$1\" = committed ] && printf '%s' \"$input\" | /usr/bin/grep -F ' refs/heads/feature' >/dev/null; then\n /usr/bin/python3 -c 'import os,signal,sys; os.setsid(); signal.alarm(120); os.execv(sys.argv[1],sys.argv[1:])' /bin/sh -c 'touch \"$CAGENTS_PR_PRIVATE/descendant-started\"; while [ ! -e \"$CAGENTS_PR_PRIVATE/release-descendant\" ]; do /bin/sleep 0.02; done; touch \"$CAGENTS_PR_PRIVATE/descendant-retired\"' </dev/null >/dev/null 2>&1 &\nfi\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let plan = fixture.prepare(&fixture.request(new.clone()));
    let cancel = CancellationToken::default();
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let (observed_sender, observed_receiver) = std::sync::mpsc::sync_channel(1);
        let service = &fixture.service;
        let plan = &plan;
        let worker_cancel = &cancel;
        let worker = scope.spawn(move || {
            effect::RECONCILIATION_TEST_HOOK.with_borrow_mut(|hook| {
                *hook = Some(Box::new(move |phase| {
                    if phase == "retained_lease_observed" {
                        observed_sender.send(()).unwrap();
                    }
                }));
            });
            sender
                .send(service.reconcile_existing_pr_checkout(plan, worker_cancel))
                .unwrap();
        });
        let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
        let operation = loop {
            if let Some(path) = fs::read_dir(fixture.root.join(".git"))
                .unwrap()
                .map(Result::unwrap)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("cagents-pr-checkout-")
                })
                .map(|entry| entry.path())
                .find(|path| path.join("descendant-started").exists())
            {
                break path;
            }
            assert!(Instant::now() < deadline, "owned fixture policy must start");
            thread::sleep(Duration::from_millis(5));
        };
        if cancelled {
            cancel.cancel();
        }
        let lease = fs::File::open(operation.join("lease")).unwrap();
        // SAFETY: owned independent file remains live for this probe.
        assert_ne!(
            unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        assert!(
            receiver.recv_timeout(Duration::from_millis(100)).is_err(),
            "an inherited lease must prevent success until its holder exits"
        );
        observed_receiver
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .expect("the original lease must be observed before releasing its fixture holder");
        fs::write(operation.join("release-descendant"), b"release").unwrap();
        let failure = receiver
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap()
            .unwrap_err();
        assert_eq!(failure.kind, PrCheckoutFailureKind::PartialOrUnknown);
        if !cancelled {
            assert!(
                failure
                    .detail
                    .contains("Its holder could not be identified")
            );
            assert!(failure.detail.contains("unrelated child before exec"));
            assert!(
                !failure
                    .detail
                    .contains("A policy or Git descendant outlived")
            );
        }
        assert!(operation.join("descendant-retired").exists());
        assert_eq!(
            unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        worker.join().unwrap();
    });
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        new.as_str()
    );
}

#[test]
fn policy_child_finishing_before_first_lease_probe_cannot_authorize_a_stale_receipt() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            policy_child_finishing_before_first_lease_probe_cannot_authorize_a_stale_receipt
        )
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let new = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let policy = fixture.root.join(".git/late-policy");
    fs::create_dir(&policy).unwrap();
    run_git(
        &fixture.root,
        &["config", "core.hooksPath", policy.to_str().unwrap()],
    );
    let hook = policy.join("reference-transaction");
    fs::write(&hook, r#"#!/bin/sh
set -eu
input=$(/bin/cat)
if [ "$1" = committed ] && printf '%s' "$input" | /usr/bin/grep -F ' refs/heads/feature' >/dev/null; then
 /usr/bin/python3 -c 'import os,signal,sys; os.setsid(); signal.alarm(120); os.execv(sys.argv[1],sys.argv[1:])' /bin/sh -c '
  touch "$CAGENTS_PR_PRIVATE/late-child-started"
  while [ ! -e "$CAGENTS_PR_PRIVATE/release-late-child" ]; do /bin/sleep 0.02; done
  printf "\n[branch \"feature\"]\n merge = refs/heads/changed-by-child\n" >> "$CAGENTS_PR_COMMON_FD/config"
  touch "$CAGENTS_PR_PRIVATE/late-child-retired"
 ' </dev/null >/dev/null 2>&1 &
fi
"#).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let plan = fixture.prepare(&fixture.request(new.clone()));
    let root = fixture.root.clone();
    let synchronized = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let synchronized_hook = synchronized.clone();
    effect::RECONCILIATION_TEST_HOOK.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move |phase| {
            if phase != "before_lease_observation" {
                return;
            }
            let operation = fs::read_dir(root.join(".git"))
                .unwrap()
                .map(Result::unwrap)
                .find(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("cagents-pr-checkout-")
                })
                .unwrap()
                .path();
            fs::write(operation.join("release-late-child"), b"release").unwrap();
            let deadline = Instant::now() + crate::test_timing::EVENTUALLY;
            let observer = fs::File::open(operation.join("lease")).unwrap();
            loop {
                // SAFETY: independent descriptor pins the original lease inode.
                if unsafe { libc::flock(observer.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "owned child must retire before first real observation"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert!(operation.join("late-child-retired").exists());
            synchronized_hook.store(true, std::sync::atomic::Ordering::SeqCst);
        }))
    });
    let result = fixture.apply(&plan);
    effect::RECONCILIATION_TEST_HOOK.with_borrow_mut(|hook| *hook = None);
    let failure = result.unwrap_err();
    assert_eq!(failure.kind, PrCheckoutFailureKind::PartialOrUnknown);
    assert!(synchronized.load(std::sync::atomic::Ordering::SeqCst));
    assert!(failure.detail.contains("after its last policy hook"));
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        new.as_str()
    );
    assert!(
        String::from_utf8(fs::read(fixture.root.join(".git/config")).unwrap())
            .unwrap()
            .contains("changed-by-child")
    );
}

#[test]
fn packed_nested_branches_repair_absent_tracking_and_can_fast_forward() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(packed_nested_branches_repair_absent_tracking_and_can_fast_forward)
    )) {
        return;
    }
    for advance in [false, true] {
        let fixture = Fixture::new(false);
        run_git(&fixture.root, &["branch", "-m", "nested/feature"]);
        run_git(&fixture.root, &["push", "origin", "nested/feature"]);
        run_git(
            &fixture.bare,
            &["symbolic-ref", "HEAD", "refs/heads/nested/feature"],
        );
        let expected = if advance {
            fixture.advance(|root| fs::write(root.join("file"), "nested new\n").unwrap())
        } else {
            fixture.original.clone()
        };
        run_git(&fixture.root, &["pack-refs", "--all", "--prune"]);
        assert!(!fixture.root.join(".git/refs/heads/nested").exists());
        let mut request = fixture.request(expected.clone());
        request.branch = ValidatedBranchName::parse("nested/feature").unwrap();
        request.head_branch = request.branch.clone();
        let verified = fixture.apply(&fixture.prepare(&request)).unwrap();
        assert_eq!(verified.head(), &expected);
        assert_eq!(
            verified.upstream(),
            Some("refs/remotes/origin/nested/feature")
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            expected.as_str()
        );
    }
}

/// Git lists a submodule's main checkout as the directory holding its data.
#[test]
fn a_pull_request_is_checked_out_in_a_submodules_own_folder() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(a_pull_request_is_checked_out_in_a_submodules_own_folder)
    )) {
        return;
    }
    let mut fixture = Fixture::new(true);
    fixture.root = fixture.root.canonicalize().unwrap();
    // As `git submodule add` leaves one.
    run_git(&fixture.root, &["init", "--separate-git-dir", "../data"]);
    run_git(&fixture.root, &["config", "core.worktree", "../checkout"]);
    let expected = fixture.advance(|root| fs::write(root.join("file"), "new\n").unwrap());
    let verified = fixture
        .apply(&fixture.prepare(&fixture.request(expected.clone())))
        .unwrap();
    assert_eq!(verified.path(), fixture.root);
    assert_eq!(verified.head(), &expected);
    assert_eq!(fs::read(fixture.root.join("file")).unwrap(), b"new\n");
    assert_eq!(git_text(&fixture.root, &["status", "--porcelain"]), "");
    assert_eq!(
        git_text(&fixture.root, &["config", "core.worktree"]),
        "../checkout"
    );
}

#[test]
fn missing_ref_namespace_never_follows_a_foreign_symlink_parent() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(missing_ref_namespace_never_follows_a_foreign_symlink_parent)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let external = fixture.temporary.path().join("external-ref-storage");
    fs::create_dir(&external).unwrap();
    std::os::unix::fs::symlink(&external, fixture.root.join(".git/refs/heads/foreign")).unwrap();
    let root = fs_safety::Root::open(&fixture.root.join(".git")).unwrap();
    assert!(effect::lock_at(&root, Path::new("refs/heads/foreign/nested/feature")).is_err());
    assert_eq!(fs::read_dir(&external).unwrap().count(), 0);
}

#[test]
fn explicit_preserve_local_keeps_ahead_commits_and_all_dirty_bytes_without_fetch_or_repair() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            explicit_preserve_local_keeps_ahead_commits_and_all_dirty_bytes_without_fetch_or_repair
        )
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    fs::write(fixture.root.join("file"), "local commit\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local work"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    fs::write(fixture.root.join("file"), "staged local\n").unwrap();
    run_git(&fixture.root, &["add", "file"]);
    fs::write(fixture.root.join("other"), "unstaged local\n").unwrap();
    fs::write(fixture.root.join("untracked"), "untracked local\n").unwrap();
    let index = fs::read(fixture.root.join(".git/index")).unwrap();
    let config = fs::read(fixture.root.join(".git/config")).unwrap();
    let request = fixture.request(fixture.original.clone());
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout(&request, &CancellationToken::default())
            .is_err()
    );
    let plan = fixture
        .service
        .prepare_existing_pr_checkout_preserving_local(&request, &CancellationToken::default())
        .unwrap();
    assert_eq!(
        plan.disposition(),
        PrCheckoutDisposition::OpenPreservingLocal
    );
    assert_eq!(plan.local_head().as_str(), local);
    assert_eq!(plan.request().expected_head, fixture.original);
    assert!(plan.notice().contains(&local));
    assert!(plan.notice().contains(fixture.original.as_str()));
    fixture.intercept(|command| {
        assert!(
            !command
                .arguments
                .iter()
                .any(|arg| arg == "fetch" || arg == "--add" || arg == "read-tree")
        );
        if command.arguments.iter().any(|arg| arg == "update-ref") {
            assert_eq!(
                command.environment.get(OsStr::new("CAGENTS_PR_MODE")),
                Some(&OsString::from("probe"))
            );
        }
    });
    let verified = fixture.apply(&plan).unwrap();
    assert_eq!(
        verified.disposition(),
        PrCheckoutDisposition::OpenPreservingLocal
    );
    assert_eq!(verified.head(), plan.local_head());
    assert_eq!(verified.upstream(), Some("refs/remotes/origin/feature"));
    assert_eq!(git_text(&fixture.root, &["rev-parse", "HEAD"]), local);
    assert_eq!(fs::read(fixture.root.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(fixture.root.join(".git/config")).unwrap(), config);
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"staged local\n"
    );
    assert_eq!(
        fs::read(fixture.root.join("other")).unwrap(),
        b"unstaged local\n"
    );
    assert_eq!(
        fs::read(fixture.root.join("untracked")).unwrap(),
        b"untracked local\n"
    );
}

#[test]
fn explicit_preserve_local_admits_diverged_commits_while_strict_writer_still_refuses() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            explicit_preserve_local_admits_diverged_commits_while_strict_writer_still_refuses
        )
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    fs::write(fixture.root.join("file"), "local divergent commit\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local divergence"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    let reviewed =
        fixture.advance(|root| fs::write(root.join("file"), "PR divergent commit\n").unwrap());
    run_git(&fixture.root, &["fetch", "origin"]);
    let request = fixture.request(reviewed.clone());
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout(&request, &CancellationToken::default())
            .unwrap_err()
            .detail
            .contains("diverged")
    );
    let plan = fixture
        .service
        .prepare_existing_pr_checkout_preserving_local(&request, &CancellationToken::default())
        .unwrap();
    let verified = fixture.apply(&plan).unwrap();
    assert_eq!(verified.head().as_str(), local);
    assert_ne!(verified.head(), &reviewed);
    assert_eq!(
        verified.disposition(),
        PrCheckoutDisposition::OpenPreservingLocal
    );
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"local divergent commit\n"
    );
}

#[test]
fn preserve_local_never_repairs_missing_tracking_or_accepts_changed_confirmation() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(preserve_local_never_repairs_missing_tracking_or_accepts_changed_confirmation)
    )) {
        return;
    }
    let missing = Fixture::new(false);
    let request = missing.request(missing.original.clone());
    let config = fs::read(missing.root.join(".git/config")).unwrap();
    assert!(
        missing
            .service
            .prepare_existing_pr_checkout_preserving_local(&request, &CancellationToken::default())
            .unwrap_err()
            .detail
            .contains("no PR upstream")
    );
    assert_eq!(fs::read(missing.root.join(".git/config")).unwrap(), config);
    let fixture = Fixture::new(true);
    let plan = fixture
        .service
        .prepare_existing_pr_checkout_preserving_local(
            &fixture.request(fixture.original.clone()),
            &CancellationToken::default(),
        )
        .unwrap();
    run_git(
        &fixture.root,
        &["config", "branch.feature.merge", "refs/heads/different"],
    );
    assert_eq!(
        fixture.apply(&plan).unwrap_err().kind,
        PrCheckoutFailureKind::Refused
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "branch.feature.merge"]),
        "refs/heads/different"
    );
}

#[derive(Clone)]
struct PrivateFetchLogSink(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for PrivateFetchLogSink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn private_fetch_failure_never_logs_or_displays_credentials_in_argv_or_stderr() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(private_fetch_failure_never_logs_or_displays_credentials_in_argv_or_stderr)
    )) {
        return;
    }
    const CHILD: &str = "CAGENTS_PRIVATE_FETCH_LOG_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap()).args(["--exact", "repository::pr_checkout::tests::private_fetch_failure_never_logs_or_displays_credentials_in_argv_or_stderr", "--nocapture"]).env(CHILD, "1").output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for timeout in [false, true] {
        let fixture = Fixture::new(false);
        let token = "synthetic-private-transport-token";
        run_git(
            &fixture.root,
            &[
                "config",
                "remote.origin.url",
                &format!("https://{token}@fixture.invalid/owner/repo.git"),
            ],
        );
        let request = fixture.request(fixture.original.clone());
        let plan = fixture.prepare(&request);
        let stderr =
            format!("fatal: transport failed for https://{token}@fixture.invalid/owner/repo.git\n")
                .into_bytes();
        *fixture.executor.fetch_failure.lock().unwrap() = Some(if timeout {
            Err(ProcessFailure {
                kind: ProcessFailureKind::TimedOut,
                program: "git".into(),
                exit_code: None,
                signal: Some(15),
                stdout: vec![],
                stderr: stderr.clone(),
                message: "synthetic private timeout".into(),
                started: true,
            })
        } else {
            Ok(ProcessOutput {
                exit_code: Some(128),
                signal: None,
                success: false,
                stdout: vec![],
                stderr: stderr.clone(),
            })
        });
        let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed_hook = observed.clone();
        let operation_root = fixture.root.clone();
        fixture.intercept(move |command| {
            if command.arguments.iter().any(|argument| argument == "fetch") {
                let operation = fs::read_dir(operation_root.join(".git"))
                    .unwrap()
                    .map(Result::unwrap)
                    .find(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with("cagents-pr-checkout-")
                    })
                    .unwrap()
                    .path();
                assert_eq!(
                    fs::metadata(&operation).unwrap().mode() & 0o777,
                    0o700,
                    "operation must be private before transport or diagnostic capture"
                );
                assert!(
                    !command
                        .arguments
                        .iter()
                        .any(|argument| argument.to_string_lossy().contains(token))
                );
                assert!(
                    command.arguments.iter().any(|argument| argument
                        .to_string_lossy()
                        .starts_with("cagents-pr-fetch-"))
                );
                assert!(command.environment.iter().any(|(key, value)| {
                    key.to_string_lossy().starts_with("GIT_CONFIG_VALUE_")
                        && value.to_string_lossy().contains(token)
                }));
                observed_hook.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || PrivateFetchLogSink(writer.clone()))
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let failure = crate::test_tracing::with_thread_subscriber(subscriber, || {
            tracing::warn!("private_fetch_capture_ready");
            fixture.apply(&plan).unwrap_err()
        });
        let logs = String::from_utf8(sink.lock().unwrap().clone()).unwrap();
        assert!(logs.contains("private_fetch_capture_ready"));
        assert!(
            !logs.contains(token),
            "transport secrets must not reach tracing"
        );
        assert!(!failure.detail.contains(token));
        assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
        let private = fs::read_dir(fixture.root.join(".git"))
            .unwrap()
            .map(Result::unwrap)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("cagents-pr-checkout-")
            })
            .unwrap()
            .path();
        assert_eq!(fs::metadata(&private).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::read(private.join("fetch.stderr")).unwrap(), stderr);
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
    }
}

#[test]
fn captured_raw_fetch_endpoint_applies_git_url_rewrites_exactly_once() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(captured_raw_fetch_endpoint_applies_git_url_rewrites_exactly_once)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let missing = fixture.temporary.path().join("must-not-be-used");
    run_git(
        &fixture.root,
        &[
            "config",
            &format!("url.file://{}/.insteadOf", missing.display()),
            &format!("file://{}/", fixture.bare.display()),
        ],
    );
    let verified = fixture
        .apply(&fixture.prepare(&fixture.request(fixture.original.clone())))
        .unwrap();
    assert_eq!(verified.head(), &fixture.original);
    assert_eq!(verified.upstream(), Some("refs/remotes/origin/feature"));
    assert!(!missing.exists());
}

#[test]
fn explicit_tracking_repair_preserves_local_ahead_dirty_work_and_all_refs() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(explicit_tracking_repair_preserves_local_ahead_dirty_work_and_all_refs)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    fs::write(fixture.root.join("file"), "local commit\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local work"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    fs::write(fixture.root.join("file"), "staged local\n").unwrap();
    run_git(&fixture.root, &["add", "file"]);
    fs::write(fixture.root.join("other"), "unstaged local\n").unwrap();
    fs::write(fixture.root.join("untracked"), "untracked local\n").unwrap();
    run_git(&fixture.root, &["config", "fixture.unrelated", "preserved"]);
    let index = fs::read(fixture.root.join(".git/index")).unwrap();
    let refs = run_git(&fixture.root, &["show-ref"]).stdout;
    let original_config = fs::read(fixture.root.join(".git/config")).unwrap();
    let request = fixture.request(fixture.original.clone());
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout(&request, &CancellationToken::default())
            .is_err()
    );
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout_preserving_local(&request, &CancellationToken::default())
            .is_err()
    );
    let plan = fixture
        .service
        .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
            &request,
            &CancellationToken::default(),
        )
        .unwrap();
    assert_eq!(
        plan.disposition(),
        PrCheckoutDisposition::RepairTrackingPreservingLocal
    );
    assert_eq!(plan.local_head().as_str(), local);
    assert_eq!(
        fs::read(fixture.root.join(".git/config")).unwrap(),
        original_config,
        "preparing the explicit choice must not configure tracking"
    );
    fixture.intercept(|command| {
        assert!(
            !command
                .arguments
                .iter()
                .any(|argument| argument == "fetch" || argument == "read-tree")
        );
        if command
            .arguments
            .iter()
            .any(|argument| argument == "update-ref")
        {
            assert_eq!(
                command.environment.get(OsStr::new("CAGENTS_PR_MODE")),
                Some(&OsString::from("probe"))
            );
            assert_eq!(
                command
                    .environment
                    .get(OsStr::new("CAGENTS_PR_UPDATE_REMOTE")),
                Some(&OsString::from("0"))
            );
        }
    });
    let verified = fixture.apply(&plan).unwrap();
    assert_eq!(
        verified.disposition(),
        PrCheckoutDisposition::RepairTrackingPreservingLocal
    );
    assert_eq!(verified.head().as_str(), local);
    assert_eq!(verified.upstream(), Some("refs/remotes/origin/feature"));
    assert_eq!(run_git(&fixture.root, &["show-ref"]).stdout, refs);
    assert_eq!(fs::read(fixture.root.join(".git/index")).unwrap(), index);
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"staged local\n"
    );
    assert_eq!(
        fs::read(fixture.root.join("other")).unwrap(),
        b"unstaged local\n"
    );
    assert_eq!(
        fs::read(fixture.root.join("untracked")).unwrap(),
        b"untracked local\n"
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "fixture.unrelated"]),
        "preserved"
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "branch.feature.remote"]),
        "origin"
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "branch.feature.merge"]),
        "refs/heads/feature"
    );
    run_git(&fixture.root, &["push"]);
    assert_eq!(
        git_text(&fixture.bare, &["rev-parse", "refs/heads/feature"]),
        local
    );
}

#[test]
fn tracking_repair_preserves_diverged_head_and_refuses_missing_or_stale_tracking_refs() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(
            tracking_repair_preserves_diverged_head_and_refuses_missing_or_stale_tracking_refs
        )
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    fs::write(fixture.root.join("file"), "local divergent\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local divergence"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    let reviewed = fixture.advance(|root| fs::write(root.join("file"), "PR divergent\n").unwrap());
    let request = fixture.request(reviewed.clone());
    let configuration = fs::read(fixture.root.join(".git/config")).unwrap();
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
                &request,
                &CancellationToken::default()
            )
            .unwrap_err()
            .detail
            .contains("Fetch and review")
    );
    assert_eq!(
        fs::read(fixture.root.join(".git/config")).unwrap(),
        configuration
    );
    run_git(&fixture.root, &["fetch", "origin"]);
    let plan = fixture
        .service
        .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
            &request,
            &CancellationToken::default(),
        )
        .unwrap();
    let refs = run_git(&fixture.root, &["show-ref"]).stdout;
    let verified = fixture.apply(&plan).unwrap();
    assert_eq!(verified.head().as_str(), local);
    assert_eq!(run_git(&fixture.root, &["show-ref"]).stdout, refs);
    assert_eq!(
        fs::read(fixture.root.join("file")).unwrap(),
        b"local divergent\n"
    );

    let missing = Fixture::new(false);
    run_git(
        &missing.root,
        &["update-ref", "-d", "refs/remotes/origin/feature"],
    );
    let config = fs::read(missing.root.join(".git/config")).unwrap();
    assert!(
        missing
            .service
            .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
                &missing.request(missing.original.clone()),
                &CancellationToken::default()
            )
            .unwrap_err()
            .detail
            .contains("Fetch and review")
    );
    assert_eq!(fs::read(missing.root.join(".git/config")).unwrap(), config);
}

#[test]
fn tracking_only_preserve_requires_absent_pair_and_fresh_confirmation() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::",
        stringify!(tracking_only_preserve_requires_absent_pair_and_fresh_confirmation)
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let request = fixture.request(fixture.original.clone());
    let plan = fixture
        .service
        .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
            &request,
            &CancellationToken::default(),
        )
        .unwrap();
    run_git(
        &fixture.root,
        &["config", "branch.feature.merge", "refs/heads/different"],
    );
    let config = fs::read(fixture.root.join(".git/config")).unwrap();
    assert!(
        fixture
            .service
            .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
                &request,
                &CancellationToken::default()
            )
            .is_err()
    );
    assert_eq!(
        fixture.apply(&plan).unwrap_err().kind,
        PrCheckoutFailureKind::Refused
    );
    assert_eq!(fs::read(fixture.root.join(".git/config")).unwrap(), config);
    let configured = Fixture::new(true);
    assert!(
        configured
            .service
            .prepare_existing_pr_checkout_repairing_tracking_and_preserving_local(
                &configured.request(configured.original.clone()),
                &CancellationToken::default()
            )
            .unwrap_err()
            .detail
            .contains("wholly absent")
    );
}

#[cfg(feature = "ui")]
fn creation_request(
    fixture: &Fixture,
    track: bool,
) -> (CreateWorktreeRequest, PrWorktreeCreationConsent, StateStore) {
    let root = fixture.temporary.path().join("managed");
    if track {
        run_git(&fixture.root, &["config", "push.default", "upstream"]);
    }
    let consent = PrWorktreeCreationConsent::new(
        GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
        ValidatedBranchName::parse("feature").unwrap(),
        fixture.original.clone(),
        "origin".into(),
        track,
    )
    .unwrap();
    let request = CreateWorktreeRequest {
        resolution_warnings: Vec::new(),
        repository: fixture.root.clone(),
        managed_root: root.clone(),
        managed_ignore_root: None,
        destination: root.join("reviewed"),
        branch: ValidatedBranchName::parse("reviewed").unwrap(),
        base: if track {
            BaseRevision::remote_ref("refs/remotes/origin/feature").unwrap()
        } else {
            BaseRevision::object_id(fixture.original.as_str()).unwrap()
        },
        track,
        replaces_missing: false,
        operation_id: OperationId::new(),
        setup_intent: Some(WorktreeSetupIntent::default()),
    };
    let store = StateStore::open(
        fixture.temporary.path().join("creation.sqlite3"),
        crate::model::BootId::new("pr-creation-fixture"),
    )
    .unwrap();
    (request, consent, store)
}

#[cfg(feature = "ui")]
fn reviewed_head(head: &Oid, track: bool) -> PrWorktreeCreationConsent {
    PrWorktreeCreationConsent::new(
        GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
        ValidatedBranchName::parse("feature").unwrap(),
        head.clone(),
        "origin".into(),
        track,
    )
    .unwrap()
}

#[cfg(feature = "ui")]
fn create_reviewed(
    fixture: &Fixture,
    request: &CreateWorktreeRequest,
    consent: &PrWorktreeCreationConsent,
    store: &StateStore,
) -> WorktreeOperationReport {
    let (progress, _receiver) = async_channel::bounded(8);
    fixture.service.create_worktree_journaled_for_pr(
        store,
        request,
        consent,
        7,
        &CancellationToken::new(),
        &progress,
    )
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_keeps_exact_reviewed_commit_tracking_and_setup_on_restart() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_keeps_exact_reviewed_commit_tracking_and_setup_on_restart"
    )) {
        return;
    }
    for track in [true, false] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, track);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(
            matches!(&report.outcome, Some(WorktreeCreationOutcome::Created {worktree, ..}) if worktree.head_oid.as_deref() == Some(fixture.original.as_str()))
        );
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        let upstream = fixture
            .service
            .pr_values(
                &request.destination,
                "branch.reviewed.remote",
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            upstream,
            if track {
                vec!["origin".to_owned()]
            } else {
                vec![]
            }
        );
        let saved = store
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap();
        let journal: WorktreeJournal = serde_json::from_value(saved.payload.clone()).unwrap();
        assert_eq!(journal.pr_checkout.as_ref(), Some(&consent));
        assert_eq!(journal.request.setup_intent, request.setup_intent);
        assert!(journal.valid_pr_checkout_evidence());
        let reloaded = fixture
            .service
            .rehydrate_worktree_operations(&store)
            .unwrap();
        assert_eq!(reloaded[0].state, WorktreeOperationState::Created);
        assert!(matches!(
            reloaded[0].outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            fixture
                .service
                .worktree_setup_creation(&store, request.operation_id)
                .unwrap()
                .unwrap()
                .state,
            WorktreeOperationState::Created
        );
        // Removing the optional consent keeps the old v1 JSON shape readable.
        let mut legacy = saved.payload;
        legacy.as_object_mut().unwrap().remove("pr_checkout");
        let legacy: WorktreeJournal = serde_json::from_value(legacy).unwrap();
        assert!(legacy.pr_checkout.is_none());
        assert!(
            !serde_json::to_value(legacy)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("pr_checkout")
        );
    }
}

/// A merged pull request's branch is often deleted, and its commit may never
/// have been fetched here by name.
#[test]
#[cfg(feature = "ui")]
fn a_deleted_branch_is_checked_out_at_the_reviewed_commit_without_an_upstream() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::a_deleted_branch_is_checked_out_at_the_reviewed_commit_without_an_upstream"
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let (mut request, _, store) = creation_request(&fixture, false);
    let head = fixture.advance(|producer| fs::write(producer.join("file"), "reviewed\n").unwrap());
    run_git(&fixture.bare, &["update-ref", "-d", "refs/heads/feature"]);
    request.base = BaseRevision::object_id(head.as_str()).unwrap();
    let consent = PrWorktreeCreationConsent::of_deleted_branch(
        GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
        ValidatedBranchName::parse("feature").unwrap(),
        head.clone(),
        "origin".into(),
    )
    .unwrap();
    let report = create_reviewed(&fixture, &request, &consent, &store);
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        git_text(&request.destination, &["rev-parse", "HEAD"]),
        head.as_str()
    );
    assert!(
        fixture
            .service
            .pr_values(
                &request.destination,
                "branch.reviewed.remote",
                &CancellationToken::new(),
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        fixture
            .service
            .rehydrate_worktree_operations(&store)
            .unwrap()[0]
            .state,
        WorktreeOperationState::Created
    );
}

/// The person's own clean checkout of a deleted branch still catches up with
/// what was merged.
#[test]
fn an_existing_checkout_of_a_deleted_branch_fast_forwards_to_the_reviewed_commit() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::an_existing_checkout_of_a_deleted_branch_fast_forwards_to_the_reviewed_commit"
    )) {
        return;
    }
    let fixture = Fixture::new(true);
    let head = fixture.advance(|producer| fs::write(producer.join("file"), "reviewed\n").unwrap());
    run_git(&fixture.bare, &["update-ref", "-d", "refs/heads/feature"]);
    let plan = fixture.prepare(&ExistingPrCheckoutRequest {
        head_branch_deleted: true,
        ..fixture.request(head.clone())
    });
    assert_eq!(plan.disposition(), PrCheckoutDisposition::FastForward);
    fixture.apply(&plan).unwrap();
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "HEAD"]),
        head.as_str()
    );
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_refuses_remote_advance_before_any_worktree_effect() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_refuses_remote_advance_before_any_worktree_effect"
    )) {
        return;
    }
    for track in [true, false] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, track);
        let advanced =
            fixture.advance(|producer| fs::write(producer.join("file"), "new PR head\n").unwrap());
        assert_ne!(advanced, fixture.original);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert!(matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::NotCreated { .. })
        ));
        assert!(!request.managed_root.exists());
        assert!(
            fixture
                .service
                .resolve_optional_revision(
                    &fixture.root,
                    "refs/heads/reviewed",
                    &CancellationToken::new(),
                )
                .unwrap()
                .is_none()
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::NotCreated
        );
    }
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_follows_a_rewritten_branch() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_follows_a_rewritten_branch"
    )) {
        return;
    }
    for track in [true, false] {
        let fixture = Fixture::new(false);
        run_git(&fixture.root, &["fetch", "origin"]);
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "origin/feature"]),
            fixture.original.as_str()
        );
        let producer = fixture.temporary.path().join("producer");
        run_git(
            fixture.temporary.path(),
            &[
                "clone",
                fixture.bare.to_str().unwrap(),
                producer.to_str().unwrap(),
            ],
        );
        run_git(&producer, &["commit", "--amend", "-qm", "rewritten"]);
        run_git(&producer, &["push", "--force"]);
        let head = git_text(&producer, &["rev-parse", "HEAD"]);
        assert_ne!(head, fixture.original.as_str());

        let (mut request, _, store) = creation_request(&fixture, track);
        if !track {
            request.base = BaseRevision::object_id(&head).unwrap();
        }
        let consent = PrWorktreeCreationConsent::new(
            GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
            ValidatedBranchName::parse("feature").unwrap(),
            Oid::parse_object(head.clone()).unwrap(),
            "origin".into(),
            track,
        )
        .unwrap();
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(git_text(&request.destination, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "feature"]),
            fixture.original.as_str()
        );
    }
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_refuses_unmounted_local_ahead_without_implicit_preserve() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_refuses_unmounted_local_ahead_without_implicit_preserve"
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let (request, consent, store) = creation_request(&fixture, true);
    run_git(&fixture.root, &["switch", "-c", "reviewed"]);
    fs::write(fixture.root.join("file"), "local work\n").unwrap();
    run_git(&fixture.root, &["commit", "-qam", "local ahead"]);
    let local = git_text(&fixture.root, &["rev-parse", "HEAD"]);
    run_git(&fixture.root, &["switch", "feature"]);
    fixture.intercept(|command| {
        assert!(
            !command.arguments.iter().any(|arg| arg == "fetch"),
            "local history refusal precedes fetch"
        )
    });
    let report = create_reviewed(&fixture, &request, &consent, &store);
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(
        report.detail.contains("existing local branch"),
        "{}",
        report.detail
    );
    assert!(!request.managed_root.exists());
    assert_eq!(
        git_text(&fixture.root, &["rev-parse", "refs/heads/reviewed"]),
        local
    );
}

/// The branch an earlier checkout left behind, once more was pushed.
#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_moves_an_unmounted_branch_that_is_behind_forward() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_moves_an_unmounted_branch_that_is_behind_forward"
    )) {
        return;
    }
    for track in [true, false] {
        let fixture = Fixture::new(false);
        let (mut request, _, store) = creation_request(&fixture, track);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        let head =
            fixture.advance(|producer| fs::write(producer.join("file"), "pushed\n").unwrap());
        let consent = reviewed_head(&head, track);
        if !track {
            let input = WorktreeInput {
                repository: fixture.root.clone(),
                input: "reviewed".into(),
                base: head.as_str().into(),
                managed_directory: request.managed_root.to_str().unwrap().into(),
                destination: request.destination.to_str().unwrap().into(),
                operation_id: request.operation_id,
            };
            request.base = fixture
                .service
                .resolve_worktree_request_for_pr(&input, &consent, &CancellationToken::new())
                .unwrap()
                .base;
            assert_eq!(
                request.base,
                BaseRevision::object_id(head.as_str()).unwrap()
            );
        }
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        for (directory, revision) in [
            (&request.destination, "HEAD"),
            (&fixture.root, "refs/heads/reviewed"),
        ] {
            assert_eq!(git_text(directory, &["rev-parse", revision]), head.as_str());
        }
        assert_eq!(
            fs::read(request.destination.join("file")).unwrap(),
            b"pushed\n"
        );
        assert_eq!(
            git_text(&request.destination, &["status", "--porcelain"]),
            ""
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
    }
}

/// Each branch stays where whoever is using it has it.
#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_never_moves_a_branch_that_diverged_or_is_in_use() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_never_moves_a_branch_that_diverged_or_is_in_use"
    )) {
        return;
    }
    for case in [
        "diverged",
        "committed",
        "checked out",
        "checked out late",
        "rebased",
        "stacked",
    ] {
        let fixture = Fixture::new(false);
        let (request, _, store) = creation_request(&fixture, true);
        let root = fixture.root.clone();
        run_git(&root, &["branch", "reviewed", fixture.original.as_str()]);
        if matches!(case, "diverged" | "rebased" | "stacked") {
            run_git(&root, &["switch", "reviewed"]);
            fs::write(root.join("file"), "local work\n").unwrap();
            run_git(&root, &["commit", "-qam", "local"]);
            if case == "stacked" {
                run_git(&root, &["switch", "-c", "on-top"]);
                run_git(&root, &["commit", "--allow-empty", "-qm", "on top"]);
            }
            run_git(&root, &["switch", "feature"]);
        }
        let mut head =
            fixture.advance(|producer| fs::write(producer.join("file"), "pushed\n").unwrap());
        let elsewhere = fixture.temporary.path().join("elsewhere");
        if matches!(case, "rebased" | "stacked") {
            // The pull request holds what is being rebased, and more.
            let producer = fixture.temporary.path().join("producer");
            run_git(&producer, &["fetch", root.to_str().unwrap(), "reviewed"]);
            run_git(&producer, &["reset", "--hard", "FETCH_HEAD"]);
            run_git(
                &producer,
                &["commit", "--allow-empty", "-qm", "pushed later"],
            );
            run_git(&producer, &["push", "--force"]);
            head = Oid::parse_object(git_text(&producer, &["rev-parse", "HEAD"])).unwrap();
            // The whole list stays, as Git forgets a branch that isn't in it.
            let (branch, upstream) = if case == "stacked" {
                ("on-top", "HEAD~2")
            } else {
                ("reviewed", "HEAD~1")
            };
            run_git(
                &root,
                &["worktree", "add", elsewhere.to_str().unwrap(), branch],
            );
            run_git(
                &elsewhere,
                &[
                    "-c",
                    r#"sequence.editor=f() { { echo break; cat "$1"; } >"$1.new" && mv "$1.new" "$1"; }; f"#,
                    "rebase",
                    "-i",
                    "--update-refs",
                    upstream,
                ],
            );
        }
        let local = git_text(&root, &["rev-parse", "refs/heads/reviewed"]);
        let commit = git_text(
            &root,
            &[
                "commit-tree",
                "-p",
                &local,
                "-m",
                "meanwhile",
                "HEAD^{tree}",
            ],
        );
        let (scope, meanwhile, mut changed) = (root.clone(), commit.clone(), false);
        fixture.intercept(move |command| {
            let gate = match case {
                "checked out" => "fetch",
                "committed" | "checked out late" => "add",
                _ => return,
            };
            if changed || !command.arguments.iter().any(|argument| argument == gate) {
                return;
            }
            changed = true;
            if case == "committed" {
                run_git(&scope, &["update-ref", "refs/heads/reviewed", &meanwhile]);
            } else {
                run_git(
                    &scope,
                    &["worktree", "add", elsewhere.to_str().unwrap(), "reviewed"],
                );
            }
        });
        let report = create_reviewed(&fixture, &request, &reviewed_head(&head, true), &store);
        assert!(
            !matches!(
                report.outcome,
                Some(WorktreeCreationOutcome::Created { .. })
            ),
            "{case}: {report:?}"
        );
        // Git had made the worktree when it refused to move the commit.
        assert_eq!(request.destination.exists(), case == "committed", "{case}");
        assert_eq!(
            git_text(&root, &["rev-parse", "refs/heads/reviewed"]),
            if case == "committed" { commit } else { local },
            "{case}"
        );
    }
}

/// Git accepts a branch that is checked out when it replaces a missing
/// worktree, and moving it would change what the other one shows.
#[test]
#[cfg(feature = "ui")]
fn replacing_a_missing_worktree_never_moves_a_branch_checked_out_meanwhile() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::replacing_a_missing_worktree_never_moves_a_branch_checked_out_meanwhile"
    )) {
        return;
    }
    let fixture = Fixture::new(false);
    let (mut request, _, store) = creation_request(&fixture, true);
    let root = fixture.root.clone();
    run_git(&root, &["branch", "reviewed", fixture.original.as_str()]);
    let destination = request.destination.to_str().unwrap().to_owned();
    run_git(&root, &["worktree", "add", &destination, "reviewed"]);
    fs::remove_dir_all(&request.destination).unwrap();
    request.replaces_missing = true;
    let head = fixture.advance(|producer| fs::write(producer.join("file"), "pushed\n").unwrap());
    let elsewhere = fixture.temporary.path().join("elsewhere");
    let (scope, theirs, mut changed) = (root.clone(), elsewhere.clone(), false);
    fixture.intercept(move |command| {
        if !changed && command.arguments.iter().any(|argument| argument == "add") {
            changed = true;
            run_git(&scope, &["worktree", "prune"]);
            run_git(
                &scope,
                &["worktree", "add", theirs.to_str().unwrap(), "reviewed"],
            );
        }
    });
    let report = create_reviewed(&fixture, &request, &reviewed_head(&head, true), &store);
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(
        report.detail.contains(elsewhere.to_str().unwrap()),
        "{}",
        report.detail
    );
    assert!(!request.destination.exists());
    assert_eq!(
        git_text(&root, &["rev-parse", "refs/heads/reviewed"]),
        fixture.original.as_str()
    );
    assert_eq!(git_text(&elsewhere, &["status", "--porcelain"]), "");
}

/// A checkout whose app is gone when it comes to run Git's `gate`, and what
/// the next one starts from.
#[cfg(feature = "ui")]
fn interrupted_checkout(gate: &'static str) -> (Fixture, CreateWorktreeRequest, Oid, StateStore) {
    interrupted_update(gate, |producer| {
        fs::write(producer.join("added"), "pushed too\n").unwrap();
    })
}

/// The same for a pull request that also makes the changes of `update`.
#[cfg(feature = "ui")]
fn interrupted_update(
    gate: &'static str,
    update: impl FnOnce(&Path),
) -> (Fixture, CreateWorktreeRequest, Oid, StateStore) {
    let mut fixture = Fixture::new(false);
    fs::create_dir(fixture.root.join("folder")).unwrap();
    fs::write(fixture.root.join("folder/old"), "old\n").unwrap();
    run_git(&fixture.root, &["add", "folder"]);
    run_git(&fixture.root, &["commit", "-qm", "folder"]);
    run_git(&fixture.root, &["push", "origin", "feature"]);
    fixture.original = Oid::parse_object(git_text(&fixture.root, &["rev-parse", "HEAD"])).unwrap();
    let (request, _, store) = creation_request(&fixture, true);
    run_git(
        &fixture.root,
        &["branch", "reviewed", fixture.original.as_str()],
    );
    let head = fixture.advance(|producer| {
        fs::write(producer.join("file"), "pushed\n").unwrap();
        update(producer);
    });
    fixture.intercept(move |command| {
        assert!(
            !command.arguments.iter().any(|argument| argument == gate),
            "the app is gone"
        );
    });
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        create_reviewed(&fixture, &request, &reviewed_head(&head, true), &store)
    }))
    .unwrap_err();
    fixture.executor = Arc::new(NativeExecutor::default());
    fixture.service = RepositoryService::new("git", fixture.executor.clone());
    (fixture, request, head, store)
}

/// Makes the creation look as it does once the computer has restarted, on a
/// filesystem that then gets another device number.
#[cfg(feature = "ui")]
fn restart(fixture: &Fixture, request: &CreateWorktreeRequest, store: &StateStore) {
    let lease = fixture.root.join(format!(
        ".git/cagents-operation-{}.lease",
        request.operation_id
    ));
    let boot = crate::model::current_boot_id().unwrap();
    assert_eq!(fs::read_to_string(&lease).unwrap(), format!("{boot}\n"));
    fs::write(&lease, "an earlier boot\n").unwrap();
    let operation = store
        .journaled_worktree_operation(request.operation_id)
        .unwrap()
        .unwrap();
    let mut payload = operation.payload.clone();
    let device = payload["lease_identity"][0].as_u64().unwrap();
    payload["lease_identity"][0] = (device + 1).into();
    store
        .update_operation(operation.id, &operation.payload, &payload, operation.status)
        .unwrap();
}

#[cfg(feature = "ui")]
fn release_interrupted(fixture: &Fixture, store: &StateStore) -> Option<String> {
    fixture
        .service
        .release_interrupted_pr_creations(
            store,
            &fixture.root,
            &GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap(),
            "feature",
            &CancellationToken::new(),
        )
        .unwrap()
}

#[test]
#[cfg(feature = "ui")]
fn a_pr_checkout_interrupted_before_its_worktree_can_be_repeated() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::a_pr_checkout_interrupted_before_its_worktree_can_be_repeated"
    )) {
        return;
    }
    for (gate, restarted) in [("fetch", true), ("add", false), ("add", true)] {
        let (fixture, mut request, head, store) = interrupted_checkout(gate);
        if restarted {
            restart(&fixture, &request, &store);
        }
        request.operation_id = OperationId::new();
        let consent = reviewed_head(&head, true);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::LeaseConflict);

        assert_eq!(release_interrupted(&fixture, &store), None);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            head.as_str()
        );
    }
}

#[test]
#[cfg(feature = "ui")]
fn a_folder_that_an_interrupted_pr_checkout_never_made_is_not_in_its_way() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::a_folder_that_an_interrupted_pr_checkout_never_made_is_not_in_its_way"
    )) {
        return;
    }
    let (fixture, request, _, store) = interrupted_checkout("fetch");
    fs::create_dir_all(&request.destination).unwrap();
    fs::write(request.destination.join("notes"), "theirs\n").unwrap();
    assert_eq!(release_interrupted(&fixture, &store), None);
    let operation = store
        .journaled_worktree_operation(request.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(operation.status, PendingOperationStatus::RolledBack);
    assert!(request.destination.join("notes").exists());
}

#[test]
#[cfg(feature = "ui")]
fn a_pr_checkout_interrupted_before_its_branch_moved_can_be_opened() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::a_pr_checkout_interrupted_before_its_branch_moved_can_be_opened"
    )) {
        return;
    }
    let (fixture, request, head, store) = interrupted_checkout("merge");
    restart(&fixture, &request, &store);
    let existing = ExistingPrCheckoutRequest {
        worktree: request.destination.clone(),
        branch: request.branch.clone(),
        ..fixture.request(head.clone())
    };
    let refused = fixture
        .service
        .prepare_existing_pr_checkout(&existing, &CancellationToken::new())
        .unwrap_err()
        .to_string();
    assert!(refused.contains("is locked"), "{refused}");

    assert_eq!(release_interrupted(&fixture, &store), None);
    fixture.apply(&fixture.prepare(&existing)).unwrap();
    assert_eq!(
        git_text(&request.destination, &["rev-parse", "HEAD"]),
        head.as_str()
    );
    assert_eq!(
        fs::read(request.destination.join("file")).unwrap(),
        b"pushed\n"
    );

    // The branch and folder are free for another creation once it is deleted.
    let destination = request.destination.to_str().unwrap();
    run_git(&fixture.root, &["worktree", "remove", destination]);
    let mut again = request.clone();
    again.operation_id = OperationId::new();
    let report = create_reviewed(&fixture, &again, &reviewed_head(&head, true), &store);
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
}

/// Git that is told to stop removes its lock on the index, but not the files
/// it has already written.
#[test]
#[cfg(feature = "ui")]
fn a_pr_checkout_interrupted_while_its_branch_moved_is_finished() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::a_pr_checkout_interrupted_while_its_branch_moved_is_finished"
    )) {
        return;
    }
    for cut_short in [false, true] {
        let (fixture, request, head, store) = interrupted_checkout("merge");
        let destination = &request.destination;
        let written = if cut_short { "pus" } else { "pushed\n" };
        fs::write(destination.join("file"), written).unwrap();
        fs::write(destination.join("notes"), "theirs\n").unwrap();
        if cut_short {
            let kept = release_interrupted(&fixture, &store).unwrap();
            assert!(kept.contains(destination.to_str().unwrap()), "{kept}");
            assert!(kept.contains(": file."), "{kept}");
            assert_eq!(fs::read(destination.join("file")).unwrap(), b"pus");
            assert_eq!(
                git_text(destination, &["rev-parse", "HEAD"]),
                fixture.original.as_str()
            );
            let elsewhere = fixture.temporary.path().join("moved");
            fs::rename(destination.join("file"), elsewhere).unwrap();
        }
        // Another window looks at the creation while Git runs.
        let store = Arc::new(store);
        let (theirs, id) = (Arc::clone(&store), request.operation_id);
        fixture.intercept(move |command| {
            if command.arguments.iter().any(|argument| argument == "merge") {
                let operation = theirs.journaled_worktree_operation(id).unwrap().unwrap();
                let mut payload = operation.payload.clone();
                payload["detail"] = "It still runs".into();
                theirs
                    .update_operation(
                        id,
                        &operation.payload,
                        &payload,
                        PendingOperationStatus::NeedsReconciliation,
                    )
                    .unwrap();
            }
        });
        assert_eq!(release_interrupted(&fixture, &store), None);
        assert_eq!(
            store
                .journaled_worktree_operation(id)
                .unwrap()
                .unwrap()
                .status,
            PendingOperationStatus::RolledBack
        );
        assert_eq!(
            git_text(destination, &["rev-parse", "reviewed"]),
            head.as_str()
        );
        assert_eq!(fs::read(destination.join("file")).unwrap(), b"pushed\n");
        assert_eq!(
            fs::read(destination.join("added")).unwrap(),
            b"pushed too\n"
        );
        assert_eq!(
            git_text(destination, &["status", "--porcelain"]),
            "?? notes"
        );
    }
}

/// Git replaces ignored files without a word unless it is told not to.
#[test]
#[cfg(feature = "ui")]
fn finishing_a_pr_checkout_never_replaces_ignored_files() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::finishing_a_pr_checkout_never_replaces_ignored_files"
    )) {
        return;
    }
    for (theirs, blocked, folder_replaced) in [
        ("secret", "secret", false),
        ("folder/secret", "folder", true),
    ] {
        let (fixture, request, head, store) = interrupted_update("merge", |producer| {
            if folder_replaced {
                fs::remove_dir_all(producer.join("folder")).unwrap();
                fs::write(producer.join("folder"), "a file now\n").unwrap();
            } else {
                fs::create_dir(producer.join("secret")).unwrap();
                fs::write(producer.join("secret/added"), "pushed too\n").unwrap();
                run_git(producer, &["add", "--force", "secret/added"]);
            }
        });
        let destination = &request.destination;
        fs::write(destination.join("file"), "pushed\n").unwrap();
        fs::write(destination.join(theirs), "theirs\n").unwrap();

        let kept = release_interrupted(&fixture, &store).unwrap();
        assert!(kept.contains(&format!("in: {blocked}.")), "{kept}");
        assert_eq!(fs::read(destination.join(theirs)).unwrap(), b"theirs\n");
        assert_eq!(
            git_text(destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );

        let elsewhere = fixture.temporary.path().join("moved");
        fs::rename(destination.join(theirs), elsewhere).unwrap();
        assert_eq!(release_interrupted(&fixture, &store), None);
        assert_eq!(git_text(destination, &["rev-parse", "HEAD"]), head.as_str());
        assert_eq!(git_text(destination, &["status", "--porcelain"]), "");
    }
}

#[test]
#[cfg(feature = "ui")]
fn an_interrupted_pr_checkout_whose_folder_is_gone_says_so() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::an_interrupted_pr_checkout_whose_folder_is_gone_says_so"
    )) {
        return;
    }
    let (fixture, request, _, store) = interrupted_checkout("merge");
    fs::remove_dir_all(&request.destination).unwrap();
    let kept = release_interrupted(&fixture, &store).unwrap();
    assert!(kept.contains("is gone"), "{kept}");
}

/// What a person, a hook or a stopped Git left stays, and so does the lock
/// while any of it could be half of the update.
#[test]
#[cfg(feature = "ui")]
fn an_interrupted_pr_checkout_keeps_everything_in_its_folder() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::an_interrupted_pr_checkout_keeps_everything_in_its_folder"
    )) {
        return;
    }
    for case in [
        "their work",
        "running",
        "unfinished",
        "somebody else's lock",
    ] {
        let (fixture, request, _, store) = interrupted_checkout("merge");
        let destination = &request.destination;
        fs::write(destination.join("file"), "their edit\n").unwrap();
        fs::write(destination.join("notes"), "theirs\n").unwrap();
        let admin = PathBuf::from(git_text(
            destination,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        ));
        let mut running = None;
        match case {
            "running" => {
                let lease = fixture.root.join(format!(
                    ".git/cagents-operation-{}.lease",
                    request.operation_id
                ));
                let lease = open_worktree_lease(&lease, false).unwrap();
                running = Some(lock_worktree_lease(lease, Duration::ZERO).unwrap());
            }
            "unfinished" => fs::rename(admin.join("index"), admin.join("index.lock")).unwrap(),
            "somebody else's lock" => fs::write(admin.join("locked"), "mine\n").unwrap(),
            _ => {}
        }
        let kept = release_interrupted(&fixture, &store);
        drop(running);
        let place = destination.to_str().unwrap();
        match case {
            "their work" | "running" | "unfinished" => {
                let kept = kept.unwrap();
                assert!(kept.contains(place), "{case}: {kept}");
            }
            _ => assert_eq!(kept, None, "{case}"),
        }
        assert!(admin.join("locked").exists(), "{case}");
        assert_eq!(
            fs::read(destination.join("file")).unwrap(),
            b"their edit\n",
            "{case}"
        );
        assert_eq!(
            fs::read(destination.join("notes")).unwrap(),
            b"theirs\n",
            "{case}"
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "refs/heads/reviewed"]),
            fixture.original.as_str(),
            "{case}"
        );
    }
}

#[test]
#[cfg(feature = "ui")]
fn a_handover_persists_rolled_back_before_unlock_and_recovers_crash_before_unlink() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::a_handover_persists_rolled_back_before_unlock_and_recovers_crash_before_unlink"
    )) {
        return;
    }
    struct FailPersist<'a>(&'a StateStore);
    impl WorktreeOperationStore for FailPersist<'_> {
        type Error = crate::persistence::StoreError;

        fn begin_operation(&self, operation: &PendingOperation) -> Result<(), Self::Error> {
            self.0.begin_operation(operation)
        }

        fn begin_operation_replacing_worktree_creations(
            &self,
            operation: &PendingOperation,
            creations: &[PendingOperation],
        ) -> Result<(), Self::Error> {
            WorktreeOperationStore::begin_operation_replacing_worktree_creations(
                self.0, operation, creations,
            )
        }

        fn update_operation(
            &self,
            _id: OperationId,
            _expected: &serde_json::Value,
            _payload: &serde_json::Value,
            _status: PendingOperationStatus,
        ) -> Result<(), Self::Error> {
            Err(crate::persistence::StoreError::Io(io::Error::other(
                "injected persist failure",
            )))
        }

        fn release_worktree_creation(&self, id: OperationId) -> Result<(), Self::Error> {
            self.0.release_worktree_creation(id)
        }

        fn journaled_worktree_operations(&self) -> Result<Vec<PendingOperation>, Self::Error> {
            self.0.journaled_worktree_operations()
        }

        fn journaled_worktree_operation(
            &self,
            id: OperationId,
        ) -> Result<Option<PendingOperation>, Self::Error> {
            self.0.journaled_worktree_operation(id)
        }
    }

    let (fixture, request, head, store) = interrupted_checkout("merge");
    let admin = PathBuf::from(git_text(
        &request.destination,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    ));
    let lease = fixture.root.join(format!(
        ".git/cagents-operation-{}.lease",
        request.operation_id
    ));
    let repo_key = GitHubRepoKey::new("fixture.invalid", None, "owner", "repo").unwrap();

    // Failing to persist RolledBack must keep Git's lock in place so the lease
    // cannot end up occupied with the marker already unlinked.
    let err = fixture
        .service
        .release_interrupted_pr_creations(
            &FailPersist(&store),
            &fixture.root,
            &repo_key,
            "feature",
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("injected persist failure"),
        "{err}"
    );
    assert!(admin.join("locked").exists());
    assert!(lease.exists());
    assert_ne!(
        store
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap()
            .status,
        PendingOperationStatus::RolledBack
    );

    // Model a crash immediately after persisting NotCreated/RolledBack and
    // before unlinking `locked` or the operation lease.
    let operation = store
        .journaled_worktree_operation(request.operation_id)
        .unwrap()
        .unwrap();
    let mut journal = WorktreeJournal::decode(&operation).unwrap();
    journal.state = WorktreeOperationState::NotCreated;
    journal.detail = "interrupted".into();
    journal.outcome = Some(WorktreeCreationOutcome::NotCreated {
        failure: process_failure(
            &CommandSpec::new("git"),
            ProcessFailureKind::Io,
            "interrupted",
            true,
        ),
    });
    journal.persist(&store, &operation.payload).unwrap();

    // `abandoned_worktree_lock` must stay strict and refuse RolledBack rows.
    assert_eq!(
        fixture
            .service
            .classify_worktree_lock(
                &store,
                &fixture.root,
                &request.destination,
                &CancellationToken::new(),
            )
            .unwrap(),
        WorktreeLockStatus::Unknown
    );

    // Retrying PR release finishes removing `locked` and the operation lease.
    assert_eq!(release_interrupted(&fixture, &store), None);
    assert!(!admin.join("locked").exists());
    assert!(!lease.exists());

    let existing = ExistingPrCheckoutRequest {
        worktree: request.destination.clone(),
        branch: request.branch.clone(),
        ..fixture.request(head.clone())
    };
    fixture.apply(&fixture.prepare(&existing)).unwrap();
    assert_eq!(
        git_text(&request.destination, &["rev-parse", "HEAD"]),
        head.as_str()
    );

    // Re-locking manually with the old reason must not be auto-unlocked once
    // the handed-over operation lease has been removed.
    let marker = format!("cagents:{}", request.operation_id);
    run_git(
        &fixture.root,
        &[
            "worktree",
            "lock",
            "--reason",
            &marker,
            request.destination.to_str().unwrap(),
        ],
    );
    assert!(admin.join("locked").exists());
    assert_eq!(release_interrupted(&fixture, &store), None);
    assert!(admin.join("locked").exists());
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_retains_unknown_after_delayed_source_change() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_retains_unknown_after_delayed_source_change"
    )) {
        return;
    }
    for phase in ["fetch", "unlock"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        let root = fixture.root.clone();
        let mut swapped = false;
        fixture.intercept(move |command| {
            if !swapped && command.arguments.iter().any(|arg| arg == phase) {
                swapped = true;
                if phase == "fetch" {
                    assert!(
                        command
                            .environment
                            .values()
                            .any(|value| value == "https://fixture.invalid/owner/repo.git")
                    );
                }
                run_git(
                    &root,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        "https://fixture.invalid/other/repo.git",
                    ],
                );
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert_eq!(
            git_text(&fixture.root, &["config", "remote.origin.url"]),
            "https://fixture.invalid/other/repo.git"
        );
        let saved = store
            .journaled_worktree_operation(request.operation_id)
            .unwrap()
            .unwrap();
        let journal: WorktreeJournal = serde_json::from_value(saved.payload).unwrap();
        assert_eq!(journal.pr_checkout, Some(consent));
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::OutcomeUnknown
        );
    }
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_restart_rejects_changed_source_head_and_forged_consent() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_restart_rejects_changed_source_head_and_forged_consent"
    )) {
        return;
    }
    for change in ["source", "head", "payload"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        assert_eq!(
            create_reviewed(&fixture, &request, &consent, &store).state,
            WorktreeOperationState::Created
        );
        match change {
            "source" => {
                run_git(
                    &fixture.root,
                    &[
                        "remote",
                        "set-url",
                        "origin",
                        "https://fixture.invalid/other/repo.git",
                    ],
                );
            }
            "head" => {
                fs::write(
                    request.destination.join("file"),
                    "changed after completion\n",
                )
                .unwrap();
                run_git(&request.destination, &["commit", "-qam", "later work"]);
            }
            _ => {
                let saved = store
                    .journaled_worktree_operation(request.operation_id)
                    .unwrap()
                    .unwrap();
                let mut changed = saved.payload.clone();
                changed["pr_checkout"]["expected_head"] = serde_json::json!("f".repeat(40));
                store
                    .update_operation(
                        request.operation_id,
                        &saved.payload,
                        &changed,
                        PendingOperationStatus::Applied,
                    )
                    .unwrap();
            }
        }
        let before = git_text(&request.destination, &["rev-parse", "HEAD"]);
        let report = fixture
            .service
            .rehydrate_worktree_operations(&store)
            .unwrap()
            .remove(0);
        assert!(
            !matches!(
                report.outcome,
                Some(WorktreeCreationOutcome::Created { .. })
            ),
            "{change}: {report:?}"
        );
        assert_eq!(
            report.state,
            if change == "payload" {
                WorktreeOperationState::MalformedPayload
            } else {
                WorktreeOperationState::OutcomeUnknown
            }
        );
        assert!(
            fixture
                .service
                .worktree_setup_creation(&store, request.operation_id)
                .is_err()
        );
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            before
        );
    }
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_reuses_only_an_exact_matching_unmounted_read_only_branch() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_reuses_only_an_exact_matching_unmounted_read_only_branch"
    )) {
        return;
    }
    for resolve in [false, true] {
        let fixture = Fixture::new(false);
        let (mut request, consent, store) = creation_request(&fixture, false);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        if resolve {
            let input = WorktreeInput {
                repository: fixture.root.clone(),
                input: "reviewed".into(),
                base: fixture.original.as_str().into(),
                managed_directory: request.managed_root.to_str().unwrap().into(),
                destination: request.destination.to_str().unwrap().into(),
                operation_id: request.operation_id,
            };
            assert!(
                fixture
                    .service
                    .resolve_worktree_request(&input, &CancellationToken::new())
                    .is_err()
            );
            let resolved = fixture
                .service
                .resolve_worktree_request_for_pr(&input, &consent, &CancellationToken::new())
                .unwrap();
            assert_eq!(
                resolved.base,
                BaseRevision::LocalBranch(request.branch.clone())
            );
            assert!(!resolved.track);
            request.base = resolved.base;
        }
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert!(
            fixture
                .service
                .pr_values(
                    &request.destination,
                    "branch.reviewed.remote",
                    &CancellationToken::new()
                )
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::Created
        );
    }

    // A tag with the output branch's full spelling is not an existing local
    // branch, even when it points at precisely the reviewed PR commit.
    let fixture = Fixture::new(false);
    let (request, consent, store) = creation_request(&fixture, false);
    let decoy = "refs/tags/refs/heads/reviewed";
    run_git(
        &fixture.root,
        &["update-ref", decoy, fixture.original.as_str()],
    );
    let input = WorktreeInput {
        repository: fixture.root.clone(),
        input: "reviewed".into(),
        base: fixture.original.as_str().into(),
        managed_directory: request.managed_root.to_str().unwrap().into(),
        destination: request.destination.to_str().unwrap().into(),
        operation_id: request.operation_id,
    };
    let resolved = fixture
        .service
        .resolve_worktree_request_for_pr(&input, &consent, &CancellationToken::new())
        .unwrap();
    assert_eq!(
        resolved.base,
        BaseRevision::object_id(fixture.original.as_str()).unwrap(),
        "the absent output branch must remain new reviewed-commit intent"
    );
    assert!(!resolved.track);
    let report = create_reviewed(&fixture, &resolved, &consent, &store);
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        git_text(&resolved.destination, &["rev-parse", "HEAD"]),
        fixture.original.as_str()
    );
    assert_eq!(
        git_text(
            &fixture.root,
            &["show-ref", "--verify", "--hash", "--", decoy]
        ),
        fixture.original.as_str(),
        "creating the real output branch must preserve the decoy tag"
    );
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_preserves_tracking_and_refuses_late_read_only_upstream() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_preserves_tracking_and_refuses_late_read_only_upstream"
    )) {
        return;
    }
    for phase in ["before", "fetch", "unlock", "worktree"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, false);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        if phase == "worktree" {
            run_git(
                &fixture.root,
                &["config", "extensions.worktreeConfig", "true"],
            );
        }
        let configure = move |root: &Path| {
            if phase == "worktree" {
                run_git(
                    root,
                    &["config", "--worktree", "branch.reviewed.remote", "origin"],
                );
                run_git(
                    root,
                    &[
                        "config",
                        "--worktree",
                        "branch.reviewed.merge",
                        "refs/heads/feature",
                    ],
                );
            } else {
                run_git(root, &["config", "branch.reviewed.remote", "origin"]);
                run_git(
                    root,
                    &["config", "branch.reviewed.merge", "refs/heads/feature"],
                );
            }
        };
        if phase == "before" {
            configure(&fixture.root);
        }
        let scope = if phase == "worktree" {
            request.destination.clone()
        } else {
            fixture.root.clone()
        };
        let root = scope.clone();
        let gate = if phase == "worktree" { "unlock" } else { phase };
        let mut changed = false;
        fixture.intercept(move |command| {
            if phase == "before" {
                assert!(!command.arguments.iter().any(|arg| arg == "fetch"));
            } else if !changed && command.arguments.iter().any(|arg| arg == gate) {
                changed = true;
                configure(&root);
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            if phase == "before" {
                WorktreeOperationState::NotCreated
            } else {
                WorktreeOperationState::OutcomeUnknown
            },
            "{phase}: {report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(&scope, &["config", "branch.reviewed.remote"]),
            "origin"
        );
        assert_eq!(
            git_text(&scope, &["config", "branch.reviewed.merge"]),
            "refs/heads/feature"
        );
        assert_eq!(
            git_text(&fixture.root, &["rev-parse", "refs/heads/reviewed"]),
            fixture.original.as_str()
        );
        if phase == "before" {
            assert!(!request.managed_root.exists());
        } else {
            assert_eq!(
                git_text(&request.destination, &["rev-parse", "HEAD"]),
                fixture.original.as_str()
            );
            assert!(!matches!(
                fixture
                    .service
                    .rehydrate_worktree_operations(&store)
                    .unwrap()[0]
                    .outcome,
                Some(WorktreeCreationOutcome::Created { .. })
            ));
        }
    }
    let fixture = Fixture::new(false);
    let (request, consent, store) = creation_request(&fixture, true);
    run_git(
        &fixture.root,
        &["branch", "reviewed", fixture.original.as_str()],
    );
    run_git(
        &fixture.root,
        &["config", "branch.reviewed.remote", "origin"],
    );
    run_git(
        &fixture.root,
        &["config", "branch.reviewed.merge", "refs/heads/other"],
    );
    let report = create_reviewed(&fixture, &request, &consent, &store);
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert_eq!(
        git_text(&fixture.root, &["config", "branch.reviewed.merge"]),
        "refs/heads/other"
    );
    assert!(!request.managed_root.exists());
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_preserves_writable_upstream_selected_after_fetch_or_by_hook() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_preserves_writable_upstream_selected_after_fetch_or_by_hook"
    )) {
        return;
    }
    for phase in ["fetch", "post-checkout"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        run_git(
            &fixture.root,
            &["branch", "reviewed", fixture.original.as_str()],
        );
        if phase == "post-checkout" {
            let config = fixture.root.join(".git/config");
            let quoted = format!("'{}'", config.to_str().unwrap().replace('\'', "'\\''"));
            let hook = fixture.root.join(".git/hooks/post-checkout");
            fs::write(&hook, format!("#!/bin/sh\ncat >> {quoted} <<'CAGENTS_UPSTREAM'\n[branch \"reviewed\"]\nremote = origin\nmerge = refs/heads/other\nCAGENTS_UPSTREAM\n")).unwrap();
            fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let root = fixture.root.clone();
        let mut changed = false;
        fixture.intercept(move |command| {
            assert!(
                !command
                    .arguments
                    .iter()
                    .any(|arg| arg.as_encoded_bytes().starts_with(b"--set-upstream-to=")),
                "a differing user upstream must never be rewritten"
            );
            if phase == "fetch" && !changed && command.arguments.iter().any(|arg| arg == "fetch") {
                changed = true;
                run_git(&root, &["config", "branch.reviewed.remote", "origin"]);
                run_git(
                    &root,
                    &["config", "branch.reviewed.merge", "refs/heads/other"],
                );
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{phase}: {report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert_eq!(
            git_text(&request.destination, &["config", "branch.reviewed.merge"]),
            "refs/heads/other"
        );
        assert_eq!(
            git_text(&request.destination, &["config", "branch.reviewed.remote"]),
            "origin"
        );
        assert!(!matches!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
    }
}

#[test]
#[cfg(feature = "ui")]
fn new_pr_creation_refuses_redirected_or_broad_push_policy() {
    if isolated_fixture_case(concat!(
        module_path!(),
        "::new_pr_creation_refuses_redirected_or_broad_push_policy"
    )) {
        return;
    }
    for (key, value) in [
        ("branch.reviewed.pushremote", "other"),
        ("remote.pushdefault", "other"),
        ("remote.origin.push", "refs/heads/reviewed:refs/heads/main"),
        ("push.default", "matching"),
        ("push.default", "simple"),
    ] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        run_git(&fixture.root, &["config", key, value]);
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{key}: {report:?}"
        );
        assert!(!request.managed_root.exists());
        assert_eq!(git_text(&fixture.root, &["config", key]), value);
        assert!(
            fixture
                .service
                .resolve_optional_revision(
                    &fixture.root,
                    "refs/heads/reviewed",
                    &CancellationToken::new(),
                )
                .unwrap()
                .is_none()
        );
    }
    for phase in ["fetch", "unlock"] {
        let fixture = Fixture::new(false);
        let (request, consent, store) = creation_request(&fixture, true);
        let root = fixture.root.clone();
        let mut changed = false;
        fixture.intercept(move |command| {
            if !changed && command.arguments.iter().any(|arg| arg == phase) {
                changed = true;
                run_git(&root, &["config", "branch.reviewed.pushremote", "other"]);
            }
        });
        let report = create_reviewed(&fixture, &request, &consent, &store);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{phase}: {report:?}"
        );
        assert!(!matches!(
            report.outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
        assert_eq!(
            git_text(
                &request.destination,
                &["config", "branch.reviewed.pushremote"]
            ),
            "other"
        );
        assert_eq!(
            git_text(&request.destination, &["rev-parse", "HEAD"]),
            fixture.original.as_str()
        );
        assert!(!matches!(
            fixture
                .service
                .rehydrate_worktree_operations(&store)
                .unwrap()[0]
                .outcome,
            Some(WorktreeCreationOutcome::Created { .. })
        ));
    }
}
