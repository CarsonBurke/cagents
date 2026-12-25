use super::*;
use crate::model::BootId;

struct Fixture {
    directory: tempfile::TempDir,
    store: StateStore,
    request: CreateWorktreeRequest,
    service: RepositoryService,
}

impl Fixture {
    fn new() -> Self {
        let directory = crate::test_fixture::tempdir().unwrap();
        let repository = directory.path().join("repo");
        fs::create_dir(&repository).unwrap();
        let git = |arguments: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repository)
                .args(arguments)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        fs::write(repository.join("tracked.txt"), b"committed content\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "base",
        ]);
        let store = StateStore::open(
            directory.path().join("state.sqlite"),
            BootId::new("journal-test-boot"),
        )
        .unwrap();
        let root = directory.path().join("managed");
        let request = CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            replaces_missing: false,
            setup_intent: None,
            repository,
            managed_root: root.clone(),
            managed_ignore_root: None,
            destination: root.join("feature"),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
            track: false,
            operation_id: OperationId::new(),
        };
        Self {
            directory,
            store,
            request,
            service: RepositoryService::system("git"),
        }
    }

    /// The worktree at `path` as the app describes it before deleting it.
    fn removal(&self, path: &Path) -> RemovedWorktree {
        let cancellation = CancellationToken::new();
        let branch = self
            .service
            .list_worktrees(&self.request.repository, &cancellation)
            .unwrap()
            .into_iter()
            .find(|record| record.path == path)
            .unwrap()
            .branch;
        RemovedWorktree {
            common_dir: self
                .service
                .common_dir(&self.request.repository, &cancellation)
                .unwrap(),
            admin_dir: self.service.git_dir(path, &cancellation).unwrap(),
            path: path.to_path_buf(),
            branch,
        }
    }

    /// The journal of the creation `id`.
    fn journal(&self, id: OperationId) -> WorktreeJournal {
        let operation = self
            .store
            .journaled_worktree_operations()
            .unwrap()
            .into_iter()
            .find(|operation| operation.id == id)
            .unwrap();
        serde_json::from_value(operation.payload).unwrap()
    }

    /// Whether the creation `id` still holds its identity.
    fn holds(&self, id: OperationId) -> bool {
        self.store
            .journaled_worktree_operations()
            .unwrap()
            .iter()
            .any(|operation| operation.id == id)
    }

    /// Runs `script` as a person does in the project, with its configuration.
    fn shell(&self, script: &str) {
        let output = Command::new("sh")
            .args(["-c", script])
            .current_dir(&self.request.repository)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{script}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Makes the project run `script` as its `hook`.
    fn add_hook(&self, hook: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hooks = self.directory.path().join("hooks");
        fs::create_dir_all(&hooks).unwrap();
        let hook = hooks.join(hook);
        fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        self.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
    }

    /// Why no worktree on `branch` is made where one is missing at `path`.
    fn refusal(&self, branch: &str, path: &Path) -> String {
        self.service
            .resolve_worktree_request(&input_at(self, branch, path), &CancellationToken::new())
            .unwrap_err()
            .to_string()
    }

    fn git(&self, arguments: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.request.repository)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(arguments)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn input(&self, name: &str) -> WorktreeInput {
        WorktreeInput {
            repository: self.request.repository.clone(),
            input: name.into(),
            base: String::new(),
            managed_directory: "worktrees/".into(),
            destination: String::new(),
            operation_id: OperationId::new(),
        }
    }

    fn resolve(&mut self, input: WorktreeInput) {
        self.request = self
            .service
            .resolve_worktree_request(&input, &CancellationToken::new())
            .unwrap();
    }

    fn add_remote(&self, name: &str, remote: &Fixture) {
        self.git(&[
            "remote",
            "add",
            name,
            remote.request.repository.to_str().unwrap(),
        ]);
    }

    fn prepare(&self) -> (WorktreeJournal, serde_json::Value) {
        let journal = self
            .service
            .prepare_worktree_journal(&self.request, 7, &CancellationToken::new())
            .unwrap();
        let payload = serde_json::to_value(&journal).unwrap();
        self.store
            .begin_operation(&PendingOperation {
                id: self.request.operation_id,
                entity_kind: "worktree_creation".into(),
                entity_id: journal_identity(&journal.common_dir, &journal.request),
                action: "create".into(),
                base_generation: 7,
                payload: payload.clone(),
                status: PendingOperationStatus::Pending,
                created_at_unix_ms: 1,
                updated_at_unix_ms: 1,
            })
            .unwrap();
        (journal, payload)
    }

    fn run(&self, cancellation: &CancellationToken) -> WorktreeOperationReport {
        let (sender, _) = async_channel::bounded(8);
        self.service
            .create_worktree_journaled(&self.store, &self.request, 7, cancellation, &sender)
    }

    fn interrupted_locked_checkout(&self) -> (WorktreeJournal, crate::instance::OwnedLock) {
        let (mut journal, payload) = self.prepare();
        let lease = worktree_lease(&journal.lease_path, true).unwrap();
        let oid = self.git(&["rev-parse", "HEAD"]);
        journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
        journal.state = WorktreeOperationState::Running;
        journal.effects_started = true;
        journal.base_oid = Some(oid.clone());
        journal.persist(&self.store, &payload).unwrap();

        fs::create_dir(&self.request.managed_root).unwrap();
        let mut command = self
            .service
            .create_worktree_command(&journal.request, &oid)
            .unwrap();
        command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
        self.service
            .run_checked(&command, &CancellationToken::new())
            .unwrap();
        (journal, lease)
    }

    fn lock_status(&self) -> WorktreeLockStatus {
        self.service
            .classify_worktree_lock(
                &self.store,
                &self.request.repository,
                &self.request.destination,
                &CancellationToken::new(),
            )
            .unwrap()
    }

    fn unlock_stale_lock(&self, id: OperationId) -> Result<(), RepositoryError> {
        self.service.unlock_stale_worktree(
            &self.store,
            &self.request.repository,
            &self.request.destination,
            id,
            &CancellationToken::new(),
        )
    }

    fn lock_marker(&self) -> PathBuf {
        self.service
            .git_dir(&self.request.destination, &CancellationToken::new())
            .unwrap()
            .join("locked")
    }
}

#[test]
fn creation_lock_can_be_recovered_after_the_owner_and_its_child_exit() {
    let fixture = Fixture::new();
    let (journal, lease) = fixture.interrupted_locked_checkout();
    let id = fixture.request.operation_id;
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Active);
    assert!(fixture.unlock_stale_lock(id).is_err());

    let mut command = CommandSpec::new("/bin/sh").args(["-c", "read line"]);
    command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
    let mut child = command.to_command().stdin(Stdio::piped()).spawn().unwrap();
    drop(lease);
    let child_status = fixture.lock_status();
    let child_unlock = fixture.unlock_stale_lock(id);
    child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(child_status, WorktreeLockStatus::Active);
    assert!(child_unlock.is_err());

    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Stale(id));
    assert!(fixture.unlock_stale_lock(OperationId::new()).is_err());
    fixture.unlock_stale_lock(id).unwrap();
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unlocked);
    assert_eq!(fixture.journal(id).state, WorktreeOperationState::Created);
    assert!(fixture.request.destination.join("tracked.txt").is_file());
    assert_eq!(
        fixture.git(&["rev-parse", "feature"]),
        journal.base_oid.unwrap()
    );
}

#[test]
fn reconciled_creation_lock_can_be_recovered_without_replaying_creation() {
    let fixture = Fixture::new();
    let (mut journal, lease) = fixture.interrupted_locked_checkout();
    let id = fixture.request.operation_id;
    let operation = fixture
        .store
        .journaled_worktree_operation(id)
        .unwrap()
        .unwrap();
    journal.state = WorktreeOperationState::ReconcileRequired;
    journal.persist(&fixture.store, &operation.payload).unwrap();
    drop(lease);

    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
    let reports = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap();
    assert_eq!(reports[0].state, WorktreeOperationState::Created);
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Stale(id));

    // The user may have edited the worktree since startup reconciliation.
    let edited = fixture.request.destination.join("tracked.txt");
    fs::write(&edited, "new work").unwrap();
    fixture.unlock_stale_lock(id).unwrap();
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unlocked);
    assert_eq!(fs::read_to_string(edited).unwrap(), "new work");
}

#[test]
fn missing_or_replaced_creation_lease_keeps_the_lock_unknown() {
    let fixture = Fixture::new();
    let (journal, lease) = fixture.interrupted_locked_checkout();
    let marker = fixture.lock_marker();
    let original = fs::read(&marker).unwrap();
    // Keep the original inode allocated so its identity cannot be recycled.
    fs::rename(
        &journal.lease_path,
        journal.lease_path.with_extension("old"),
    )
    .unwrap();
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
    let replacement = worktree_lease(&journal.lease_path, true).unwrap();
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
    drop(replacement);
    drop(lease);
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
    assert!(
        fixture
            .unlock_stale_lock(fixture.request.operation_id)
            .is_err()
    );
    assert_eq!(fs::read(marker).unwrap(), original);
}

#[test]
fn a_foreign_reason_or_unjournaled_operation_cannot_authorize_unlock() {
    let fixture = Fixture::new();
    let (_, lease) = fixture.interrupted_locked_checkout();
    drop(lease);
    let marker = fixture.lock_marker();
    let id = fixture.request.operation_id;
    assert_eq!(fixture.lock_status(), WorktreeLockStatus::Stale(id));
    let unknown = format!("cagents:{}", OperationId::new());
    for (reason, status) in [
        (unknown.as_str(), WorktreeLockStatus::Unknown),
        ("manual maintenance", WorktreeLockStatus::Foreign),
    ] {
        fs::write(&marker, reason).unwrap();
        assert_eq!(fixture.lock_status(), status);
        assert!(fixture.unlock_stale_lock(id).is_err());
        assert_eq!(fs::read_to_string(&marker).unwrap(), reason);
    }
}

#[test]
fn an_unlocked_creation_does_not_own_a_new_lock() {
    for recover in [false, true] {
        let fixture = Fixture::new();
        let id = fixture.request.operation_id;
        if recover {
            let (_, lease) = fixture.interrupted_locked_checkout();
            drop(lease);
            fixture.unlock_stale_lock(id).unwrap();
        } else {
            let report = fixture.run(&CancellationToken::new());
            assert_eq!(report.state, WorktreeOperationState::Created);
        }
        fixture.git(&[
            "worktree",
            "lock",
            "--reason",
            &format!("cagents:{id}"),
            fixture.request.destination.to_str().unwrap(),
        ]);

        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
        assert!(fixture.unlock_stale_lock(id).is_err());
        assert!(fixture.lock_marker().is_file());
    }
}

/// Deleting a created worktree in the app frees its identity, so the same
/// worktree can be created again on the branch the deletion kept (#269).
#[test]
fn a_deleted_worktree_can_be_created_again_on_its_kept_branch() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let destination = fixture.request.destination.clone();
    let removed = fixture.removal(&destination);
    fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);

    release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
    assert!(
        !fixture.holds(report.operation_id),
        "the applied creation still holds its identity"
    );

    fixture.resolve(fixture.input("foo"));
    assert_eq!(
        fixture.request.base,
        BaseRevision::LocalBranch(ValidatedBranchName::parse("foo").unwrap()),
        "the kept branch is checked out as it is"
    );
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(destination.join("tracked.txt").is_file());
}

/// An agent or another window removes a worktree without telling this
/// journal. Asking for it again makes it again; repeating the request that
/// made it doesn't.
#[test]
fn a_worktree_removed_elsewhere_can_be_created_again() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let first = fixture.run(&CancellationToken::new());
    assert_eq!(first.state, WorktreeOperationState::Created, "{first:?}");
    let destination = fixture.request.destination.clone();
    fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);

    let replay = fixture.run(&CancellationToken::new());
    assert_eq!(
        replay.state,
        WorktreeOperationState::LeaseConflict,
        "{replay:?}"
    );
    assert!(fixture.holds(first.operation_id));
    assert!(!destination.exists());

    fixture.resolve(fixture.input("foo"));
    let again = fixture.run(&CancellationToken::new());
    assert_eq!(again.state, WorktreeOperationState::Created, "{again:?}");
    assert!(destination.join("tracked.txt").is_file());
    assert!(!fixture.holds(first.operation_id));
}

/// What is gone is let go only together with recording what replaces it.
#[test]
fn a_creation_that_cannot_be_recorded_releases_nothing() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let first = fixture.run(&CancellationToken::new());
    assert_eq!(first.state, WorktreeOperationState::Created, "{first:?}");
    let destination = fixture.request.destination.clone();
    fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);

    fixture.resolve(fixture.input("bar"));
    fixture.prepare();
    let taken = fixture.request.operation_id;
    fixture.resolve(fixture.input("foo"));
    fixture.request.operation_id = taken;
    let rejected = fixture.run(&CancellationToken::new());
    assert_eq!(
        rejected.state,
        WorktreeOperationState::JournalWriteFailed,
        "{rejected:?}"
    );
    assert!(fixture.holds(first.operation_id));
}

/// A creation journaled before administrative directories were recorded is
/// gone only once Git lists its branch and its folder nowhere.
#[test]
fn a_moved_worktree_without_its_admin_dir_keeps_its_creation() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let first = fixture.run(&CancellationToken::new());
    assert_eq!(first.state, WorktreeOperationState::Created, "{first:?}");
    let recorded = fixture
        .store
        .journaled_worktree_operation(first.operation_id)
        .unwrap()
        .unwrap();
    let mut journal = fixture.journal(first.operation_id);
    journal.admin_dir = None;
    fixture
        .store
        .update_operation(
            first.operation_id,
            &recorded.payload,
            &serde_json::to_value(&journal).unwrap(),
            PendingOperationStatus::Applied,
        )
        .unwrap();
    let destination = fixture.request.destination.clone();
    let moved = destination.with_file_name("moved");
    fixture.git(&[
        "worktree",
        "move",
        destination.to_str().unwrap(),
        moved.to_str().unwrap(),
    ]);

    fixture.request.operation_id = OperationId::new();
    let refused = fixture.run(&CancellationToken::new());
    assert_eq!(
        refused.state,
        WorktreeOperationState::LeaseConflict,
        "{refused:?}"
    );
    assert!(fixture.holds(first.operation_id));

    fixture.git(&["worktree", "remove", moved.to_str().unwrap()]);
    fixture.resolve(fixture.input("foo"));
    let again = fixture.run(&CancellationToken::new());
    assert_eq!(again.state, WorktreeOperationState::Created, "{again:?}");
    assert!(!fixture.holds(first.operation_id));
}

/// A worktree whose folder was deleted without Git is still registered
/// there, holding its branch. Recreating it in the same folder takes that
/// registration over, while another folder for the branch still refuses.
#[test]
fn a_worktree_deleted_without_git_can_be_created_again_where_it_was() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let destination = fixture.request.destination.clone();
    fs::remove_dir_all(&destination).unwrap();

    let mut elsewhere = fixture.input("foo");
    elsewhere.destination = destination
        .with_file_name("foo-elsewhere")
        .display()
        .to_string();
    let record = || match fixture
        .service
        .resolve_worktree_request(&elsewhere, &CancellationToken::new())
    {
        Err(RepositoryError::Validation(ValidationError::BranchCheckedOut {
            path,
            missing: true,
            record,
            ..
        })) if path == destination => record,
        other => panic!("{other:?}"),
    };
    // The only worktree in the project's folder for them leaves it empty.
    let folder = destination.parent().unwrap();
    assert!(fs::read_dir(folder).unwrap().next().is_none());
    assert_eq!(record(), DeadRecord::Gone);
    let shown = destination.to_str().unwrap();
    fixture.git(&["worktree", "lock", "--reason", "on the blue disk", shown]);
    assert_eq!(
        record(),
        DeadRecord::Locked(Some("on the blue disk".into()))
    );
    fixture.git(&["worktree", "unlock", shown]);

    let mut again = fixture.input("foo");
    again.destination = destination.display().to_string();
    fixture.resolve(again);
    assert!(fixture.request.replaces_missing);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(destination.join("tracked.txt").is_file());
}

/// Deleting a worktree changes the folder it was in. An unchanged one may be
/// where a disk that isn't connected is mounted.
#[test]
fn a_branch_is_held_by_a_deleted_worktree_only_once_its_folder_changed() {
    let fixture = Fixture::new();
    let disk = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("disk");
    let path = disk.join("foo");
    fixture.git(&["worktree", "add", "-b", "foo", path.to_str().unwrap()]);
    let refusal = || fixture.refusal("foo", &disk.join("elsewhere"));
    fs::remove_dir_all(&path).unwrap();
    assert!(refusal().contains("git worktree remove"), "{}", refusal());
    let folder = fs::File::open(&disk).unwrap();
    folder.set_modified(std::time::UNIX_EPOCH).unwrap();
    assert!(refusal().contains("hasn't changed since"), "{}", refusal());
    fs::remove_dir_all(&disk).unwrap();
    let refusal = refusal();
    assert!(refusal.contains("connect the disk first"), "{refusal}");
    assert!(!refusal.contains("git worktree"), "{refusal}");
}

/// A worktree on a new branch foo whose folder is gone after `work` ran in
/// it, by its path and its administrative directory.
fn missing_worktree(
    fixture: &mut Fixture,
    work: impl FnOnce(&Fixture, &str),
) -> (PathBuf, PathBuf) {
    fixture.resolve(fixture.input("foo"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let destination = fixture.request.destination.clone();
    work(fixture, destination.to_str().unwrap());
    let admin = fixture.removal(&destination).admin_dir;
    fs::remove_dir_all(&destination).unwrap();
    (destination, admin)
}

/// What a creation of `branch` at `destination` is asked with.
fn input_at(fixture: &Fixture, branch: &str, destination: &Path) -> WorktreeInput {
    WorktreeInput {
        destination: destination.display().to_string(),
        ..fixture.input(branch)
    }
}

/// Git drops a missing worktree's record for a new worktree at its path
/// without a look at what is staged there.
#[test]
fn a_creation_replaces_no_missing_worktree_with_staged_changes() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |fixture, worktree| {
        fs::write(Path::new(worktree).join("new.txt"), "only staged\n").unwrap();
        fixture.git(&["-C", worktree, "add", "new.txt"]);
    });
    let own = fixture.refusal("foo", &destination);
    assert!(own.contains("still keeps staged changes"), "{own}");
    assert!(
        own.contains("another branch name and another destination"),
        "{own}"
    );
    let other = fixture.refusal("bar", &destination);
    assert!(other.contains("choose another destination"), "{other}");

    // Which works, and leaves the record alone.
    fixture.resolve(fixture.input("bar"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let git_dir = format!("--git-dir={}", admin.display());
    assert_eq!(
        fixture.git(&[git_dir.as_str(), "show", ":new.txt"]),
        "only staged"
    );

    // So does what the refusal says about discarding them.
    fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);
    fixture.resolve(input_at(&fixture, "foo", &destination));
    assert!(!fixture.request.replaces_missing);
}

/// The command that starts with `start` in what a refusal says to run.
fn advised<'a>(refusal: &'a str, start: &str) -> &'a str {
    refusal
        .lines()
        .find(|line| line.starts_with(start))
        .unwrap_or_else(|| panic!("no {start}: {refusal}"))
}

/// Leaves a commit behind in `worktree`, which is on foo, that only its log
/// still leads to.
fn leave_commit(fixture: &Fixture, worktree: &str) -> String {
    fixture.git(&["-C", worktree, "checkout", "--detach"]);
    fixture.git(&["-C", worktree, "commit", "--allow-empty", "-m", "left"]);
    let left = fixture.git(&["-C", worktree, "rev-parse", "HEAD"]);
    fixture.git(&["-C", worktree, "checkout", "foo"]);
    left
}

fn stage(fixture: &Fixture, worktree: &str) {
    fs::write(Path::new(worktree).join("new.txt"), "only staged\n").unwrap();
    fixture.git(&["-C", worktree, "add", "new.txt"]);
}

/// Git lets go of a branch only along with the record of the missing worktree
/// that has it. Whoever does what the refusal says keeps what is staged there.
#[test]
fn a_branch_held_by_a_missing_worktree_with_staged_changes_brings_it_back() {
    for (locked, same) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut fixture = Fixture::new();
        let mut left = String::new();
        let (missing, _) = missing_worktree(&mut fixture, |fixture, worktree| {
            left = leave_commit(fixture, worktree);
            stage(fixture, worktree);
        });
        let shown = missing.to_str().unwrap();
        let destination = if same {
            missing.clone()
        } else {
            missing.with_file_name("elsewhere")
        };
        if locked {
            fixture.git(&["worktree", "lock", shown]);
            let refusal = fixture.refusal("foo", &destination);
            assert!(!refusal.contains("worktree remove"), "{refusal}");
            fixture.shell(refusal.split('`').nth(1).unwrap());
        }
        let refusal = fixture.refusal("foo", &destination);
        assert!(refusal.contains("still keeps staged changes"), "{refusal}");
        let other = if same {
            "foo is checked out there. To leave it as it is, choose another branch name and \
             another destination."
        } else {
            "foo is checked out there. To leave it as it is, choose another branch name."
        };
        assert!(refusal.contains(other), "{refusal}");
        // Discarding what is staged would take it along.
        assert!(refusal.contains(&format!("git branch NAME {left}")));

        fixture.shell(advised(&refusal, "mkdir -p "));
        assert_eq!(
            fs::read_to_string(missing.join("new.txt")).unwrap(),
            "only staged\n"
        );
        assert_eq!(
            fixture.git(&["-C", shown, "show", ":new.txt"]),
            "only staged"
        );
    }
}

/// The creation looks again, as another worktree can take the branch and lose
/// its folder once the form was read.
#[test]
fn a_branch_taken_since_by_a_missing_worktree_is_not_freed_with_its_staged_changes() {
    let mut fixture = Fixture::new();
    fixture.git(&["branch", "topic"]);
    fixture.resolve(fixture.input("topic"));
    let taken = fixture
        .directory
        .path()
        .canonicalize()
        .unwrap()
        .join("taken");
    let shown = taken.to_str().unwrap();
    fixture.git(&["worktree", "add", shown, "topic"]);
    stage(&fixture, shown);
    fs::remove_dir_all(&taken).unwrap();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(
        report.detail.contains("still keeps staged changes"),
        "{report:?}"
    );
    fixture.shell(advised(&report.detail, "mkdir -p "));
    assert_eq!(
        fs::read_to_string(taken.join("new.txt")).unwrap(),
        "only staged\n"
    );
}

/// The command that frees the branch comes once nothing goes with the record.
#[test]
fn a_branch_held_by_a_missing_worktree_is_freed_after_its_commits_are_kept() {
    for leaves in [false, true] {
        let mut fixture = Fixture::new();
        let mut left = None;
        let (missing, _) = missing_worktree(&mut fixture, |fixture, worktree| {
            left = leaves.then(|| leave_commit(fixture, worktree));
        });
        let destination = missing.with_file_name("elsewhere");
        if let Some(left) = &left {
            let refusal = fixture.refusal("foo", &destination);
            assert!(!refusal.contains("already checked out"), "{refusal}");
            let keep = advised(&refusal, "git branch NAME ").replace("NAME", "kept");
            assert!(keep.ends_with(left), "{refusal}");
            fixture.shell(&keep);
        }
        let refusal = fixture.refusal("foo", &destination);
        assert!(
            refusal.starts_with("foo is already checked out at "),
            "{refusal}"
        );
        let free = refusal.split('`').nth(1).unwrap();
        assert!(free.starts_with("git worktree remove "), "{refusal}");
        fixture.shell(free);
        fixture.resolve(input_at(&fixture, "foo", &destination));
        if let Some(left) = left {
            assert_eq!(fixture.git(&["rev-parse", "kept"]), left);
        }
    }
}

/// Its files are only set aside until then, and the lock leads them back.
#[test]
fn a_worktree_being_deleted_is_not_to_be_unlocked_for_its_branch() {
    let mut fixture = Fixture::new();
    let (missing, admin) = missing_worktree(&mut fixture, |_, _| {});
    let id = "6f1c1f0e-3a53-4d0c-9d5e-0d6c3f1b2a47";
    let reason = format!("cagents is deleting this worktree ({id})");
    let place = missing.to_str().unwrap();
    fixture.git(&["worktree", "lock", "--reason", &reason, place]);
    let records = admin.ancestors().nth(2).unwrap().join("cagents/removals");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join(id), "damaged").unwrap();
    let refusal = fixture.refusal("foo", &missing.with_file_name("elsewhere"));
    assert!(
        refusal.contains("hasn't finished deleting or restoring"),
        "{refusal}"
    );
    assert!(!refusal.contains("git worktree"), "{refusal}");
    // Nor for its place.
    let refusal = fixture.refusal("bar", &missing);
    assert!(!refusal.contains("git worktree"), "{refusal}");
    assert!(refusal.contains("choose Delete worktree…"), "{refusal}");

    // Without its record nothing will end it, and only its name leads to them.
    fs::remove_file(records.join(id)).unwrap();
    let aside = missing.with_file_name(format!(".cagents-deleted-{}", id.replace('-', "")));
    fs::create_dir(&aside).unwrap();
    let refusal = fixture.refusal("bar", &missing);
    let back = format!(
        "`mv -- {} {}`",
        crate::process::shell_quote(aside.to_str().unwrap()),
        crate::process::shell_quote(place)
    );
    assert!(refusal.contains(&back), "{refusal}");
    assert!(refusal.contains("worktree unlock -- "), "{refusal}");
    assert!(!refusal.contains("choose Delete worktree…"), "{refusal}");
}

/// Nothing ever ends a lock that somebody gave a reason like cagents' own.
#[test]
fn a_persons_own_lock_that_names_cagents_can_be_taken_off() {
    let mut fixture = Fixture::new();
    let (missing, _) = missing_worktree(&mut fixture, |_, _| {});
    let destination = missing.with_file_name("elsewhere");
    fixture.git(&[
        "worktree",
        "lock",
        "--reason",
        "cagents is deleting this worktree too often",
        missing.to_str().unwrap(),
    ]);
    let refusal = fixture.refusal("foo", &destination);
    let unlock = refusal.split('`').nth(1).unwrap();
    assert!(unlock.starts_with("git worktree unlock "), "{refusal}");
    fixture.shell(unlock);
    let refusal = fixture.refusal("foo", &destination);
    assert!(refusal.contains("already checked out"), "{refusal}");
}

/// A long list of commands would each need a name.
#[test]
fn several_commits_of_a_missing_worktree_are_kept_by_one_command() {
    let mut fixture = Fixture::new();
    let mut left = Vec::new();
    let (missing, _) = missing_worktree(&mut fixture, |fixture, worktree| {
        for name in ["one", "two", "three", "four", "five"] {
            fixture.git(&["-C", worktree, "checkout", "--detach", "foo"]);
            fixture.git(&["-C", worktree, "commit", "--allow-empty", "-m", name]);
            left.push(fixture.git(&["-C", worktree, "rev-parse", "HEAD"]));
        }
        fixture.git(&["-C", worktree, "checkout", "foo"]);
    });
    let destination = missing.with_file_name("elsewhere");
    let refusal = fixture.refusal("foo", &destination);
    assert_eq!(refusal.matches("git branch NAME ").count(), 1, "{refusal}");
    fixture.shell(&advised(&refusal, "git branch NAME ").replace("NAME", "kept"));
    for commit in &left {
        fixture.git(&["merge-base", "--is-ancestor", commit, "kept"]);
    }
    let refusal = fixture.refusal("foo", &destination);
    assert!(refusal.contains("already checked out"), "{refusal}");
}

/// The record is looked at again right before Git drops it, by a retry too,
/// and a refusal leaves the creation free to be asked for again.
#[test]
fn work_that_came_into_a_missing_worktrees_record_since_stops_its_replacement() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |_, _| {});
    let original = fixture.request.operation_id;
    fixture.resolve(input_at(&fixture, "foo", &destination));
    assert!(fixture.request.replaces_missing);
    let git_dir = format!("--git-dir={}", admin.display());
    fixture.git(&[git_dir.as_str(), "read-tree", "--empty"]);
    for _ in 0..2 {
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert!(report.detail.contains("staged changes"), "{report:?}");
        assert!(admin.join("index").exists() && !destination.exists());
        assert!(fixture.holds(original), "nothing was replaced");
        fixture.request.operation_id = OperationId::new();
    }

    fixture.git(&[git_dir.as_str(), "read-tree", "HEAD"]);
    fs::write(admin.join("MERGE_HEAD"), "").unwrap();
    let report = fixture.run(&CancellationToken::new());
    assert!(report.detail.contains("an unfinished"), "{report:?}");
    fs::remove_file(admin.join("MERGE_HEAD")).unwrap();

    fixture.request.operation_id = OperationId::new();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
}

/// Whoever locks it says that it isn't gone.
#[test]
fn a_missing_worktree_locked_since_the_request_is_not_replaced() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |_, _| {});
    let original = fixture.request.operation_id;
    fixture.resolve(input_at(&fixture, "foo", &destination));
    assert!(fixture.request.replaces_missing);
    let path = destination.to_str().unwrap();
    fixture.git(&["worktree", "lock", path]);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(report.detail.contains("git worktree unlock"), "{report:?}");
    assert!(admin.join("locked").exists() && !destination.exists());
    assert!(fixture.holds(original), "nothing was replaced");

    fixture.git(&["worktree", "unlock", path]);
    fixture.request.operation_id = OperationId::new();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
}

/// Stops the creation while it fetches, by a cancellation or a failure.
struct StopAtFetch {
    cancels: bool,
}

impl ProcessExecutor for StopAtFetch {
    fn execute(
        &self,
        command: &CommandSpec,
        token: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        if !command.arguments.iter().any(|argument| argument == "fetch") {
            return SystemProcessExecutor.execute(command, token);
        }
        if self.cancels {
            token.cancel();
        }
        SystemProcessExecutor.execute(&CommandSpec::new("false"), token)
    }
}

/// By then the creation is in the journal, while Git's record is still the
/// missing worktree's own.
#[test]
fn a_replacement_stopped_while_it_fetches_leaves_the_name_and_the_folder_free() {
    // The missing worktree's own branch, and one that isn't there yet.
    for (branch, cancels) in [
        ("foo", true),
        ("foo", false),
        ("topic", true),
        ("topic", false),
    ] {
        let mut fixture = Fixture::new();
        let (destination, admin) = missing_worktree(&mut fixture, |_, _| {});
        let remote = fixture.directory.path().join("remote.git");
        let remote = remote.to_str().unwrap();
        fixture.git(&["clone", "--bare", ".", remote]);
        fixture.git(&["--git-dir", remote, "branch", "topic", "main"]);
        fixture.git(&["remote", "add", "origin", remote]);
        fixture.resolve(input_at(
            &fixture,
            &format!("origin/{branch}"),
            &destination,
        ));
        assert!(fixture.request.replaces_missing);
        assert_eq!(fixture.request.branch.as_str(), branch);

        let service = RepositoryService::new("git", Arc::new(StopAtFetch { cancels }));
        let cancellation = CancellationToken::new();
        let (progress, _) = async_channel::bounded(8);
        let report = service.create_worktree_journaled(
            &fixture.store,
            &fixture.request,
            7,
            &cancellation,
            &progress,
        );
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert_eq!(cancellation.is_cancelled(), cancels);
        let journal = fixture.journal(fixture.request.operation_id);
        assert!(journal.effects_started && journal.base_oid.is_none());
        assert!(admin.exists() && !destination.exists());

        fixture.request.operation_id = OperationId::new();
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(destination.join("tracked.txt").is_file());
    }
}

/// The project can ask Git to leave a submodule out of what it compares.
#[test]
fn a_creation_replaces_no_missing_worktree_with_a_staged_submodule_commit() {
    let mut fixture = Fixture::new();
    let (destination, _) = missing_worktree(&mut fixture, |fixture, worktree| {
        let git = |arguments: &[&str]| fixture.git(&[&["-C", worktree][..], arguments].concat());
        fs::write(
            Path::new(worktree).join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n",
        )
        .unwrap();
        git(&["add", ".gitmodules"]);
        let point = || {
            let entry = format!("160000,{},sub", git(&["rev-parse", "HEAD"]));
            git(&["update-index", "--add", "--cacheinfo", &entry]);
        };
        point();
        git(&["commit", "-m", "a submodule"]);
        point();
    });
    let error = fixture.refusal("foo", &destination);
    assert!(error.contains("still keeps staged changes"), "{error}");
}

/// Git makes and copies some settings itself. Another is somebody's.
#[test]
fn a_creation_replaces_no_missing_worktree_with_settings_of_its_own() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |fixture, worktree| {
        fixture.git(&["-C", worktree, "sparse-checkout", "set", "kept"]);
    });
    let own = admin.join("config.worktree");
    assert!(own.exists());
    fixture.resolve(input_at(&fixture, "foo", &destination));

    let own = own.to_str().unwrap();
    fixture.git(&["config", "--file", own, "core.hooksPath", "hooks"]);
    let error = fixture.refusal("foo", &destination);
    assert!(
        error.contains("still keeps the setting core.hookspath"),
        "{error}"
    );
    fixture.git(&["config", "--worktree", "core.hooksPath", "hooks"]);
    fixture.resolve(input_at(&fixture, "foo", &destination));

    let address = "url.https://name:word@example.invalid/.insteadOf";
    fixture.git(&["config", "--file", own, address, "short:"]);
    let error = fixture.refusal("foo", &destination);
    assert!(
        error.contains("the setting url.https://[redacted]@example.invalid/"),
        "{error}"
    );
    assert!(!error.contains("name:word"), "{error}");
}

/// Deleting a worktree changes the folder it was in, and unmounting its disk
/// doesn't change the mount point.
#[test]
fn a_creation_replaces_no_worktree_in_an_unchanged_mount_point() {
    let mut fixture = Fixture::new();
    let (destination, _) = missing_worktree(&mut fixture, |_, _| {});
    let folder = fs::File::open(destination.parent().unwrap()).unwrap();
    folder.set_modified(std::time::UNIX_EPOCH).unwrap();
    let error = fixture.refusal("foo", &destination);
    assert!(error.contains("a disk that isn't connected"), "{error}");
    // Nothing was looked for in the record yet, so nothing may drop it.
    assert!(!error.contains("worktree remove"), "{error}");
    fixture.shell(advised(&error, "touch "));
    fixture.resolve(input_at(&fixture, "foo", &destination));
}

#[test]
fn replacing_a_missing_worktree_saves_commits_it_moved_away_from() {
    let mut fixture = Fixture::new();
    let mut left = String::new();
    let (destination, admin) = missing_worktree(&mut fixture, |fixture, worktree| {
        fixture.git(&["-C", worktree, "checkout", "--detach"]);
        fixture.git(&["-C", worktree, "commit", "--allow-empty", "-m", "left"]);
        left = fixture.git(&["-C", worktree, "rev-parse", "HEAD"]);
        fixture.git(&["-C", worktree, "checkout", "foo"]);
    });
    let log = admin.join("logs/HEAD");
    let whole = fs::read(&log).unwrap();
    fs::write(&log, "damaged\n").unwrap();
    let error = fixture
        .service
        .resolve_worktree_request(
            &input_at(&fixture, "foo", &destination),
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("can't be kept"), "{error}");
    fs::write(&log, whole).unwrap();

    fixture.resolve(input_at(&fixture, "foo", &destination));
    let snapshots = [
        "for-each-ref",
        "--format=%(refname)",
        "refs/cagents/snapshots/",
    ];
    assert_eq!(fixture.git(&snapshots), "", "resolving changes nothing");
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let snapshot = fixture.git(&snapshots);
    assert_eq!(
        fixture.git(&["rev-parse", &format!("{snapshot}^2^2")]),
        left
    );
    assert!(
        matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
            if warnings.iter().any(|warning| warning.message.ends_with(&snapshot))),
        "{report:?}"
    );
}

/// Its kind says whether Git ended by itself, and what is said of a hook that
/// was cut short must not take the place of the snapshot's name.
#[test]
fn a_stopped_replacement_names_the_snapshot_apart_from_its_failure() {
    for cancelled in [true, false] {
        let mut fixture = Fixture::new();
        let (destination, _) = missing_worktree(&mut fixture, |fixture, worktree| {
            fixture.git(&["-C", worktree, "checkout", "--detach"]);
            fixture.git(&["-C", worktree, "commit", "--allow-empty", "-m", "left"]);
            fixture.git(&["-C", worktree, "checkout", "foo"]);
        });
        fixture.resolve(input_at(&fixture, "foo", &destination));
        let report = if cancelled {
            run_cancelled_in_its_checkout_hook(&fixture)
        } else {
            fixture.add_hook("post-checkout", "exit 1");
            fixture.run(&CancellationToken::new())
        };
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        let snapshot = fixture.git(&[
            "for-each-ref",
            "--format=%(refname)",
            "refs/cagents/snapshots/",
        ]);
        assert!(!snapshot.is_empty());
        let mut journal = fixture.journal(fixture.request.operation_id);
        let [named, failure] = journal.warnings.as_slice() else {
            panic!("{report:?}");
        };
        assert!(named.message.ends_with(&snapshot), "{report:?}");
        assert_eq!(named.kind, ProcessFailureKind::Io);
        let kind = if cancelled {
            ProcessFailureKind::Cancelled
        } else {
            ProcessFailureKind::Exit
        };
        assert_eq!(failure.kind, kind);
        // As it is while the creation is still to be settled.
        journal.state = WorktreeOperationState::ReconcileRequired;
        assert!(!journal.checkout_completed);
        assert_eq!(super::worktree_journal::git_is_over(&journal), !cancelled);
    }
}

#[test]
fn a_creation_replaces_no_missing_worktree_whose_commits_are_on_no_branch() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |fixture, worktree| {
        fixture.git(&["-C", worktree, "checkout", "--detach"]);
        fixture.git(&["-C", worktree, "commit", "--allow-empty", "-m", "only here"]);
    });
    let error = fixture
        .service
        .resolve_worktree_request(
            &input_at(&fixture, "foo", &destination),
            &CancellationToken::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("1 commit on no branch or tag"), "{error}");
    assert!(error.contains("choose another destination"), "{error}");
    assert!(admin.exists());
}

/// That one worktree could go must not be why another one can.
#[test]
fn the_record_of_a_finished_worktree_keeps_nothing_for_a_missing_one() {
    let mut fixture = Fixture::new();
    let mut left = String::new();
    let (destination, admin) = missing_worktree(&mut fixture, |fixture, worktree| {
        fixture.git(&["-C", worktree, "checkout", "--detach"]);
        fixture.git(&["-C", worktree, "commit", "--allow-empty", "-m", "left"]);
        left = fixture.git(&["-C", worktree, "rev-parse", "HEAD"]);
    });
    let record = format!("{}1-0123456789ab", crate::worktree_content::FINISHED_REFS);
    fixture.git(&["update-ref", &record, &left]);
    let error = fixture
        .service
        .resolve_worktree_request(
            &input_at(&fixture, "foo", &destination),
            &CancellationToken::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("1 commit on no branch or tag"), "{error}");

    // As if it had gone back to its branch, only its log names the commit.
    fs::write(admin.join("HEAD"), "ref: refs/heads/foo\n").unwrap();
    fixture.resolve(input_at(&fixture, "foo", &destination));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let snapshot = fixture.git(&[
        "for-each-ref",
        "--format=%(refname)",
        "refs/cagents/snapshots/",
    ]);
    assert_eq!(
        fixture.git(&["rev-parse", &format!("{snapshot}^2^2")]),
        left
    );
}

/// `rm -rf` of the folder that worktrees go in deletes them like any other.
#[test]
fn a_worktree_is_made_again_where_the_folder_it_was_in_is_deleted() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |_, _| {});
    fs::remove_dir_all(destination.parent().unwrap()).unwrap();
    fs::write(admin.join("MERGE_HEAD"), "").unwrap();
    let error = fixture
        .service
        .resolve_worktree_request(
            &input_at(&fixture, "foo", &destination),
            &CancellationToken::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("an unfinished merge"), "{error}");
    fs::remove_file(admin.join("MERGE_HEAD")).unwrap();

    fixture.resolve(input_at(&fixture, "foo", &destination));
    assert!(fixture.request.replaces_missing);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(destination.join("tracked.txt").is_file());
}

/// It leads to where the worktree may still be.
#[test]
fn a_creation_replaces_no_worktree_behind_a_link_to_nowhere() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |_, _| {});
    let folder = destination.parent().unwrap();
    fs::remove_dir_all(folder).unwrap();
    std::os::unix::fs::symlink(fixture.directory.path().join("disk"), folder).unwrap();
    let error = fixture
        .service
        .resolve_worktree_request(
            &input_at(&fixture, "foo", &destination),
            &CancellationToken::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("a disk that isn't connected"), "{error}");
    assert!(admin.exists() && folder.is_symlink());
}

/// A worktree on a disk that isn't connected is not a deleted one.
#[test]
fn a_creation_replaces_no_worktree_whose_folder_outside_the_project_is_missing() {
    let mut fixture = Fixture::new();
    let outside = fixture.directory.path().join("disk/foo");
    fixture.resolve(input_at(&fixture, "foo", &outside));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let destination = fixture.request.destination.clone();
    let admin = fixture.removal(&destination).admin_dir;
    fs::remove_dir_all(&destination).unwrap();
    let original = fixture.request.operation_id;
    let disk = destination.parent().unwrap().to_path_buf();
    let unmounted = disk.with_file_name("unmounted");
    fs::rename(&disk, &unmounted).unwrap();
    let error = fixture
        .service
        .resolve_worktree_request(
            &input_at(&fixture, "foo", &destination),
            &CancellationToken::new(),
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("a disk that isn't connected"), "{error}");

    // One unmounted only after the request was resolved is not either.
    fs::rename(&unmounted, &disk).unwrap();
    fixture.resolve(input_at(&fixture, "foo", &destination));
    fs::rename(&disk, &unmounted).unwrap();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(
        report.detail.contains("a disk that isn't connected"),
        "{report:?}"
    );
    assert!(admin.exists() && !disk.exists());
    assert!(fixture.holds(original), "nothing was replaced");

    fs::rename(&unmounted, &disk).unwrap();
    fixture.request.operation_id = OperationId::new();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
}

/// Git keeps a worktree's detached HEAD and its index apart from its folder,
/// and creating it again would drop both. It is refused until they are kept
/// as the refusal says, with the project's own hooks on and in a folder whose
/// name a shell would split.
#[test]
fn creating_a_missing_worktree_again_keeps_the_work_only_its_record_holds() {
    let mut fixture = Fixture::new();
    let folder = fixture.directory.path().join("Foo's copy");
    let mut first = fixture.input("foo");
    first.destination = folder.to_str().unwrap().to_owned();
    fixture.resolve(first);
    let original = fixture.run(&CancellationToken::new());
    assert_eq!(
        original.state,
        WorktreeOperationState::Created,
        "{original:?}"
    );
    let destination = fixture.request.destination.clone();
    let folder = destination.to_str().unwrap().to_owned();
    let removed = fixture.removal(&destination);
    let admin = removed.admin_dir.clone();
    fixture.git(&["-C", &folder, "checkout", "--quiet", "--detach"]);
    fixture.git(&["-C", &folder, "commit", "--allow-empty", "-m", "only here"]);
    let commit = fixture.git(&["-C", &folder, "rev-parse", "HEAD"]);
    fs::write(destination.join("staged.txt"), "staged only\n").unwrap();
    fs::write(destination.join("tracked.txt"), "staged change\n").unwrap();
    fixture.git(&["-C", &folder, "add", "."]);
    fs::remove_dir_all(&destination).unwrap();

    let refused = |fixture: &Fixture| {
        let detail = fixture.refusal("foo", &destination);
        assert!(!destination.exists());
        assert!(admin.join("index").is_file());
        assert!(fixture.holds(original.operation_id));
        detail
    };

    let detail = refused(&fixture);
    let short = &commit[..12];
    assert!(detail.contains("1 commit on no branch"), "{detail}");
    assert!(
        detail.ends_with(&format!("\ngit branch NAME {short}")),
        "{detail}"
    );
    fixture.git(&["branch", "kept", short]);

    // A formatter's hook, which stages again what is in the folder it runs in.
    fixture.add_hook("pre-commit", "exec git add --update");

    let detail = refused(&fixture);
    assert!(detail.contains("staged changes"), "{detail}");
    let commands = shown_commands(&detail);
    let [bring_back, repair, discard] = commands.as_slice() else {
        panic!("{detail}");
    };
    assert_eq!(*repair, "git worktree repair");

    fixture.shell(bring_back);
    assert_eq!(
        fixture.git(&["-C", &folder, "status", "--porcelain"]),
        "A  staged.txt\nM  tracked.txt"
    );
    fixture.shell("git -C \"../Foo's copy\" commit --quiet -m 'was staged'");
    let staged = fixture.git(&["-C", &folder, "rev-parse", "HEAD"]);
    fixture.git(&["branch", "--force", "kept", &staged]);
    assert_eq!(fixture.git(&["show", "kept:staged.txt"]), "staged only");
    assert_eq!(fixture.git(&["show", "kept:tracked.txt"]), "staged change");

    // Given up as the refusal says.
    fs::write(destination.join("staged.txt"), "not wanted\n").unwrap();
    fixture.git(&["-C", &folder, "add", "staged.txt"]);
    fs::remove_dir_all(&destination).unwrap();
    refused(&fixture);
    fixture.shell(discard);
    assert!(!admin.exists());
    release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
    fixture.resolve(input_at(&fixture, "foo", &destination));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fs::read_to_string(destination.join("tracked.txt")).unwrap(),
        "committed content\n"
    );
}

/// The commands a refusal shows, each on a line of its own.
fn shown_commands(refusal: &str) -> Vec<&str> {
    refusal
        .lines()
        .filter(|line| line.starts_with("git ") || line.starts_with("mkdir "))
        .collect()
}

/// A file in conflict isn't written, so a hook that stages what it finds in
/// the folder would record it as deleted, or as settled once it is written.
/// `git merge --squash` leaves no unfinished merge to know the conflict by.
#[test]
fn bringing_a_missing_worktree_back_keeps_a_conflict_from_a_hook_that_stages() {
    let fixture = Fixture::new();
    let project = &fixture.request.repository;
    let files = ["tracked.txt", "other.txt"];
    let write = |folder: &Path, content: &str| {
        for file in files {
            fs::write(folder.join(file), content).unwrap();
        }
    };
    write(project, "both\n");
    fixture.git(&["add", "other.txt"]);
    fixture.git(&["commit", "--quiet", "-am", "both"]);
    let path = fixture.directory.path().join("side");
    let folder = path.to_str().unwrap();
    fixture.git(&["worktree", "add", "--quiet", "-b", "side", folder]);
    write(&path, "side\n");
    fixture.git(&["-C", folder, "commit", "--quiet", "-am", "side"]);
    write(project, "main\n");
    fixture.git(&["commit", "--quiet", "-am", "main"]);
    fixture.shell("! git -C ../side merge --quiet --squash main");
    let conflict = fixture.git(&["-C", folder, "ls-files", "--unmerged"]);
    assert_eq!(conflict.lines().count(), 6, "{conflict}");
    fixture.add_hook("post-checkout", "exec git add --all");
    fs::remove_dir_all(&path).unwrap();

    let refusal = fixture.refusal("side", &path);
    let commands = shown_commands(&refusal);
    let [bring_back, restore, _, _] = commands.as_slice() else {
        panic!("{refusal}");
    };
    fixture.shell(bring_back);
    assert_eq!(
        fixture.git(&["-C", folder, "ls-files", "--unmerged"]),
        conflict
    );
    for file in files {
        assert!(!path.join(file).exists(), "{file}");
        fixture.shell(&format!("cd ../side && {}", restore.replace("FILE", file)));
        let content = fs::read_to_string(path.join(file)).unwrap();
        assert!(content.contains("<<<<<<<"), "{content}");
        assert_eq!(
            fixture.git(&["-C", folder, "ls-files", "--unmerged"]),
            conflict,
            "{file}"
        );
    }
}

/// With `submodule.recurse`, restoring files would also move each submodule
/// to its recorded commit and drop what is staged there.
#[test]
fn bringing_a_missing_worktree_back_leaves_its_submodules_as_they_were() {
    let fixture = Fixture::new();
    let library = fixture.directory.path().join("library");
    let library = library.to_str().unwrap();
    fixture.git(&["clone", "--quiet", ".", library]);
    fixture.git(&[
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "add",
        library,
        "sub",
    ]);
    fixture.git(&["commit", "--quiet", "-m", "submodule"]);
    let path = fixture.directory.path().join("side");
    let folder = path.to_str().unwrap();
    fixture.git(&["worktree", "add", "--quiet", "-b", "side", folder]);
    fixture.git(&[
        "-C",
        folder,
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "--quiet",
        "update",
        "--init",
    ]);
    let sub = path.join("sub");
    let sub = sub.to_str().unwrap();
    fixture.git(&["-C", sub, "commit", "--allow-empty", "-m", "only here"]);
    fs::write(path.join("sub/tracked.txt"), "staged only\n").unwrap();
    fixture.git(&["-C", sub, "add", "tracked.txt"]);
    let commit = fixture.git(&["-C", sub, "rev-parse", "HEAD"]);
    let staged = fixture.git(&["-C", sub, "ls-files", "--stage"]);
    let repository = fixture.git(&["-C", sub, "rev-parse", "--absolute-git-dir"]);
    fixture.git(&["config", "submodule.recurse", "true"]);
    fs::remove_dir_all(&path).unwrap();

    let refusal = fixture.refusal("side", &path);
    assert!(
        refusal.contains("Submodule folders come back empty"),
        "{refusal}"
    );
    fixture.shell(shown_commands(&refusal)[0]);
    assert!(path.join("tracked.txt").is_file());
    let directory = format!("--git-dir={repository}");
    assert_eq!(
        fixture.git(&[directory.as_str(), "rev-parse", "HEAD"]),
        commit
    );
    assert_eq!(
        fixture.git(&[directory.as_str(), "ls-files", "--stage"]),
        staged
    );
}

/// `git add --intent-to-add` stages a name, whose content is gone with the
/// folder.
#[test]
fn a_name_staged_without_content_is_no_work_a_missing_worktree_keeps() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let destination = fixture.request.destination.clone();
    let folder = destination.to_str().unwrap();
    let admin = fixture.removal(&destination).admin_dir;
    let held = || {
        fixture
            .service
            .recorded_work(&admin, &CancellationToken::new())
            .unwrap()
    };
    fs::write(destination.join("new.txt"), "new\n").unwrap();
    // On a commit, then on a branch without one.
    for unborn in [false, true] {
        if unborn {
            fixture.git(&["-C", folder, "checkout", "--quiet", "--orphan", "unborn"]);
            fixture.git(&["-C", folder, "rm", "-r", "--quiet", "--cached", "."]);
            assert_eq!(held(), None);
        }
        fixture.git(&["-C", folder, "add", "--intent-to-add", "new.txt"]);
        assert_eq!(held(), None);
        fixture.git(&["-C", folder, "add", "new.txt"]);
        assert_eq!(held(), Some(RecordedWork::Staged));
    }
}

#[test]
fn changes_a_merge_set_aside_in_a_missing_worktree_can_go_to_the_stash() {
    let mut fixture = Fixture::new();
    let mut commit = String::new();
    let (destination, admin) = missing_worktree(&mut fixture, |fixture, worktree| {
        fs::write(Path::new(worktree).join("tracked.txt"), "only here\n").unwrap();
        commit = fixture.git(&["-C", worktree, "stash", "create"]);
        fixture.git(&["-C", worktree, "restore", "."]);
    });
    fs::write(admin.join("MERGE_AUTOSTASH"), format!("{commit}\n")).unwrap();
    let refusal = fixture.refusal("foo", &destination);
    assert!(
        refusal.contains("still keeps changes that a merge set aside"),
        "{refusal}"
    );
    let store = shown_commands(&refusal)
        .into_iter()
        .find(|command| command.starts_with(&format!("git stash store {commit} ")))
        .unwrap();
    fixture.shell(store);
    assert_eq!(fixture.git(&["show", "stash@{0}:tracked.txt"]), "only here");
    fixture.resolve(input_at(&fixture, "foo", &destination));
    assert!(fixture.request.replaces_missing);
}

/// Undo would have found them in Git's directory for the worktree, which goes.
#[test]
fn files_discarded_in_a_missing_worktree_are_named_before_they_go() {
    let mut fixture = Fixture::new();
    let (destination, admin) = missing_worktree(&mut fixture, |_, _| {});
    let store = admin.join(".cagents-discard-1000");
    let batch = store.join("discard-0123abcd");
    fs::create_dir_all(&batch).unwrap();
    // As one that was stopped before it took anything leaves it.
    fs::write(store.join("lock"), "").unwrap();
    fs::write(batch.join("original-paths"), "").unwrap();
    fs::write(batch.join("pending"), "").unwrap();
    let work = || {
        fixture
            .service
            .recorded_work(&admin, &CancellationToken::new())
            .unwrap()
    };
    assert_eq!(work(), None);
    fs::write(batch.join("0"), "unsaved").unwrap();
    assert_eq!(work(), Some(RecordedWork::Discarded(store.clone())));

    let named = store.to_str().unwrap();
    let refusal = fixture.refusal("foo", &destination);
    assert!(
        refusal.contains("still keeps discarded files kept for Undo"),
        "{refusal}"
    );
    assert!(refusal.contains(named), "{refusal}");
    // Nor do they go unnamed with other work.
    let git_dir = format!("--git-dir={}", admin.display());
    fixture.git(&[git_dir.as_str(), "read-tree", "--empty"]);
    let refusal = fixture.refusal("foo", &destination);
    assert!(refusal.contains("still keeps staged changes"), "{refusal}");
    assert!(refusal.contains("would go too"), "{refusal}");
    assert!(refusal.contains(named), "{refusal}");
    assert_eq!(fs::read_to_string(batch.join("0")).unwrap(), "unsaved");
}

#[test]
fn a_rejected_worktree_recreation_preserves_the_original_journal() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let original = fixture.run(&CancellationToken::new());
    assert_eq!(
        original.state,
        WorktreeOperationState::Created,
        "{original:?}"
    );
    let destination = fixture.request.destination.clone();
    fs::remove_dir_all(&destination).unwrap();

    fixture.resolve(fixture.input("bar"));
    fixture.prepare();
    let another_operation = fixture.request.operation_id;

    let mut recreate = fixture.input("foo");
    recreate.destination = destination.display().to_string();
    fixture.resolve(recreate);
    assert!(fixture.request.replaces_missing);
    let replacement_id = fixture.request.operation_id;

    fixture.request.operation_id = another_operation;
    let rejected = fixture.run(&CancellationToken::new());
    assert_eq!(
        rejected.state,
        WorktreeOperationState::JournalWriteFailed,
        "{rejected:?}"
    );
    assert!(fixture.holds(original.operation_id));
    assert!(fixture.holds(another_operation));
    assert!(!destination.exists());

    fixture.request.operation_id = original.operation_id;
    let replay = fixture.run(&CancellationToken::new());
    assert_eq!(
        replay.state,
        WorktreeOperationState::LeaseConflict,
        "{replay:?}"
    );
    assert!(fixture.holds(original.operation_id));
    assert!(!destination.exists());

    fixture.request.operation_id = replacement_id;
    let recreated = fixture.run(&CancellationToken::new());
    assert_eq!(
        recreated.state,
        WorktreeOperationState::Created,
        "{recreated:?}"
    );
    assert!(!fixture.holds(original.operation_id));
    assert!(fixture.holds(another_operation));
    assert!(destination.join("tracked.txt").is_file());
}

/// Only the creation that made the deleted worktree is released: not one
/// of another repository, nor one whose worktree was moved away from the
/// deleted path and is still live, while one moved and then deleted is.
#[test]
fn a_deletion_releases_only_the_creation_of_the_worktree_it_removed() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let doomed = fixture.run(&CancellationToken::new());
    assert_eq!(doomed.state, WorktreeOperationState::Created, "{doomed:?}");
    let destination = fixture.request.destination.clone();
    fixture.resolve(fixture.input("bar"));
    let moved = fixture.run(&CancellationToken::new());
    assert_eq!(moved.state, WorktreeOperationState::Created, "{moved:?}");
    let moved_from = fixture.request.destination.clone();

    let mut other_repository = fixture.removal(&destination);
    other_repository.common_dir = PathBuf::from("/elsewhere/.git");
    release_deleted_worktree_creations(&fixture.store, &other_repository).unwrap();
    assert!(
        fixture.holds(doomed.operation_id),
        "another repository's deletion released this creation"
    );

    // `bar` is moved outside the app, and another worktree takes its old
    // path. Deleting that one leaves the live `bar`'s identity alone.
    let moved_to = moved_from.with_file_name("moved");
    fixture.git(&[
        "worktree",
        "move",
        moved_from.to_str().unwrap(),
        moved_to.to_str().unwrap(),
    ]);
    fixture.git(&[
        "worktree",
        "add",
        "-b",
        "squatter",
        moved_from.to_str().unwrap(),
    ]);
    let squatter = fixture.removal(&moved_from);
    fixture.git(&["worktree", "remove", moved_from.to_str().unwrap()]);
    release_deleted_worktree_creations(&fixture.store, &squatter).unwrap();
    assert!(
        fixture.holds(moved.operation_id),
        "deleting the worktree at its old path released the live creation"
    );

    let removed = fixture.removal(&destination);
    fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);
    release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
    assert!(!fixture.holds(doomed.operation_id));
    assert!(fixture.holds(moved.operation_id));

    let removed = fixture.removal(&moved_to);
    fixture.git(&["worktree", "remove", moved_to.to_str().unwrap()]);
    release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
    assert!(
        !fixture.holds(moved.operation_id),
        "deleting the moved worktree kept its creation's identity"
    );
}

/// A creation journaled before administrative directories were recorded
/// is the removed worktree's only at the same path on the same branch.
#[test]
fn a_creation_without_its_admin_dir_is_matched_by_path_and_branch() {
    let mut fixture = Fixture::new();
    fixture.resolve(fixture.input("foo"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let destination = fixture.request.destination.clone();
    let mut journal = fixture.journal(report.operation_id);
    let removed = fixture.removal(&destination);
    assert_eq!(journal.admin_dir.as_ref(), Some(&removed.admin_dir));

    journal.admin_dir = None;
    assert!(journal.created(&removed));
    let mut elsewhere = removed.clone();
    elsewhere.admin_dir = PathBuf::from("/nonexistent");
    elsewhere.branch = Some("refs/heads/squatter".into());
    assert!(
        !journal.created(&elsewhere),
        "another branch at the same path was taken for this creation"
    );
}

#[test]
fn creation_from_project_common_directory_keeps_project_identity() {
    let mut fixture = Fixture::new();
    let root = fixture.request.repository.clone();
    let common = root.join(".git");
    let mut input = fixture.input("feature/from-sidebar");
    input.repository = common.clone();
    fixture.resolve(input);
    assert_eq!(fixture.request.repository, common);
    assert_eq!(fixture.request.managed_root, root.join("worktrees"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fs::read_to_string(fixture.request.destination.join("tracked.txt")).unwrap(),
        fs::read_to_string(root.join("tracked.txt")).unwrap(),
    );
}

#[test]
fn managed_directory_can_create_a_sibling_worktree() {
    let mut fixture = Fixture::new();
    let mut input = fixture.input("feature/sibling");
    input.managed_directory = "../managed trees/".into();
    fixture.resolve(input);
    let expected = fixture
        .request
        .repository
        .parent()
        .unwrap()
        .join("managed trees");
    assert_eq!(fixture.request.managed_root, expected);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fs::read_to_string(fixture.request.destination.join("tracked.txt")).unwrap(),
        fs::read_to_string(fixture.request.repository.join("tracked.txt")).unwrap(),
    );
}

#[test]
fn a_new_worktree_uses_the_checked_out_branch_when_nothing_advertises_a_default() {
    let mut fixture = Fixture::new();
    fixture.git(&["switch", "-c", "develop"]);
    fixture.resolve(fixture.input("feature/from-develop"));
    assert!(
        matches!(
            &fixture.request.base,
            BaseRevision::LocalBranch(branch) if branch.as_str() == "develop"
        ),
        "a local branch named main must not win over the checked-out branch: {:?}",
        fixture.request.base
    );

    fixture.git(&["switch", "--detach"]);
    fixture.resolve(fixture.input("feature/from-detached"));
    assert!(
        matches!(&fixture.request.base, BaseRevision::ObjectId(_)),
        "a detached HEAD must not fall back to a guessed branch name: {:?}",
        fixture.request.base
    );
}

#[test]
fn offline_creation_uses_last_fetched_remote_default_and_hides_managed_trees() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["commit", "--allow-empty", "-m", "remote advanced"]);
    let bare = fixture.directory.path().join("bare.git");
    fixture.git(&[
        "clone",
        "--bare",
        remote.request.repository.to_str().unwrap(),
        bare.to_str().unwrap(),
    ]);
    fixture.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    let cached = fixture.git(&["rev-parse", "origin/main"]);
    // An unreachable remote represents both offline and expired-credential
    // operation: the last fetched branch still serves, and it says so.
    fixture.git(&[
        "remote",
        "set-url",
        "origin",
        "/nonexistent/cagents-offline-remote.git",
    ]);
    let mut input = fixture.input("offline/new");
    input.managed_directory.clear();
    fixture.resolve(input);
    assert!(
        matches!(&fixture.request.base, BaseRevision::RemoteRef(reference) if reference == "refs/remotes/origin/main")
    );
    assert_eq!(
        fixture.request.managed_root,
        fixture.request.repository.join(".worktrees")
    );
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "offline/new"]), cached);
    assert!(
        matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
        if warnings.iter().map(|warning| warning.message.as_str()).eq([
            "Couldn't fetch origin/main, so this starts from the copy fetched earlier",
            "Could not check origin for an existing offline/new; created a new local branch",
        ])),
        "{report:?}"
    );
    assert!(fixture.git(&["status", "--porcelain", "-uall"]).is_empty());
}

#[test]
fn a_new_branch_starts_from_what_the_remote_has_now() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    let fetched = fixture.git(&["rev-parse", "origin/main"]);
    remote.git(&["commit", "--allow-empty", "-m", "remote advanced"]);
    let advanced = remote.git(&["rev-parse", "main"]);
    assert_ne!(fetched, advanced);
    fixture.resolve(fixture.input("fresh/new"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "fresh/new"]), advanced);
    assert_ne!(fixture.git(&["rev-parse", "main"]), advanced);
    assert!(
        matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
            if warnings.is_empty()),
        "{report:?}"
    );
}

#[test]
fn plain_name_tracks_an_unfetched_remote_branch_and_reports_an_unreachable_remote() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["switch", "-c", "colleague"]);
    remote.git(&["commit", "--allow-empty", "-m", "colleague work"]);
    // Never fetched: no remote-tracking ref names `colleague`.
    fixture.add_remote("origin", &remote);
    fixture.resolve(fixture.input("colleague"));
    assert!(fixture.request.track, "{:?}", fixture.request);
    assert!(fixture.request.resolution_warnings.is_empty());
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fixture.git(&["rev-parse", "colleague"]),
        remote.git(&["rev-parse", "colleague"])
    );
    assert_eq!(
        fixture.git(&["config", "branch.colleague.remote"]),
        "origin"
    );

    let mut offline = Fixture::new();
    offline.git(&[
        "remote",
        "add",
        "origin",
        "/nonexistent/cagents-offline-remote.git",
    ]);
    let head = offline.git(&["rev-parse", "HEAD"]);
    offline.resolve(offline.input("solo"));
    assert!(!offline.request.track);
    let report = offline.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(offline.git(&["rev-parse", "solo"]), head);
    assert!(
        matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
            if warnings.len() == 1
                && warnings[0].message
                    == "Could not check origin for an existing solo; created a new local branch"),
        "{report:?}"
    );
}

#[test]
fn explicit_remote_creation_follows_force_push_without_overwriting_local_history() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    let base = remote.git(&["rev-parse", "HEAD"]);
    remote.git(&["switch", "-c", "topic"]);
    remote.git(&["commit", "--allow-empty", "-m", "old remote tip"]);
    let bare = fixture.directory.path().join("bare.git");
    fixture.git(&[
        "clone",
        "--bare",
        remote.request.repository.to_str().unwrap(),
        bare.to_str().unwrap(),
    ]);
    fixture.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    fixture.git(&["fetch", "origin"]);
    let old = fixture.git(&["rev-parse", "origin/topic"]);
    remote.git(&["reset", "--hard", &base]);
    remote.git(&["commit", "--allow-empty", "-m", "rewritten remote tip"]);
    remote.git(&["push", "--force", bare.to_str().unwrap(), "topic"]);
    fixture.resolve(fixture.input("origin/topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_ne!(fixture.git(&["rev-parse", "topic"]), old);
    assert_eq!(
        fixture.git(&["rev-parse", "topic"]),
        remote.git(&["rev-parse", "topic"])
    );
    assert_eq!(fixture.git(&["config", "branch.topic.remote"]), "origin");
}

#[test]
fn uncached_remote_branch_fetch_allows_successful_transfers_longer_than_discovery_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    let bare = fixture.directory.path().join("bare.git");
    fixture.git(&[
        "clone",
        "--bare",
        remote.request.repository.to_str().unwrap(),
        bare.to_str().unwrap(),
    ]);
    fixture.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
    let upload_pack = fixture.directory.path().join("slow-upload-pack");
    fs::write(
        &upload_pack,
        "#!/bin/sh\ntouch \"$0.ran\"\nsleep 4\nexec git-upload-pack \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&upload_pack, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.git(&[
        "config",
        "remote.origin.uploadpack",
        upload_pack.to_str().unwrap(),
    ]);
    fixture.resolve(fixture.input("origin/topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(upload_pack.with_file_name("slow-upload-pack.ran").exists());
    assert_eq!(
        fixture.git(&["rev-parse", "topic"]),
        remote.git(&["rev-parse", "topic"])
    );
}

/// The refresh names the one tracking ref the creation reads. A remote
/// whose configuration routes its branches to more than one place must not
/// have those other refs rewritten by a fetch the user never ran.
#[test]
fn remote_branch_refresh_writes_only_the_tracking_ref_it_names() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&[
        "config",
        "--add",
        "remote.origin.fetch",
        "+refs/heads/*:refs/remotes/mirror/*",
    ]);
    fixture.resolve(fixture.input("origin/topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fixture.git(&["rev-parse", "refs/remotes/origin/topic"]),
        remote.git(&["rev-parse", "topic"])
    );
    assert_eq!(
        fixture.git(&[
            "for-each-ref",
            "--format=%(refname)",
            "refs/remotes/mirror/"
        ]),
        ""
    );
}

#[test]
fn unavailable_remote_branch_refresh_falls_back_to_cached_ref_with_warning() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    let cached = fixture.git(&["rev-parse", "origin/topic"]);
    fixture.git(&[
        "remote",
        "set-url",
        "origin",
        "/nonexistent/cagents-offline-remote.git",
    ]);
    fixture.resolve(fixture.input("origin/topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(
        report
            .detail
            .contains("using cached refs/remotes/origin/topic"),
        "{report:?}"
    );
    assert_eq!(fixture.git(&["rev-parse", "topic"]), cached);
    assert!(
        matches!(&report.outcome, Some(WorktreeCreationOutcome::Created {warnings, ..})
            if warnings.len() == 1
                && warnings[0].message
                    == "Couldn't fetch origin/topic, so this starts from the copy fetched earlier")
    );
}

#[test]
fn cached_remote_resolution_preserves_configured_remote_names_containing_slashes() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    fixture.add_remote("team/nested", &remote);
    fixture.git(&["fetch", "team/nested"]);
    fixture.resolve(fixture.input("topic"));
    assert!(
        matches!(&fixture.request.base, BaseRevision::RemoteRef(reference) if reference == "refs/remotes/team/nested/topic")
    );
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::Created
    );
    assert_eq!(
        fixture.git(&["config", "branch.topic.remote"]),
        "team/nested"
    );
    // The created local `topic` now takes precedence over the shorthand,
    // so name the remote explicitly: its slash must not split it as
    // remote `team`, branch `nested/topic`.
    let mut input = fixture.input("from-cached-topic");
    input.base = "team/nested/topic".into();
    fixture.resolve(input);
    assert!(
        matches!(&fixture.request.base, BaseRevision::RemoteRef(reference) if reference == "refs/remotes/team/nested/topic")
    );
}

#[test]
fn explicit_tag_base_resolves_to_its_commit_without_remote_lookup() {
    let mut fixture = Fixture::new();
    let original = fixture.git(&["rev-parse", "HEAD"]);
    fixture.git(&["tag", "-a", "v1", "-m", "release"]);
    fixture.git(&["commit", "--allow-empty", "-m", "later work"]);
    let mut input = fixture.input("from-tag");
    input.base = "v1".into();
    fixture.resolve(input);
    assert!(matches!(&fixture.request.base, BaseRevision::ObjectId(oid) if oid == &original));
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::Created
    );
    assert_eq!(fixture.git(&["rev-parse", "from-tag"]), original);
}

#[test]
fn qualified_remote_bases_keep_their_namespace_and_missing_cache_policy() {
    struct RecordingFetch(Arc<std::sync::atomic::AtomicUsize>);
    impl ProcessExecutor for RecordingFetch {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            if command.arguments.iter().any(|argument| argument == "fetch") {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            SystemProcessExecutor.execute(command, token)
        }
    }

    for cached in [true, false] {
        let mut fixture = Fixture::new();
        let original = fixture.git(&["rev-parse", "HEAD"]);
        fixture.git(&["commit", "--allow-empty", "-m", "decoy"]);
        let decoy = fixture.git(&["rev-parse", "HEAD"]);
        assert_ne!(original, decoy);
        let unavailable = fixture.directory.path().join("unavailable.git");
        fixture.git(&["remote", "add", "origin", unavailable.to_str().unwrap()]);
        for reference in [
            "refs/tags/refs/remotes/origin/topic",
            "refs/heads/refs/remotes/origin/topic",
            "refs/tags/refs/remotes/unconfigured/topic",
            "refs/heads/refs/remotes/unconfigured/topic",
        ] {
            fixture.git(&["update-ref", reference, &decoy]);
        }
        if cached {
            fixture.git(&["update-ref", "refs/remotes/origin/topic", &original]);
        }
        let repository = fixture.request.repository.clone();
        let index = fs::read(repository.join(".git/index")).unwrap();
        let tracked = fs::read(repository.join("tracked.txt")).unwrap();
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let service = RepositoryService::new("git", Arc::new(RecordingFetch(fetches.clone())));
        let cancellation = CancellationToken::new();
        let mut input = fixture.input("from-qualified-remote");
        input.base = "refs/remotes/origin/topic".into();
        fixture.request = service
            .resolve_worktree_request(&input, &cancellation)
            .unwrap();
        assert_eq!(
            fixture.request.base,
            BaseRevision::remote_ref("refs/remotes/origin/topic").unwrap(),
            "qualified remote identity must survive both tag and local-branch decoys"
        );
        assert!(!fixture.request.track);
        let (sender, _) = async_channel::bounded(8);
        let report = service.create_worktree_journaled(
            &fixture.store,
            &fixture.request,
            7,
            &cancellation,
            &sender,
        );
        if cached {
            assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
            assert_eq!(
                fixture.git(&["rev-parse", "from-qualified-remote"]),
                original
            );
            assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
        } else {
            assert_eq!(
                report.state,
                WorktreeOperationState::NotCreated,
                "{report:?}"
            );
            assert!(matches!(
                report.outcome,
                Some(WorktreeCreationOutcome::NotCreated { .. })
            ));
            assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(!fixture.request.destination.exists());
            assert_eq!(
                fixture.git(&[
                    "for-each-ref",
                    "--format=%(refname)",
                    "refs/heads/from-qualified-remote"
                ]),
                ""
            );
            let recovered = service
                .rehydrate_worktree_operations(&fixture.store)
                .unwrap();
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].state, WorktreeOperationState::NotCreated);
            assert_eq!(
                recovered[0].request.as_ref().unwrap().base,
                fixture.request.base
            );
        }
        let mut unknown = fixture.input("from-unconfigured");
        unknown.base = "refs/remotes/unconfigured/topic".into();
        assert!(matches!(
            service.resolve_worktree_request(&unknown, &cancellation),
            Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
        ));
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), decoy);
        assert_eq!(fs::read(repository.join(".git/index")).unwrap(), index);
        assert_eq!(fs::read(repository.join("tracked.txt")).unwrap(), tracked);
        assert_eq!(
            fixture.git(&[
                "show-ref",
                "--verify",
                "--hash",
                "refs/tags/refs/remotes/origin/topic"
            ]),
            decoy
        );
        assert_eq!(
            fixture.git(&[
                "show-ref",
                "--verify",
                "--hash",
                "refs/heads/refs/remotes/origin/topic"
            ]),
            decoy
        );
    }
}

#[test]
fn qualified_tags_are_exact_and_shorthand_keeps_local_tag_remote_precedence() {
    for annotated in [false, true] {
        let mut fixture = Fixture::new();
        let tagged = fixture.git(&["rev-parse", "HEAD"]);
        if annotated {
            fixture.git(&["tag", "-a", "refs/remotes/origin/topic", "-m", "release"]);
        } else {
            fixture.git(&["tag", "refs/remotes/origin/topic"]);
        }
        fixture.git(&["tag", "origin/topic"]);
        fixture.git(&["commit", "--allow-empty", "-m", "local branch"]);
        let local = fixture.git(&["rev-parse", "HEAD"]);
        assert_ne!(local, tagged);
        let unavailable = fixture.directory.path().join("unavailable.git");
        fixture.git(&["remote", "add", "origin", unavailable.to_str().unwrap()]);
        fixture.git(&["update-ref", "refs/remotes/origin/topic", &local]);
        fixture.git(&["update-ref", "refs/heads/origin/topic", &local]);
        fixture.git(&[
            "update-ref",
            "refs/heads/refs/tags/refs/remotes/origin/topic",
            &local,
        ]);
        let mut input = fixture.input("from-qualified-tag");
        input.base = "refs/tags/refs/remotes/origin/topic".into();
        fixture.resolve(input.clone());
        assert_eq!(
            fixture.request.base,
            BaseRevision::object_id(tagged.clone()).unwrap()
        );
        assert!(!fixture.request.track);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(fixture.git(&["rev-parse", "from-qualified-tag"]), tagged);

        input.input = "shorthand".into();
        input.base = "origin/topic".into();
        let resolve = |input: &WorktreeInput| {
            fixture
                .service
                .resolve_worktree_request(input, &CancellationToken::new())
        };
        assert_eq!(
            resolve(&input).unwrap().base,
            BaseRevision::LocalBranch(ValidatedBranchName::parse("origin/topic").unwrap())
        );
        fixture.git(&["update-ref", "-d", "refs/heads/origin/topic"]);
        assert_eq!(
            resolve(&input).unwrap().base,
            BaseRevision::object_id(tagged.clone()).unwrap()
        );
        fixture.git(&["update-ref", "-d", "refs/tags/origin/topic"]);
        fixture.git(&["update-ref", "refs/tags/refs/tags/origin/topic", &tagged]);
        assert_eq!(
            resolve(&input).unwrap().base,
            BaseRevision::remote_ref("refs/remotes/origin/topic").unwrap()
        );
        input.base = "refs/remotes/origin/topic".into();
        assert_eq!(
            resolve(&input).unwrap().base,
            BaseRevision::remote_ref("refs/remotes/origin/topic").unwrap()
        );

        input.base = "refs/tags/refs/remotes/origin/topic".into();
        fixture.git(&["update-ref", "-d", &input.base]);
        let nested = format!("refs/tags/{}", input.base);
        fixture.git(&["update-ref", &nested, &local]);
        assert!(matches!(
            resolve(&input),
            Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
        ));
        assert_eq!(
            fixture.git(&["show-ref", "--verify", "--hash", &nested]),
            local
        );
        assert_eq!(fixture.git(&["rev-parse", "HEAD"]), local);
        assert!(
            !fixture
                .request
                .repository
                .join("worktrees/shorthand")
                .exists()
        );
    }
}

#[test]
fn intelligent_creation_uses_cached_default_branch_and_keeps_source_changes() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["commit", "--allow-empty", "-m", "remote default advanced"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fs::write(
        fixture.request.repository.join("tracked.txt"),
        "local dirty content",
    )
    .unwrap();
    fixture.resolve(fixture.input("feature/new"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fixture.git(&["rev-parse", "feature/new"]),
        remote.git(&["rev-parse", "main"])
    );
    assert_eq!(
        fs::read_to_string(fixture.request.repository.join("tracked.txt")).unwrap(),
        "local dirty content"
    );
    // A branch named with a slash lives under the directory its prefix
    // names, so `feature/new` is next to `feature/other` rather than
    // beside every other branch with the separator escaped.
    assert_eq!(
        fixture.request.destination,
        fixture.request.repository.join("worktrees/feature/new")
    );
    assert_eq!(
        fixture.git(&[
            "for-each-ref",
            "--format=%(upstream)",
            "refs/heads/feature/new"
        ]),
        ""
    );
}

/// A branch is compared with what it was started from, as long as that shows
/// its own changes best.
#[test]
fn a_new_branch_is_compared_with_what_it_was_started_from() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "release/1.2"]);
    remote.git(&["commit", "--allow-empty", "-m", "main goes on"]);
    remote.git(&["switch", "release/1.2"]);
    remote.git(&["commit", "--allow-empty", "-m", "release fix"]);
    remote.git(&["switch", "main"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["remote", "set-head", "origin", "main"]);
    fixture.git(&["branch", "--track", "release/1.2", "origin/release/1.2"]);
    let mut input = fixture.input("fix/notes");
    input.base = "release/1.2".into();
    fixture.resolve(input);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let worktree = fixture.request.destination.clone();
    let base = || {
        fixture
            .service
            .snapshot(&worktree, &CancellationToken::new())
            .unwrap()
            .comparison_base()
            .unwrap()
            .as_str()
            .to_owned()
    };
    let there = worktree.to_str().unwrap().to_owned();
    assert_eq!(base(), "refs/heads/release/1.2");

    // The remote's copy stands in for a local base that was deleted.
    fixture.git(&["branch", "-D", "release/1.2"]);
    assert_eq!(base(), "refs/remotes/origin/release/1.2");
    fixture.git(&["branch", "--track", "release/1.2", "origin/release/1.2"]);

    // Renaming the branch keeps the note.
    fixture.git(&["branch", "-m", "fix/notes", "fix/release-notes"]);
    assert_eq!(base(), "refs/heads/release/1.2");

    // The release goes on, and only the worktree gets it.
    remote.git(&["switch", "release/1.2"]);
    remote.git(&["commit", "--allow-empty", "-m", "another release fix"]);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["-C", &there, "merge", "--ff-only", "origin/release/1.2"]);
    assert_eq!(base(), "refs/remotes/origin/release/1.2");

    // The release arrives on main and the worktree moves on to that.
    remote.git(&["switch", "main"]);
    remote.git(&["merge", "--no-edit", "release/1.2"]);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["-C", &there, "merge", "--ff-only", "origin/main"]);
    assert_eq!(base(), "refs/remotes/origin/main");

    // A base that is gone leaves the default branch.
    fixture.git(&["branch", "-D", "release/1.2"]);
    fixture.git(&["update-ref", "-d", "refs/remotes/origin/release/1.2"]);
    assert_eq!(base(), "refs/remotes/origin/main");
}

/// Squashing leaves the stacked branch's base with commits `main` never gets.
#[test]
fn a_stacked_branch_moves_on_to_main_once_its_base_was_squashed_there() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["remote", "set-head", "origin", "main"]);
    // Commits a second apart, however fast this runs.
    let commit = |directory: &Path, time: u32, file: &str| {
        fs::write(directory.join(file), file).unwrap();
        for arguments in [vec!["add", file], vec!["commit", "-q", "-m", file]] {
            let status = Command::new("git")
                .arg("-C")
                .arg(directory)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(arguments)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env(
                    "GIT_COMMITTER_DATE",
                    format!("{} +0000", 2_000_000_000 + time),
                )
                .status()
                .unwrap();
            assert!(status.success());
        }
    };
    let repository = fixture.request.repository.clone();
    fixture.git(&["switch", "-c", "beneath", "origin/main"]);
    commit(&repository, 1, "beneath.txt");
    fixture.git(&["switch", "main"]);
    let mut input = fixture.input("stacked");
    input.base = "beneath".into();
    fixture.resolve(input);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    let worktree = fixture.request.destination.clone();
    let base = || {
        fixture
            .service
            .snapshot(&worktree, &CancellationToken::new())
            .unwrap()
            .comparison_base()
            .unwrap()
            .as_str()
            .to_owned()
    };
    commit(&worktree, 2, "stacked.txt");
    assert_eq!(base(), "refs/heads/beneath");

    commit(&remote.request.repository, 3, "beneath.txt");
    commit(&remote.request.repository, 4, "other.txt");
    fixture.git(&["fetch", "origin"]);
    assert_eq!(base(), "refs/heads/beneath");
    let there = worktree.to_str().unwrap();
    fixture.git(&["-C", there, "merge", "--no-edit", "origin/main"]);
    assert_eq!(base(), "refs/remotes/origin/main");
}

/// The default branch needs no note, here or on the remote.
#[test]
fn a_branch_started_from_the_default_branch_is_compared_with_it() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["remote", "set-head", "origin", "main"]);
    // Left by a branch of the same name that lost its ref only.
    fixture.git(&["config", "branch.one.cagents-base", "refs/heads/elsewhere"]);
    for (branch, base) in [
        ("one", "main"),
        ("two", "origin/main"),
        ("three", ""),
        // The remote has it, so it takes no base.
        ("topic", ""),
    ] {
        let mut input = fixture.input(branch);
        input.base = base.into();
        fixture.resolve(input);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        let snapshot = fixture
            .service
            .snapshot(&fixture.request.destination, &CancellationToken::new())
            .unwrap();
        assert_eq!(snapshot.created_base, None, "{branch}");
        assert_eq!(
            snapshot.comparison_base().unwrap().as_str(),
            "refs/remotes/origin/main"
        );
    }
    let config = fs::read_to_string(fixture.request.repository.join(".git/config")).unwrap();
    assert!(!config.contains("cagents-base"), "{config}");
}

#[test]
fn intelligent_creation_keeps_local_branch_without_refreshing_upstream() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["branch", "--track", "topic", "origin/topic"]);
    remote.git(&["switch", "topic"]);
    let cached = fixture.git(&["rev-parse", "topic"]);
    remote.git(&["commit", "--allow-empty", "-m", "new upstream work"]);
    fixture.resolve(fixture.input("topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "topic"]), cached);
    assert_eq!(fixture.git(&["rev-parse", "topic@{upstream}"]), cached);
}

#[test]
fn intelligent_creation_preserves_ahead_branch_and_rejects_divergence() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["branch", "topic"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["switch", "-c", "topic", "--track", "origin/topic"]);
    fixture.git(&["commit", "--allow-empty", "-m", "local work"]);
    let local = fixture.git(&["rev-parse", "topic"]);
    fixture.git(&["switch", "main"]);
    fixture.resolve(fixture.input("topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "topic"]), local);
    fixture.git(&[
        "worktree",
        "remove",
        fixture.request.destination.to_str().unwrap(),
    ]);
    remote.git(&["switch", "topic"]);
    remote.git(&["commit", "--allow-empty", "-m", "different remote work"]);
    fixture.resolve(fixture.input("origin/topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(report.detail.contains("diverged"), "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "topic"]), local);
    assert!(!fixture.request.destination.exists());
}

#[test]
fn intelligent_creation_rejects_checked_out_dirty_branch_without_reset() {
    let mut fixture = Fixture::new();
    fixture.git(&["branch", "topic"]);
    fixture.resolve(fixture.input("topic"));
    // A checkout after resolution must also be caught by the journaled service.
    fixture.git(&["switch", "topic"]);
    let before = fixture.git(&["rev-parse", "topic"]);
    fs::write(
        fixture.request.repository.join("tracked.txt"),
        "unsaved work",
    )
    .unwrap();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(report.detail.contains("already checked out"), "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "topic"]), before);
    assert_eq!(
        fs::read_to_string(fixture.request.repository.join("tracked.txt")).unwrap(),
        "unsaved work"
    );
    assert!(!fixture.request.destination.exists());
}

#[test]
fn intelligent_creation_disambiguates_remotes_before_fetching() {
    let mut fixture = Fixture::new();
    let first = Fixture::new();
    let second = Fixture::new();
    first.git(&["branch", "topic"]);
    second.git(&["branch", "topic"]);
    second.git(&["switch", "topic"]);
    second.git(&["commit", "--allow-empty", "-m", "second remote"]);
    fixture.add_remote("first", &first);
    fixture.add_remote("second", &second);
    fixture.git(&["fetch", "first"]);
    fixture.git(&["fetch", "second"]);
    let error = fixture
        .service
        .resolve_worktree_request(&fixture.input("topic"), &CancellationToken::new())
        .unwrap_err();
    assert!(error.to_string().contains("first/topic"));
    assert!(error.to_string().contains("second/topic"));
    fixture.resolve(fixture.input("second/topic"));
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fixture.git(&["rev-parse", "topic"]),
        second.git(&["rev-parse", "topic"])
    );
    assert_eq!(fixture.git(&["config", "branch.topic.remote"]), "second");
}

#[test]
fn intelligent_creation_accepts_linear_and_safe_managed_path_overrides() {
    let mut fixture = Fixture::new();
    let mut input =
        fixture.input("https://linear.app/team/issue/APP-42/fix-worktree-paths?view=all");
    input.managed_directory = fixture
        .directory
        .path()
        .join("absolute managed")
        .to_str()
        .unwrap()
        .into();
    fixture.resolve(input);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fixture.git(&["rev-parse", "APP-42-fix-worktree-paths"]),
        fixture.git(&["rev-parse", "main"])
    );
    let mut input = fixture.input("APP-43");
    input.destination = "custom destination/ticket".into();
    input.base = "main".into();
    fixture.resolve(input);
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(
        fixture.request.destination,
        fixture.request.repository.join("custom destination/ticket")
    );
    assert_eq!(
        fixture.git(&["rev-parse", "APP-43"]),
        fixture.git(&["rev-parse", "main"])
    );
    // Asking for it again names the worktree there is, not its folder.
    let mut input = fixture.input("APP-43");
    input.destination = "custom destination/ticket".into();
    assert!(matches!(
        fixture
            .service
            .resolve_worktree_request(&input, &CancellationToken::new()),
        Err(RepositoryError::Validation(
            ValidationError::BranchCheckedOut { branch, path, missing: false, .. }
        )) if branch == "APP-43" && path == fixture.request.destination
    ));
    let mut input = fixture.input("APP-44");
    input.destination = fixture.request.destination.to_str().unwrap().into();
    assert!(matches!(
        fixture
            .service
            .resolve_worktree_request(&input, &CancellationToken::new()),
        Err(RepositoryError::Validation(
            ValidationError::DestinationOccupied
        ))
    ));
    input.destination = "../escape".into();
    assert!(
        fixture
            .service
            .resolve_worktree_request(&input, &CancellationToken::new())
            .is_err()
    );
    assert_ne!(
        branch_destination_component("a/b"),
        branch_destination_component("a%2Fb")
    );
    assert_eq!(
        branch_destination_component("developer/team-123-fix"),
        Path::new("developer").join("team-123-fix")
    );
    assert_eq!(
        branch_destination_component("release/v1.2"),
        Path::new("release").join("v1.2")
    );
    assert_eq!(
        branch_destination_component("odd name"),
        PathBuf::from("odd%20name")
    );
    // Git refuses these, and the fallback refuses them again so a
    // destination can never climb out of the managed root.
    assert_eq!(
        branch_destination_component("a//b"),
        PathBuf::from("a%2F%2Fb")
    );
    assert_eq!(
        branch_destination_component("a/../b"),
        PathBuf::from("a%2F%2E%2E%2Fb")
    );
}

#[test]
fn prepared_interruption_rehydrates_not_created_and_retry_needs_fresh_id() {
    let mut fixture = Fixture::new();
    fixture.prepare();
    assert!(!fixture.request.managed_root.exists());
    let reopened = StateStore::open(
        fixture.directory.path().join("state.sqlite"),
        BootId::new("journal-test-boot"),
    )
    .unwrap();
    let reports = fixture
        .service
        .rehydrate_worktree_operations(&reopened)
        .unwrap();
    assert_eq!(reports[0].state, WorktreeOperationState::NotCreated);
    assert!(!fixture.request.managed_root.exists());
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::JournalWriteFailed
    );
    fixture.request.operation_id = OperationId::new();
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
}

#[test]
fn interrupted_base_resolution_requires_quiescence_and_unchanged_branch_identity() {
    for (existing, moved, expected) in [
        (false, false, WorktreeOperationState::NotCreated),
        (true, false, WorktreeOperationState::NotCreated),
        (true, true, WorktreeOperationState::OutcomeUnknown),
    ] {
        let mut fixture = Fixture::new();
        if existing {
            fixture.git(&["branch", "feature"]);
            fixture.request.base = BaseRevision::LocalBranch(fixture.request.branch.clone());
        }
        let (mut journal, payload) = fixture.prepare();
        let lease = worktree_lease(&journal.lease_path, true).unwrap();
        journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
        journal.state = WorktreeOperationState::Running;
        // Fetch intention is durable before base_oid is known.
        journal.effects_started = true;
        journal.persist(&fixture.store, &payload).unwrap();
        if moved {
            fixture.git(&["commit", "--allow-empty", "-m", "concurrent branch work"]);
            fixture.git(&["branch", "-f", "feature", "main"]);
        }
        let branch_tip = fixture.git(&[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/heads/feature",
        ]);
        let report = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{report:?}"
        );
        drop(lease);
        // Other suite cases deliberately pause unrelated forks before exec.
        // Wait for their CLOEXEC references before checking branch evidence.
        fixture
            .service
            .settle_worktree_journal(&mut journal, Duration::from_secs(5));
        assert_eq!(journal.state, expected, "{journal:?}");
        assert_eq!(
            fixture.git(&[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/heads/feature"
            ]),
            branch_tip
        );
        assert!(!fixture.request.managed_root.exists());
    }
}

#[test]
fn active_duplicate_and_stale_payload_cannot_mutate() {
    let fixture = Fixture::new();
    let (mut journal, payload) = fixture.prepare();
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::LeaseConflict
    );
    assert!(!fixture.request.managed_root.exists());
    journal.state = WorktreeOperationState::Running;
    journal.persist(&fixture.store, &payload).unwrap();
    journal.state = WorktreeOperationState::NotCreated;
    assert!(journal.persist(&fixture.store, &payload).is_err());
    assert_eq!(
        fixture
            .store
            .operations_requiring_reconciliation()
            .unwrap()
            .len(),
        1
    );
}

/// Git takes the folder of a checkout that fails away again, and leaves the
/// branch it made for it.
#[test]
fn a_failed_checkout_says_what_it_left_and_can_be_repeated() {
    let mut fixture = Fixture::new();
    let repository = &fixture.request.repository;
    fs::write(
        repository.join(".gitattributes"),
        "tracked.txt filter=need\n",
    )
    .unwrap();
    fixture.git(&["add", ".gitattributes"]);
    fixture.git(&["commit", "-m", "filter"]);
    fixture.git(&["config", "filter.need.required", "true"]);
    fixture.git(&[
        "config",
        "filter.need.smudge",
        "cagents-fixture-missing-tool",
    ]);

    let report = fixture.run(&CancellationToken::new());
    assert_eq!(
        report.state,
        WorktreeOperationState::NotCreated,
        "{report:?}"
    );
    assert!(!fixture.request.destination.exists());
    assert!(
        report
            .detail
            .starts_with("The branch feature was left without a worktree. "),
        "{report:?}"
    );
    assert!(
        report.detail.contains("cagents-fixture-missing-tool"),
        "{report:?}"
    );
    let settled_again = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap()
        .remove(0);
    assert_eq!(settled_again.detail, report.detail);

    fixture.git(&["config", "filter.need.smudge", "cat"]);
    let kept = fixture.git(&["rev-parse", "feature"]);
    fixture.request.operation_id = OperationId::new();
    fixture.request.base = BaseRevision::LocalBranch(fixture.request.branch.clone());
    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert_eq!(fixture.git(&["rev-parse", "feature"]), kept);
}

/// It starts from the copy fetched earlier then, which stops nothing.
#[test]
fn a_failed_fetch_is_not_told_as_why_a_creation_stopped() {
    // Asking the remote for the branch's name may have failed as well.
    for unreachable_before in [false, true] {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        fixture.add_remote("origin", &remote);
        fixture.git(&["fetch", "origin"]);
        fixture.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        let info = fixture.request.repository.join(".git/info");
        fs::create_dir_all(&info).unwrap();
        fs::write(info.join("attributes"), "tracked.txt filter=need\n").unwrap();
        fixture.git(&["config", "filter.need.required", "true"]);
        fixture.git(&[
            "config",
            "filter.need.smudge",
            "cagents-fixture-missing-tool",
        ]);
        let go_offline = |fixture: &Fixture| {
            fixture.git(&[
                "remote",
                "set-url",
                "origin",
                "/nonexistent/cagents-offline-remote.git",
            ]);
        };
        if unreachable_before {
            go_offline(&fixture);
        }
        fixture.resolve(fixture.input("offline/new"));
        go_offline(&fixture);
        assert_eq!(
            fixture.request.resolution_warnings.len(),
            usize::from(unreachable_before)
        );

        let report = fixture.run(&CancellationToken::new());
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert!(
            report.detail.contains("cagents-fixture-missing-tool"),
            "{report:?}"
        );
        assert!(!report.detail.contains("fetch"), "{report:?}");

        // As a crash leaves it, before Git gave a reason.
        let mut journal = fixture.journal(fixture.request.operation_id);
        journal.warnings.pop();
        assert_eq!(
            journal.warnings.len(),
            1 + usize::from(unreachable_before),
            "{journal:?}"
        );
        let unexplained = "The branch offline/new was left without a worktree. \
             Create the worktree again to use that branch.";
        fixture
            .service
            .reconcile_quiescent_worktree_journal(&mut journal);
        assert_eq!(journal.detail, unexplained);

        // As an earlier version wrote it, after what resolving had found.
        let mut fetch = journal.warnings.remove(0);
        fetch.message =
            "Could not refresh refs/remotes/origin/main; created from its last fetched commit"
                .into();
        journal.warnings.push(fetch);
        fixture
            .service
            .reconcile_quiescent_worktree_journal(&mut journal);
        assert_eq!(journal.detail, unexplained);
    }
}

#[test]
fn a_named_snapshot_is_told_as_the_reason_only_with_the_failure_itself() {
    use super::worktree_journal::failure_reason;
    let fixture = Fixture::new();
    let (mut journal, _) = fixture.prepare();
    let warning = |message: &str| {
        process_failure(
            &CommandSpec::new("git"),
            ProcessFailureKind::Io,
            message,
            true,
        )
    };
    let mut exited = warning("git exited with status 128");
    exited.kind = ProcessFailureKind::Exit;
    exited.stderr = b"fatal: it broke.\n".to_vec();
    let saved = warning("Commits it had moved away from are saved in refs/cagents/snapshots/1-a");
    for (failure, text) in [
        (exited, "git: fatal: it broke"),
        (warning("its folder changed."), "its folder changed"),
    ] {
        let both = format!(
            "{text}. Commits it had moved away from are also saved in refs/cagents/snapshots/1-a"
        );
        journal.warnings = vec![warning(&both), failure.clone()];
        assert_eq!(failure_reason(&journal), format!(" ({both})"));
        journal.warnings = vec![saved.clone(), failure.clone()];
        assert_eq!(
            failure_reason(&journal),
            format!(" ({})", failure.reported_detail())
        );
    }
}

/// What a creation left is only its own while nobody has used it.
#[test]
fn a_kept_branch_with_new_work_or_a_worktree_elsewhere_stays_unknown() {
    for moved in [false, true] {
        let fixture = Fixture::new();
        let (journal, lease) = fixture.interrupted_locked_checkout();
        let destination = fixture.request.destination.to_str().unwrap();
        fixture.git(&["worktree", "unlock", destination]);
        if moved {
            let elsewhere = fixture.directory.path().join("elsewhere");
            fixture.git(&["worktree", "move", destination, elsewhere.to_str().unwrap()]);
        } else {
            fixture.git(&["worktree", "remove", destination]);
            fixture.git(&["commit", "--allow-empty", "-m", "new work"]);
            fixture.git(&["branch", "-f", "feature", "main"]);
        }
        let tip = fixture.git(&["rev-parse", "feature"]);
        drop((journal, lease));

        let report = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(
            report.state,
            WorktreeOperationState::OutcomeUnknown,
            "{report:?}"
        );
        assert_eq!(fixture.git(&["rev-parse", "feature"]), tip);
    }
}

#[test]
fn live_lease_and_orphaned_child_prevent_false_not_created() {
    let fixture = Fixture::new();
    let (mut journal, payload) = fixture.prepare();
    let lease = worktree_lease(&journal.lease_path, true).unwrap();
    journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
    journal.state = WorktreeOperationState::Running;
    journal.effects_started = true;
    journal.base_oid = Some("a".repeat(40));
    journal.persist(&fixture.store, &payload).unwrap();
    let mut command = CommandSpec::new("/bin/sh").args(["-c", "read line"]);
    command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
    let mut child_command = command.to_command();
    child_command.stdin(Stdio::piped());
    let mut child = child_command.spawn().unwrap();
    drop(lease);
    let reports = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap();
    assert_eq!(
        reports[0].state,
        WorktreeOperationState::OutcomeUnknown,
        "{}",
        reports[0].detail
    );
    assert!(
        reports[0]
            .detail
            .starts_with("A Git command it started may still be running: "),
        "the child's inherited lease is what stops settlement, not {:?}",
        reports[0].detail
    );
    child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
    assert!(child.wait().unwrap().success());
    let reports = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap();
    // Every branch that leaves the outcome unknown writes its own detail,
    // so a failure here names which one fired rather than only the state.
    assert_eq!(
        reports[0].state,
        WorktreeOperationState::NotCreated,
        "{}",
        reports[0].detail
    );
}

#[test]
fn work_elsewhere_in_the_repository_does_not_hold_up_a_creation() {
    let fixture = Fixture::new();
    let other = fixture.directory.path().join("other");
    fixture.git(&["worktree", "add", "-b", "other", other.to_str().unwrap()]);
    // What Git holds while it checks another worktree out, and while someone
    // commits in the main checkout.
    let git_dir = fixture.request.repository.join(".git");
    let locks = [
        git_dir.join("worktrees/other/index.lock"),
        git_dir.join("index.lock"),
        git_dir.join("refs/heads/other.lock"),
    ];
    for lock in &locks {
        fs::write(lock, b"another Git").unwrap();
    }

    let report = fixture.run(&CancellationToken::new());
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(fixture.request.destination.join("tracked.txt").is_file());
    for lock in &locks {
        assert_eq!(fs::read(lock).unwrap(), b"another Git");
    }
}

#[test]
fn a_lock_on_the_branch_is_unknown_and_never_deleted_or_replayed() {
    let fixture = Fixture::new();
    let (mut journal, payload) = fixture.prepare();
    let lease = worktree_lease(&journal.lease_path, true).unwrap();
    journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
    journal.state = WorktreeOperationState::Running;
    journal.effects_started = true;
    journal.base_oid = Some(fixture.git(&["rev-parse", "HEAD"]));
    journal.persist(&fixture.store, &payload).unwrap();
    drop(lease);
    let lock = journal.common_dir.join("refs/heads/feature.lock");
    fs::write(&lock, b"external writer").unwrap();
    let report = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap()
        .remove(0);
    assert_eq!(report.state, WorktreeOperationState::OutcomeUnknown);
    assert!(
        report
            .detail
            .starts_with("Git is changing the branch feature"),
        "{report:?}"
    );
    assert_eq!(fs::read(lock).unwrap(), b"external writer");
    assert!(!fixture.request.managed_root.exists());
}

#[test]
fn git_success_before_resolution_is_reconciled_after_restart() {
    let fixture = Fixture::new();
    let (mut journal, payload) = fixture.prepare();
    let lease = worktree_lease(&journal.lease_path, true).unwrap();
    journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
    let output = Command::new("git")
        .arg("-C")
        .arg(&fixture.request.repository)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let oid = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    journal.state = WorktreeOperationState::Running;
    journal.effects_started = true;
    journal.base_oid = Some(oid.clone());
    journal.persist(&fixture.store, &payload).unwrap();
    fs::create_dir(&fixture.request.managed_root).unwrap();
    let mut command = fixture
        .service
        .create_worktree_command(&fixture.request, &oid)
        .unwrap();
    command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
    assert!(
        SystemProcessExecutor
            .execute(&command, &CancellationToken::new())
            .unwrap()
            .success
    );
    drop(lease);
    let reopened = StateStore::open(
        fixture.directory.path().join("state.sqlite"),
        BootId::new("journal-test-boot"),
    )
    .unwrap();
    let report = fixture
        .service
        .rehydrate_worktree_operations(&reopened)
        .unwrap()
        .remove(0);
    assert_eq!(report.state, WorktreeOperationState::Created);
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::LeaseConflict
    );
    assert_eq!(
        fixture
            .service
            .rehydrate_worktree_operations(&reopened)
            .unwrap()[0]
            .state,
        WorktreeOperationState::Created
    );
}

#[test]
fn malformed_or_legacy_journal_payload_is_inspectable_without_effects() {
    let fixture = Fixture::new();
    let (_, payload) = fixture.prepare();
    fixture
        .store
        .update_operation(
            fixture.request.operation_id,
            &payload,
            &serde_json::json!({"version": 0}),
            PendingOperationStatus::NeedsReconciliation,
        )
        .unwrap();
    let report = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap()
        .remove(0);
    assert_eq!(report.state, WorktreeOperationState::MalformedPayload);
    assert!(report.request.is_none());
    assert!(!fixture.request.managed_root.exists());
}

#[test]
fn failed_begin_does_not_create_managed_root() {
    let fixture = Fixture::new();
    fixture.store.shutdown().unwrap();
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::JournalWriteFailed
    );
    assert!(!fixture.request.managed_root.exists());
}

#[test]
fn cancelled_before_git_is_reconciled_and_cancellation_is_pushed_once() {
    let fixture = Fixture::new();
    let cancellation = CancellationToken::new();
    let (sender, receiver) = mpsc::channel();
    let _waker = cancellation.register(sender);
    cancellation.cancel();
    cancellation.cancel();
    assert!(matches!(receiver.try_recv(), Ok(WaitEvent::Cancelled)));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let (progress, stages) = async_channel::bounded(8);
    let report = fixture.service.create_worktree_journaled(
        &fixture.store,
        &fixture.request,
        7,
        &cancellation,
        &progress,
    );
    assert_eq!(report.state, WorktreeOperationState::NotCreated);
    let events: Vec<_> = std::iter::from_fn(|| stages.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .all(|event| event.operation_id == report.operation_id && event.generation == 7)
    );
    assert!(
        !events
            .iter()
            .any(|event| event.stage == WorktreeProgressStage::RunningGit)
    );
    assert!(
        events
            .iter()
            .any(|event| event.stage == WorktreeProgressStage::Reconciling)
    );
    assert_eq!(
        events.last().unwrap().stage,
        WorktreeProgressStage::Finished
    );
    assert!(!fixture.request.managed_root.exists());
}

struct CancelAtGit {
    after_exit: bool,
}

impl ProcessExecutor for CancelAtGit {
    fn execute(
        &self,
        command: &CommandSpec,
        token: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let is_creation = command
            .arguments
            .windows(2)
            .any(|pair| pair[0] == "worktree" && pair[1] == "add");
        if is_creation && !self.after_exit {
            token.cancel();
        }
        let result = SystemProcessExecutor.execute(command, token);
        if is_creation && self.after_exit {
            token.cancel();
        }
        result
    }
}

#[derive(Default)]
struct Recorder(std::sync::Mutex<Vec<CommandSpec>>);

impl ProcessExecutor for Recorder {
    fn execute(
        &self,
        command: &CommandSpec,
        token: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.0.lock().unwrap().push(command.clone());
        SystemProcessExecutor.execute(command, token)
    }
}

/// Filters such as Git LFS and the repository's hooks run in the checkout.
#[test]
fn a_checkout_takes_as_long_as_it_needs() {
    let mut fixture = Fixture::new();
    let remote = Fixture::new();
    remote.git(&["switch", "-c", "topic"]);
    fixture.add_remote("origin", &remote);
    fixture.git(&["fetch", "origin"]);
    fixture.git(&["branch", "--track", "topic", "origin/topic"]);
    remote.git(&["commit", "--allow-empty", "-m", "new upstream work"]);

    let recorder = Arc::new(Recorder::default());
    let service = RepositoryService::new("git", Arc::clone(&recorder));
    // A new branch, then one that is here already and behind.
    for name in ["fresh", "origin/topic"] {
        fixture.resolve(fixture.input(name));
        let report = service.create_worktree_journaled(
            &fixture.store,
            &fixture.request,
            7,
            &CancellationToken::new(),
            &(),
        );
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    }
    assert_eq!(
        fixture.git(&["rev-parse", "topic"]),
        remote.git(&["rev-parse", "topic"])
    );

    let commands = recorder.0.lock().unwrap();
    let checkouts: Vec<_> = commands
        .iter()
        .filter(|command| {
            command
                .arguments
                .windows(2)
                .any(|pair| pair[0] == "worktree" && pair[1] == "add")
                || command.arguments.iter().any(|argument| argument == "merge")
        })
        .collect();
    assert_eq!(checkouts.len(), 3, "{checkouts:?}");
    for checkout in &checkouts {
        assert_eq!(checkout.timeout, None, "{checkout:?}");
    }
    // Git's own maintenance would go on after the merge, and hold the lease
    // that says whether the creation is over.
    for setting in ["maintenance.auto=false", "gc.auto=0"] {
        assert!(
            checkouts[2]
                .arguments
                .windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == setting),
            "{:?}",
            checkouts[2]
        );
    }
}

#[test]
fn cancel_at_git_and_after_exit_both_reconcile_instead_of_promising_rollback() {
    for (after_exit, expected) in [
        (false, WorktreeOperationState::NotCreated),
        (true, WorktreeOperationState::Created),
    ] {
        let fixture = Fixture::new();
        let service = RepositoryService::new("git", Arc::new(CancelAtGit { after_exit }));
        let (sender, _) = async_channel::bounded(8);
        let report = service.create_worktree_journaled(
            &fixture.store,
            &fixture.request,
            7,
            &CancellationToken::new(),
            &sender,
        );
        assert_eq!(report.state, expected);
        assert_eq!(
            service
                .rehydrate_worktree_operations(&fixture.store)
                .unwrap()[0]
                .state,
            expected
        );
    }
}
#[test]
fn a_partial_branch_is_never_a_retryable_not_created() {
    let fixture = Fixture::new();
    fixture.prepare();
    let output = Command::new("git")
        .arg("-C")
        .arg(&fixture.request.repository)
        .args(["branch", "feature"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report = fixture
        .service
        .rehydrate_worktree_operations(&fixture.store)
        .unwrap()
        .remove(0);
    assert_eq!(report.state, WorktreeOperationState::OutcomeUnknown);
    assert_eq!(
        fixture.run(&CancellationToken::new()).state,
        WorktreeOperationState::LeaseConflict
    );
}

#[test]
fn concurrent_store_connections_only_accept_one_identity_lease() {
    let fixture = Fixture::new();
    let journal = fixture
        .service
        .prepare_worktree_journal(&fixture.request, 7, &CancellationToken::new())
        .unwrap();
    let second = StateStore::open(
        fixture.directory.path().join("state.sqlite"),
        BootId::new("journal-test-boot"),
    )
    .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let submit = |store: &StateStore, mut journal: WorktreeJournal| {
        journal.request.operation_id = OperationId::new();
        journal.lease_path = journal.common_dir.join(format!(
            "cagents-operation-{}.lease",
            journal.request.operation_id
        ));
        let operation = PendingOperation {
            id: journal.request.operation_id,
            entity_kind: "worktree_creation".into(),
            entity_id: journal_identity(&journal.common_dir, &journal.request),
            action: "create".into(),
            base_generation: 7,
            payload: serde_json::to_value(journal).unwrap(),
            status: PendingOperationStatus::Pending,
            created_at_unix_ms: 1,
            updated_at_unix_ms: 1,
        };
        barrier.wait();
        store.begin_operation(&operation).is_ok()
    };
    let accepted = thread::scope(|scope| {
        let first = scope.spawn(|| submit(&fixture.store, journal.clone()));
        let second = scope.spawn(|| submit(&second, journal.clone()));
        usize::from(first.join().unwrap()) + usize::from(second.join().unwrap())
    });
    assert_eq!(accepted, 1);
    assert!(!fixture.request.managed_root.exists());
}

/// Runs the creation and cancels it once Git is in its checkout hook, when the
/// files are there.
fn run_cancelled_in_its_checkout_hook(fixture: &Fixture) -> WorktreeOperationReport {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let marker = fixture.directory.path().join("hook-running");
    let name = std::ffi::CString::new(marker.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: name is NUL-terminated and belongs to this isolated test fixture.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let ready = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&marker)
        .unwrap();
    fs::create_dir_all(fixture.request.repository.join(".git/hooks")).unwrap();
    let hook = fixture.request.repository.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nprintf ready > '{}'\nsleep 30\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    let waiter = thread::spawn(move || {
        let mut descriptor = libc::pollfd {
            fd: ready.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: descriptor points to one initialized entry; ready owns its fd.
        let signalled = unsafe { libc::poll(&mut descriptor, 1, 10_000) };
        cancel.cancel();
        assert!(
            signalled > 0 && descriptor.revents & libc::POLLIN != 0,
            "Git never entered its checkout hook"
        );
    });
    let report = fixture.run(&cancellation);
    waiter.join().unwrap();
    assert!(cancellation.is_cancelled());
    report
}

#[test]
fn cancellation_during_real_git_hook_preserves_reconciled_created_worktree() {
    let fixture = Fixture::new();
    let report = run_cancelled_in_its_checkout_hook(&fixture);
    assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    assert!(
        matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
            if warnings.len() == 1
                && warnings[0].message
                    == "It was cancelled when its files were complete, so a hook that sets it up may not have finished"),
        "{report:?}"
    );
    assert_eq!(
        fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()[0]
            .state,
        WorktreeOperationState::Created
    );
}

/// A hook may start a watcher or a server and leave it running.
#[test]
fn what_a_hook_leaves_running_neither_holds_the_creation_nor_is_stopped() {
    use std::os::unix::fs::PermissionsExt;
    // One that then fails has still left a complete worktree.
    for status in [0, 1] {
        let fixture = Fixture::new();
        let go = fixture.directory.path().join("go");
        let survived = fixture.directory.path().join("survived");
        fs::create_dir_all(fixture.request.repository.join(".git/hooks")).unwrap();
        let hook = fixture.request.repository.join(".git/hooks/post-checkout");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\n(tries=0\nwhile [ ! -e '{}' ] && [ $tries -lt 1200 ]; do\n\
             sleep 0.05\ntries=$((tries + 1))\ndone\n\
             echo built\necho built >&2\n: > '{}') &\nexit {status}\n",
                go.display(),
                survived.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();

        let report = fixture.run(&CancellationToken::new());
        assert!(!survived.exists(), "the creation waited for it");
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(
            matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
            if warnings.len() == status),
            "{report:?}"
        );
        let listed = fixture.git(&["worktree", "list", "--porcelain"]);
        assert!(!listed.contains("locked"), "{listed}");

        fs::write(&go, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !survived.exists() {
            assert!(Instant::now() < deadline, "the creation stopped it");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

struct FailCreationFollowup {
    unlock: bool,
}

impl ProcessExecutor for FailCreationFollowup {
    fn execute(
        &self,
        command: &CommandSpec,
        token: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let fail = if self.unlock {
            command
                .arguments
                .windows(2)
                .any(|pair| pair[0] == "worktree" && pair[1] == "unlock")
        } else {
            command
                .arguments
                .iter()
                .any(|arg| arg.as_encoded_bytes().starts_with(b"--set-upstream-to="))
        };
        if fail {
            return Err(process_failure(
                command,
                ProcessFailureKind::Spawn,
                "injected followup failure",
                false,
            ));
        }
        SystemProcessExecutor.execute(command, token)
    }
}

#[test]
fn created_followup_failures_remain_durable_visible_warnings() {
    for unlock in [false, true] {
        let mut fixture = Fixture::new();
        fixture.request.track = true;
        let service = RepositoryService::new("git", Arc::new(FailCreationFollowup { unlock }));
        let (sender, _) = async_channel::bounded(8);
        let report = service.create_worktree_journaled(
            &fixture.store,
            &fixture.request,
            7,
            &CancellationToken::new(),
            &sender,
        );
        assert_eq!(report.state, WorktreeOperationState::Created);
        let Some(WorktreeCreationOutcome::Created { worktree, warnings }) = &report.outcome else {
            panic!("missing created outcome");
        };
        assert_eq!(worktree.lock.locked, unlock);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.message == "injected followup failure")
        );
        let restored = service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(restored.outcome, report.outcome);
    }
}

#[test]
fn incomplete_checkout_and_replaced_destination_never_rehydrate_created() {
    for replace_destination in [false, true] {
        let fixture = Fixture::new();
        let (mut journal, payload) = fixture.prepare();
        let lease = worktree_lease(&journal.lease_path, true).unwrap();
        journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
        journal.state = WorktreeOperationState::Running;
        journal.effects_started = true;
        let output = Command::new("git")
            .arg("-C")
            .arg(&fixture.request.repository)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let oid = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        journal.base_oid = Some(oid.clone());
        journal.persist(&fixture.store, &payload).unwrap();
        fs::create_dir(&fixture.request.managed_root).unwrap();
        let mut command = fixture
            .service
            .create_worktree_command(&fixture.request, &oid)
            .unwrap();
        if !replace_destination {
            let add = command
                .arguments
                .iter()
                .position(|arg| arg == "add")
                .unwrap();
            command.arguments.insert(add + 1, "--no-checkout".into());
        }
        command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
        assert!(
            SystemProcessExecutor
                .execute(&command, &CancellationToken::new())
                .unwrap()
                .success
        );
        if replace_destination {
            fs::rename(
                &fixture.request.destination,
                fixture.directory.path().join("original"),
            )
            .unwrap();
            fs::create_dir(&fixture.request.destination).unwrap();
            fs::write(
                fixture.request.destination.join(".git"),
                format!("gitdir: {}\n", journal.common_dir.display()),
            )
            .unwrap();
        }
        drop(lease);
        let report = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(report.state, WorktreeOperationState::OutcomeUnknown);
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::LeaseConflict
        );
    }
}

#[test]
fn child_lease_outlives_owner_but_not_an_unrelated_pre_exec_fork() {
    use std::os::unix::{net::UnixStream, process::CommandExt};
    let fixture = Fixture::new();
    let (journal, _) = fixture.prepare();
    let lease = worktree_lease(&journal.lease_path, true).unwrap();
    let mut intended = CommandSpec::new("/bin/sh").args(["-c", "read line"]);
    intended.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
    let mut intended_command = intended.to_command();
    intended_command.stdin(Stdio::piped());
    let mut intended_child = intended_command.spawn().unwrap();
    let (ready_write, mut ready_read) = UnixStream::pair().unwrap();
    let (gate_read, mut gate_write) = UnixStream::pair().unwrap();
    let mut unrelated = Command::new("true");
    // SAFETY: only async-signal-safe read/write on live inherited fds.
    unsafe {
        unrelated.pre_exec(move || {
            let byte = [1_u8];
            if libc::write(ready_write.as_raw_fd(), byte.as_ptr().cast(), 1) != 1 {
                return Err(io::Error::last_os_error());
            }
            let mut released = [0_u8];
            if libc::read(gate_read.as_raw_fd(), released.as_mut_ptr().cast(), 1) != 1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let unrelated_child = thread::spawn(move || unrelated.status().unwrap());
    ready_read.read_exact(&mut [0_u8]).unwrap();
    drop(lease);
    let while_intended_lives = worktree_lease(&journal.lease_path, false);
    intended_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"exit\n")
        .unwrap();
    let intended_status = intended_child.wait().unwrap();
    // Keep the unrelated child paused until after this acquisition.
    let after_intended_exits = worktree_lease(&journal.lease_path, false);
    gate_write.write_all(&[1]).unwrap();
    assert!(unrelated_child.join().unwrap().success());
    assert!(intended_status.success());
    assert_eq!(
        while_intended_lives.unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(after_intended_exits.is_ok(), "{after_intended_exits:?}");
}
