use super::*;

struct PinnedDirectories {
    roots: [fs_safety::Root; 3],
    files: [Arc<fs::File>; 3],
    protection_files: Vec<Arc<fs::File>>,
}

impl PinnedDirectories {
    fn open(plan: &CheckoutEvidence) -> Result<Self, String> {
        let identities = [&plan.worktree, &plan.git_dir, &plan.common_dir];
        let mut roots = Vec::new();
        let mut files = Vec::new();
        for identity in identities {
            let root = fs_safety::Root::open(&identity.path).map_err(|error| error.to_string())?;
            let metadata = root.metadata().map_err(|error| error.to_string())?;
            if (metadata.dev(), metadata.ino()) != (identity.device, identity.inode) {
                return Err(
                    "The selected directory was replaced; refresh the checkout confirmation".into(),
                );
            }
            files.push(Arc::new(
                root.retained_directory()
                    .map_err(|error| error.to_string())?,
            ));
            roots.push(root);
        }
        Ok(Self {
            roots: roots.try_into().unwrap(),
            files: files.try_into().unwrap(),
            protection_files: Vec::new(),
        })
    }

    /// A path that reaches retained directory `index` itself, which Git and
    /// the transaction script enter. Commands inherit the descriptor at the
    /// same number, so Linux names it, and a pathname swapped since cannot
    /// redirect them.
    #[cfg(target_os = "linux")]
    fn path(&self, index: usize) -> Result<PathBuf, String> {
        Ok(PathBuf::from(format!(
            "/proc/self/fd/{}",
            self.files[index].as_raw_fd()
        )))
    }

    /// A path that reaches retained directory `index` itself, which Git and
    /// the transaction script enter.
    ///
    /// Darwin cannot name a descriptor's directory, so this is where the
    /// directory is now, confirmed to still reach it. Unlike a descriptor path
    /// it can be redirected after this check, so on Darwin no Git command is
    /// bound to the confirmed directories as on Linux: a process of this user
    /// that swaps one in that window can point a fetch or read at another
    /// repository. Each command takes a freshly checked name, and the
    /// transaction script verifies every identity again before it commits.
    #[cfg(target_os = "macos")]
    fn path(&self, index: usize) -> Result<PathBuf, String> {
        crate::fs_safety::reaching_path(&self.files[index]).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                "A selected directory moved or was replaced; refresh the checkout confirmation"
                    .into()
            } else {
                error.to_string()
            }
        })
    }

    /// Where retained directory `index` is now, as a name for people.
    fn location(&self, index: usize) -> io::Result<PathBuf> {
        let descriptor = self.files[index].as_raw_fd();
        #[cfg(target_os = "linux")]
        {
            fs::read_link(format!("/proc/self/fd/{descriptor}"))
        }
        #[cfg(target_os = "macos")]
        {
            crate::fs_safety::descriptor_path(descriptor)
        }
    }

    fn check(&self, plan: &CheckoutEvidence) -> Result<(), String> {
        for (index, identity) in [&plan.worktree, &plan.git_dir, &plan.common_dir]
            .into_iter()
            .enumerate()
        {
            if DirectoryIdentity::read(&identity.path)? != *identity {
                return Err(
                    "A selected directory moved or was replaced; refresh the checkout confirmation"
                        .into(),
                );
            }
            let held = self.roots[index]
                .metadata()
                .map_err(|error| error.to_string())?;
            if (held.dev(), held.ino()) != (identity.device, identity.inode) {
                return Err("The retained checkout identity changed".into());
            }
        }
        Ok(())
    }

    fn command<E: ProcessExecutor>(
        &self,
        service: &RepositoryService<E>,
        read: bool,
    ) -> Result<CommandSpec, String> {
        let [worktree, git_dir, common_dir] = [self.path(0)?, self.path(1)?, self.path(2)?];
        let arguments = [
            OsString::from(format!("--git-dir={}", git_dir.display())),
            OsString::from(format!("--work-tree={}", worktree.display())),
        ];
        let mut command = (if read {
            service.git_read(&worktree, arguments)
        } else {
            service.git_mutation(&worktree, arguments)
        })
        .env("GIT_COMMON_DIR", common_dir);
        for file in self.files.iter().chain(&self.protection_files) {
            command = command
                .inherit_file(file.clone())
                .map_err(|error| error.to_string())?;
        }
        Ok(command)
    }
}

/// Build a Git lock below an already-open administrative directory. Names in
/// `.git` are not trusted to remain beneath it through a second path lookup.
pub(super) fn lock_at(root: &fs_safety::Root, relative: &Path) -> Result<GitFileLock, String> {
    let (parent, mut name) = match fs_safety::open_parent_beneath(root, relative) {
        Ok(parent) => parent,
        Err(error) if error.is_not_found() && relative.starts_with("refs/heads") => {
            // Packed branches need not have any loose-ref parent directory.
            // Build only the validated branch namespace, one retained parent
            // at a time, never following a symlink or replacing an entry.
            let mut current = root.try_clone().map_err(|error| error.to_string())?;
            let directory = relative.parent().ok_or("Branch reference has no parent")?;
            for component in directory.components() {
                let std::path::Component::Normal(name) = component else {
                    return Err("Invalid branch reference namespace".into());
                };
                let child = Path::new(name).join(".cagents-parent-probe");
                match fs_safety::open_parent_beneath(&current, &child) {
                    Ok((next, _)) => current = next,
                    Err(error) if error.is_not_found() => {
                        use std::os::unix::ffi::OsStrExt;
                        let name = std::ffi::CString::new(name.as_bytes())
                            .map_err(|error| error.to_string())?;
                        let held = current
                            .retained_directory()
                            .map_err(|error| error.to_string())?;
                        // SAFETY: held owns the parent descriptor, name is one
                        // validated NUL-terminated component; mode respects
                        // the caller's umask, like an ordinary Git directory.
                        if unsafe { libc::mkdirat(held.as_raw_fd(), name.as_ptr(), 0o777) } != 0 {
                            let error = io::Error::last_os_error();
                            if error.kind() != io::ErrorKind::AlreadyExists {
                                return Err(error.to_string());
                            }
                        }
                        current = fs_safety::open_parent_beneath(&current, &child)
                            .map_err(|error| error.to_string())?
                            .0;
                    }
                    Err(error) => return Err(error.to_string()),
                }
            }
            let name = relative
                .file_name()
                .ok_or("Branch reference has no name")?
                .to_owned();
            (current, name)
        }
        Err(error) => return Err(error.to_string()),
    };
    name.push(".lock");
    let (file, temporary) =
        fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
    if let Err(error) = fs_safety::rename_new_within(&parent, &temporary, &name) {
        let _ = fs_safety::unlink_within(&parent, &temporary);
        return Err(format!(
            "Git operation is busy; the existing {} was preserved: {error}",
            Path::new(&name).display()
        ));
    }
    let version = GitFileLock::version(&file.metadata().map_err(|error| error.to_string())?);
    Ok(GitFileLock {
        parent,
        name,
        file,
        version,
        active: true,
    })
}

/// How long an operation waits for what its commands left running. Past this
/// it is a program that means to stay, such as one a hook started on purpose
/// or Git's credential cache, which can live for hours.
const LEFTOVER_WAIT: Duration = Duration::from_secs(10);

#[cfg(test)]
thread_local! {
    pub(super) static LEFTOVER_WAIT_IN_TEST: std::cell::Cell<Duration> = const { std::cell::Cell::new(LEFTOVER_WAIT) };
    pub(super) static RECONCILIATION_TEST_HOOK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> = const { std::cell::RefCell::new(None) };
}

fn test_phase(_phase: &str) {
    #[cfg(test)]
    RECONCILIATION_TEST_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(_phase);
        }
    });
}

fn leftover_wait() -> Duration {
    #[cfg(test)]
    return LEFTOVER_WAIT_IN_TEST.get();
    #[cfg(not(test))]
    LEFTOVER_WAIT
}

fn unchanged_source(
    source: &fs::File,
    original: &fs::Metadata,
    root: &fs_safety::Root,
) -> Result<(), String> {
    let named = fs_safety::metadata_beneath(root, Path::new("config"))
        .map_err(|error| error.to_string())?;
    if GitFileLock::version(&source.metadata().map_err(|error| error.to_string())?)
        != GitFileLock::version(original)
        || GitFileLock::version(&named) != GitFileLock::version(original)
    {
        return Err("Clone configuration changed during tracking repair; it was preserved".into());
    }
    Ok(())
}

fn repair_tracking<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    plan: &CheckoutEvidence,
    pinned: &PinnedDirectories,
    private: &Path,
    cancellation: &CancellationToken,
    changed: &mut bool,
) -> Result<(), String> {
    // Status reads suppress optional index locks. Every native writer must
    // acquire at least one of these before changing the confirmed branch,
    // checkout, or clone-local configuration.
    let _head = lock_at(&pinned.roots[1], Path::new("HEAD"))?;
    let _branch = lock_at(&pinned.roots[2], Path::new(&plan.request.branch.full_ref()))?;
    let _index = lock_at(&pinned.roots[1], Path::new("index"))?;
    let mut config = lock_at(&pinned.roots[2], Path::new("config"))?;
    pinned.check(plan)?;
    if service
        .recheck_existing_pr_checkout(&plan.request, plan.disposition, cancellation)
        .map_err(|error| error.to_string())?
        != *plan
    {
        return Err(
            "The checkout or its configuration changed after confirmation; refresh it".into(),
        );
    }
    let mut source = fs_safety::open_beneath(&pinned.roots[2], Path::new("config"))
        .map_err(|error| error.to_string())?;
    let original = source.metadata().map_err(|error| error.to_string())?;
    if !original.is_file() || original.nlink() != 1 {
        return Err("The clone-local configuration is not a single regular file; reconcile its upstream explicitly".into());
    }
    test_phase("after_source_metadata");
    let bytes =
        fs_safety::read_bounded(&mut source, CONFIG_LIMIT).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err("Clone configuration is too large; it was preserved".into());
    }
    // Freeze metadata beside the captured bytes inside the private0700
    // operation directory. The externally named config.lock stays0600.
    // Never copy live source ACL/ownership after validating this snapshot.
    let metadata_snapshot =
        fs::File::create(private.join("config.metadata")).map_err(|error| error.to_string())?;
    metadata_snapshot
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;
    fs_safety::copy_ownership(&source, &metadata_snapshot).map_err(|error| error.to_string())?;
    fs_safety::copy_access_acl(&source, &metadata_snapshot).map_err(|error| error.to_string())?;
    let uncopied = fs_safety::copy_extended_attributes(&source, &metadata_snapshot);
    if !uncopied.is_empty() {
        return Err(format!(
            "Configuration metadata could not be captured: {}",
            uncopied[0]
        ));
    }
    test_phase("before_source_validation");
    unchanged_source(&source, &original, &pinned.roots[2])?;
    metadata_snapshot
        .set_permissions(original.permissions())
        .map_err(|error| error.to_string())?;
    let staged = private.join("config.staged");
    fs::write(&staged, bytes).map_err(|error| error.to_string())?;
    for (key, value) in [
        (
            format!("branch.{}.remote", plan.request.branch.as_str()),
            plan.request.remote.clone(),
        ),
        (
            format!("branch.{}.merge", plan.request.branch.as_str()),
            plan.request.head_branch.full_ref(),
        ),
    ] {
        let command = pinned.command(service, false)?.args([
            OsString::from("config"),
            "--file".into(),
            staged.as_os_str().to_owned(),
            "--add".into(),
            key.into(),
            value.into(),
        ]);
        service
            .run_checked(&command, cancellation)
            .map_err(|error| error.reported_detail())?;
    }
    let mut staged = fs::File::open(&staged).map_err(|error| error.to_string())?;
    let bytes =
        fs_safety::read_bounded(&mut staged, CONFIG_LIMIT).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > CONFIG_LIMIT {
        return Err("Updated clone configuration is too large; the original was preserved".into());
    }
    config.check()?;
    // Recheck the source before making the lock visible under its old mode.
    // All transferred metadata comes from the coherent private snapshot.
    unchanged_source(&source, &original, &pinned.roots[2])?;
    fs_safety::copy_ownership(&metadata_snapshot, &config.file)
        .map_err(|error| error.to_string())?;
    fs_safety::copy_access_acl(&metadata_snapshot, &config.file)
        .map_err(|error| error.to_string())?;
    let uncopied = fs_safety::copy_extended_attributes(&metadata_snapshot, &config.file);
    if !uncopied.is_empty() {
        return Err(format!(
            "Configuration metadata could not be preserved: {}",
            uncopied[0]
        ));
    }
    config
        .file
        .set_permissions(original.permissions())
        .map_err(|error| error.to_string())?;
    config
        .file
        .write_all(&bytes)
        .and_then(|()| config.file.sync_all())
        .map_err(|error| error.to_string())?;
    // Only this operation wrote the retained lock. Adopt its new version,
    // then verify both the held fd and its directory entry before publishing.
    config.version =
        GitFileLock::version(&config.file.metadata().map_err(|error| error.to_string())?);
    config.check()?;
    pinned.check(plan)?;
    unchanged_source(&source, &original, &pinned.roots[2])?;
    if service
        .recheck_existing_pr_checkout(&plan.request, plan.disposition, cancellation)
        .map_err(|error| error.to_string())?
        != *plan
    {
        return Err(
            "The checkout or effective configuration changed before publication; refresh it".into(),
        );
    }
    *changed = true;
    fs_safety::rename_within(&config.parent, &config.name, OsStr::new("config"))
        .map_err(|error| error.to_string())?;
    config.active = false;
    fs_safety::sync_directory(&config.parent).map_err(|error| {
        format!("Tracking was published, but configuration durability is unknown: {error}")
    })
}

fn transaction<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    plan: &CheckoutEvidence,
    pinned: &PinnedDirectories,
    private: &Path,
    lease: &Arc<fs::File>,
    probe: bool,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    pinned.check(plan)?;
    let git_path = |path: &str| -> Result<PathBuf, String> {
        let command = pinned.command(service, true)?.args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            path,
        ]);
        let output = service
            .run_checked(&command, cancellation)
            .map_err(|error| error.reported_detail())?;
        parse_path_line(&output.stdout, "reference_hook").map_err(|error| error.to_string())
    };
    // Git won't resolve a path below a `core.hooksPath` that is no directory,
    // such as the `/dev/null` that turns hooks off. Nor will it name an empty
    // one, below which it does find the path.
    let previous = git_path("hooks/reference-transaction")
        .or_else(|_| git_path("hooks").map(|hooks| hooks.join("reference-transaction")))?;
    let hook = private.join("reference-transaction");
    if !hook.exists() {
        fs::write(&hook, include_bytes!("transaction.sh")).map_err(|error| error.to_string())?;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
        fs::write(
            private.join("submodule-status"),
            include_bytes!("submodule_status.sh"),
        )
        .map_err(|error| error.to_string())?;
        fs::write(
            private.join("check-submodule-paths"),
            include_bytes!("submodule_paths.sh"),
        )
        .map_err(|error| error.to_string())?;
        fs::write(
            private.join("check-new-paths"),
            include_bytes!("check_new_paths.sh"),
        )
        .map_err(|error| error.to_string())?;
        fs::write(
            private.join("check-retyped-paths"),
            include_bytes!("check_retyped_paths.sh"),
        )
        .map_err(|error| error.to_string())?;
    }
    fs::write(private.join("config-expected"), &plan.config).map_err(|error| error.to_string())?;
    if probe && private.join("probe").exists() {
        fs::remove_file(private.join("probe")).map_err(|error| error.to_string())?;
    }
    let zero = "0".repeat(plan.current_head.as_str().len());
    let new = if probe {
        plan.current_head.as_str()
    } else {
        plan.request.expected_head.as_str()
    };
    let update_remote = !probe && plan.request.tracking == PrCheckoutTracking::RemoteBranch;
    let remote_ref = format!(
        "refs/remotes/{}/{}",
        plan.request.remote,
        plan.request.head_branch.as_str()
    );
    let remote_old = plan
        .remote_tracking
        .as_ref()
        .map_or(zero.as_str(), Oid::as_str);
    let mut input = format!("start\nupdate HEAD {new} {}\n", plan.current_head.as_str());
    if update_remote {
        input.push_str(&format!(
            "option no-deref\nupdate {remote_ref} {new} {remote_old}\n"
        ));
    }
    input.push_str(if probe {
        "prepare\nabort\n"
    } else {
        "prepare\ncommit\n"
    });
    let mut hooks = OsString::from("core.hooksPath=");
    hooks.push(private);
    let original = std::env::var_os("GIT_CONFIG_PARAMETERS").unwrap_or_default();
    let mut policy_config = original.clone();
    if !policy_config.is_empty() {
        policy_config.push(" ");
    }
    policy_config.push("'core.fsmonitor=false'");
    let command = pinned
        .command(service, false)?
        .args([
            OsString::from("-c"),
            hooks,
            "update-ref".into(),
            "--stdin".into(),
        ])
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env(
            "CAGENTS_PR_GIT",
            complete_inventory::resolved_git_executable(&service.git)?,
        )
        .env("CAGENTS_PR_PRIVATE", private)
        .env("CAGENTS_PR_SUBMODULE_HELPERS", private)
        .env("CAGENTS_PR_MODE", if probe { "probe" } else { "effect" })
        .env("CAGENTS_PR_WORKTREE", &plan.worktree.path)
        .env("CAGENTS_PR_GITDIR", &plan.git_dir.path)
        .env("CAGENTS_PR_COMMON", &plan.common_dir.path)
        .env("CAGENTS_PR_WORKTREE_FD", pinned.path(0)?)
        .env("CAGENTS_PR_GITDIR_FD", pinned.path(1)?)
        .env("CAGENTS_PR_COMMON_FD", pinned.path(2)?)
        .env(
            "CAGENTS_PR_WORKTREE_ID",
            format!("{}:{}", plan.worktree.device, plan.worktree.inode),
        )
        .env(
            "CAGENTS_PR_GITDIR_ID",
            format!("{}:{}", plan.git_dir.device, plan.git_dir.inode),
        )
        .env(
            "CAGENTS_PR_COMMON_ID",
            format!("{}:{}", plan.common_dir.device, plan.common_dir.inode),
        )
        .env("CAGENTS_PR_BRANCH", plan.request.branch.full_ref())
        .env(
            "CAGENTS_PR_EXPECTED_UPSTREAM",
            if plan.tracking.remote.is_empty() {
                String::new()
            } else {
                format!(
                    "refs/remotes/{}/{}",
                    plan.request.remote,
                    plan.request.head_branch.as_str()
                )
            },
        )
        .env("CAGENTS_PR_OLD", plan.current_head.as_str())
        .env("CAGENTS_PR_NEW", new)
        .env("CAGENTS_PR_REMOTE_REF", remote_ref)
        .env(
            "CAGENTS_PR_UPDATE_REMOTE",
            if update_remote { "1" } else { "0" },
        )
        .env("CAGENTS_PR_REMOTE_OLD", remote_old)
        .env("CAGENTS_PR_PREVIOUS_HOOK", previous)
        .env("CAGENTS_PR_ORIGINAL_CONFIG", original)
        .env("CAGENTS_PR_PREVIOUS_CONFIG", policy_config)
        .stdin(input.into_bytes())
        .inherit_file(lease.clone())
        .map_err(|error| error.to_string())?;
    let result = service
        .run_checked(&command, cancellation)
        .map_err(hook_refusal);
    drop(command);
    result?;
    if fs::read(private.join(if probe { "probe" } else { "effect-prepared" }))
        .map_err(|error| error.to_string())?
        != b"prepared"
    {
        return Err("Git did not retain its prepared transaction proof; inspect the retained checkout operation".into());
    }
    if !probe
        && (fs::read(private.join("ref-committed")).map_err(|error| error.to_string())?
            != b"committed"
            || private.join("policy-failed").exists())
    {
        return Err(
            "The reference transaction or repository policy did not settle successfully".into(),
        );
    }
    Ok(())
}

/// Why a transaction failed. When its hook refuses, Git's own line says only
/// that it did, below what the hook said about why.
fn hook_refusal(mut failure: ProcessFailure) -> String {
    let said = String::from_utf8_lossy(&failure.stderr)
        .lines()
        .take_while(|line| !(line.starts_with("fatal:") && line.contains("aborted by")))
        .collect::<Vec<_>>()
        .join("\n");
    if !said.trim().is_empty() {
        failure.stderr = said.into_bytes();
    }
    failure.reported_detail()
}

/// Runs `transaction` with a token that `cancellation` cancels only until the
/// transaction begins to change the checkout. Its script and this decide which
/// came first by creating the same directory, so a checkout that has begun is
/// never cut short, and a cancelled one never begins.
fn until_effects(
    cancellation: &CancellationToken,
    private: &Path,
    transaction: impl FnOnce(&CancellationToken) -> Result<(), String>,
) -> Result<(), String> {
    let stop = CancellationToken::default();
    let (wake, woken) = std::sync::mpsc::sync_channel(1);
    std::thread::scope(|scope| {
        let stop = &stop;
        // Holds the only sender, so dropping it ends the watch.
        let watched = cancellation.register_signal(wake);
        std::thread::Builder::new()
            .name("checkout-cancel".into())
            .spawn_scoped(scope, move || {
                while !cancellation.is_cancelled() {
                    if woken.recv().is_err() {
                        return;
                    }
                }
                if fs::create_dir(private.join("decided")).is_ok() {
                    stop.cancel();
                }
            })
            .map_err(|error| error.to_string())?;
        let result = transaction(stop);
        drop(watched);
        result
    })
}

/// How long removing what a cancelled checkout fetched may take, repository
/// policy included.
const DISCARD_WITHIN: Duration = Duration::from_secs(10);

/// Removes the reference a cancelled checkout fetched the pull request into,
/// if it got that far.
fn discard_fetched<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    pinned: &PinnedDirectories,
    private_ref: &str,
) -> Result<(), String> {
    let settling = CancellationToken::default();
    let listed =
        pinned
            .command(service, true)?
            .args(["for-each-ref", "--format=%(refname)", private_ref]);
    let listed = service
        .run_checked(&listed, &settling)
        .map_err(|error| error.reported_detail())?;
    if !listed.stdout.is_empty() {
        let delete = pinned
            .command(service, false)?
            .args(["update-ref", "-d", private_ref])
            .timeout(DISCARD_WITHIN);
        service
            .run_checked(&delete, &settling)
            .map_err(|error| error.reported_detail())?;
    }
    // A fetch that ended before it wrote the reference leaves its directory.
    if let (Ok(common), Some(directory)) = (pinned.path(2), Path::new(private_ref).parent()) {
        let _ = fs::remove_dir(common.join(directory));
    }
    Ok(())
}

/// What became of the operation's lease once its own commands had returned.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeaseSettlement {
    Free,
    /// Something held it for a while after them.
    Released,
    /// Something they started holds it still.
    Held,
}

/// Waits at most `patience` for every holder to close the original flock
/// description. Cancellation requests do not mean detached children exited.
/// A flock cannot attribute the holder: an unrelated fork can inherit this
/// CLOEXEC descriptor until exec. Unknown holders still require a refusal, so
/// waiting longer could never turn into a success.
fn settle_lease(observer: &fs::File, patience: Duration) -> LeaseSettlement {
    let deadline = Instant::now() + patience;
    let mut observed_holder = false;
    loop {
        // SAFETY: observer is an independent, owned open description of the
        // original lease inode, retained before any subprocess can replace it.
        if unsafe { libc::flock(observer.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return if observed_holder {
                LeaseSettlement::Released
            } else {
                LeaseSettlement::Free
            };
        }
        if !observed_holder {
            test_phase("retained_lease_observed");
            observed_holder = true;
        }
        // It is left running, and keeps the worktree from being removed: it
        // inherited the protection's locks along with this lease.
        if Instant::now() >= deadline {
            return LeaseSettlement::Held;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn fetch_captured_head<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    plan: &CheckoutEvidence,
    pinned: &PinnedDirectories,
    private: &Path,
    private_ref: &str,
    lease: &Arc<fs::File>,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let count = match std::env::var_os("GIT_CONFIG_COUNT") {
        None => 0,
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse::<u32>().ok())
            .ok_or("Git environment configuration count is invalid")?,
    };
    if count >= i32::MAX as u32 {
        return Err("Git environment configuration count cannot be extended safely".into());
    }
    let alias = format!("cagents-pr-fetch-{}", Uuid::new_v4().simple());
    let endpoint = plan
        .remote
        .fetch_url
        .as_ref()
        .ok_or("PR remote has no fetch URL")?;
    let source = if plan.request.head_branch_deleted {
        plan.request.expected_head.as_str().to_owned()
    } else {
        plan.request.head_branch.full_ref()
    };
    // A synthetic remote carries the captured RAW endpoint in environment
    // configuration. Git applies its usual URL rewrite once, while neither a
    // credential-bearing URL nor a rewritten secret enters process argv.
    let fetch = pinned
        .command(service, false)?
        .args([
            OsString::from("fetch"),
            "--quiet".into(),
            "--no-tags".into(),
            "--no-recurse-submodules".into(),
            "--no-write-fetch-head".into(),
            // It would outlive this command and hold the operation's lease.
            "--no-auto-maintenance".into(),
            "--refmap=".into(),
            "--end-of-options".into(),
            alias.clone().into(),
            format!("+{source}:{private_ref}").into(),
        ])
        .env("GIT_CONFIG_COUNT", (count + 1).to_string())
        .env(
            format!("GIT_CONFIG_KEY_{count}"),
            format!("remote.{alias}.url"),
        )
        .env(format!("GIT_CONFIG_VALUE_{count}"), endpoint)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .inherit_file(lease.clone())
        .map_err(|error| error.to_string())?;
    // Generic repository failure logging includes both argv and stderr.
    // Transport stderr may repeat credentials even with a safe alias, so
    // capture it privately and return only typed status metadata to the UI.
    let outcome = service.executor.execute(&fetch, cancellation);
    drop(fetch);
    let (stdout, stderr, detail) = match outcome {
        Ok(output) if output.success => return Ok(()),
        Ok(output) => (
            output.stdout,
            output.stderr,
            format!(
                "Fetching the reviewed PR head failed (status {:?}, signal {:?})",
                output.exit_code, output.signal
            ),
        ),
        Err(failure) => (
            failure.stdout,
            failure.stderr,
            format!(
                "Fetching the reviewed PR head failed ({:?}, status {:?}, signal {:?})",
                failure.kind, failure.exit_code, failure.signal
            ),
        ),
    };
    fs::write(private.join("fetch.stdout"), stdout)
        .map_err(|_| "Private fetch diagnostics could not be retained".to_owned())?;
    fs::write(private.join("fetch.stderr"), stderr)
        .map_err(|_| "Private fetch diagnostics could not be retained".to_owned())?;
    Err(format!(
        "{detail}; transport diagnostics are retained in the private operation directory"
    ))
}

pub(super) fn reconcile<E: ProcessExecutor>(
    service: &RepositoryService<E>,
    confirmed: &ExistingPrCheckoutPlan,
    cancellation: &CancellationToken,
) -> Result<VerifiedPrCheckout, PrCheckoutFailure> {
    let refuse = |detail: String| PrCheckoutFailure::refused(confirmed.path(), detail);
    let plan = &service
        .recheck_existing_pr_checkout(confirmed.request(), confirmed.disposition(), cancellation)
        .map_err(|failure| {
            if cancellation.is_cancelled() {
                PrCheckoutFailure::cancelled(confirmed.path(), false)
            } else {
                failure
            }
        })?;
    if plan.plan().map_err(refuse)? != *confirmed {
        return Err(refuse(
            "The checkout changed after confirmation; refresh and review its new state".into(),
        ));
    }
    let mut pinned = PinnedDirectories::open(plan).map_err(refuse)?;
    pinned.check(plan).map_err(refuse)?;
    let verified = || VerifiedPrCheckout {
        disposition: plan.disposition,
        path: plan.path().to_owned(),
        branch: plan.request.branch.clone(),
        head: if matches!(
            plan.disposition,
            PrCheckoutDisposition::OpenPreservingLocal
                | PrCheckoutDisposition::RepairTrackingPreservingLocal
        ) {
            plan.current_head.clone()
        } else {
            plan.request.expected_head.clone()
        },
        upstream: (plan.request.tracking == PrCheckoutTracking::RemoteBranch).then(|| {
            format!(
                "refs/remotes/{}/{}",
                plan.request.remote,
                plan.request.head_branch.as_str()
            )
        }),
    };
    let _protection = crate::worktree_cleanup::protect_operation(plan.path())
        .map_err(|error| refuse(error.to_string()))?;
    pinned.protection_files = _protection
        .retained_child_files()
        .map_err(|error| refuse(error.to_string()))?;
    let private = tempfile::Builder::new()
        .prefix("cagents-pr-checkout-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(pinned.path(2).map_err(refuse)?)
        .map_err(|error| refuse(error.to_string()))?;
    let private_name = private
        .path()
        .file_name()
        .ok_or_else(|| refuse("Checkout operation has no directory name".into()))?
        .to_owned();
    let lease_path = private.path().join("lease");
    let lease = Arc::new(
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&lease_path)
            .map_err(|error| refuse(error.to_string()))?,
    );
    fs::set_permissions(&lease_path, fs::Permissions::from_mode(0o600))
        .map_err(|error| refuse(error.to_string()))?;
    let lease_observer = fs::File::open(&lease_path).map_err(|error| refuse(error.to_string()))?;
    // SAFETY: this live owned descriptor retains the operation's flock.
    if unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(refuse(io::Error::last_os_error().to_string()));
    }
    let private_ref = format!("refs/cagents/pr-checkout/{}/head", Uuid::new_v4());
    let mut changed = false;
    let mut expected_final = plan.clone();
    // For what follows the first change, which a cancel no longer stops.
    let settling = CancellationToken::default();
    let mut attempt = (|| -> Result<(), String> {
        // Effect-free capability proof: no repository policy or checkout runs.
        transaction(
            service,
            plan,
            &pinned,
            private.path(),
            &lease,
            true,
            cancellation,
        )?;
        if matches!(
            plan.disposition,
            PrCheckoutDisposition::AlreadyCurrent | PrCheckoutDisposition::OpenPreservingLocal
        ) {
            return Ok(());
        }
        if plan.disposition == PrCheckoutDisposition::RepairTrackingPreservingLocal {
            repair_tracking(
                service,
                plan,
                &pinned,
                private.path(),
                cancellation,
                &mut changed,
            )?;
            let current = service
                .recheck_existing_pr_checkout(&plan.request, plan.disposition, &settling)
                .map_err(|error| error.to_string())?;
            if current.disposition != PrCheckoutDisposition::OpenPreservingLocal
                || current.worktree != plan.worktree
                || current.git_dir != plan.git_dir
                || current.common_dir != plan.common_dir
                || current.current_head != plan.current_head
                || current.remote != plan.remote
                || current.remote_tracking != plan.remote_tracking
                || current.dirty != plan.dirty
            {
                return Err("The local checkout changed during tracking-only repair; inspect the retained operation before opening".into());
            }
            transaction(
                service,
                &current,
                &pinned,
                private.path(),
                &lease,
                true,
                &settling,
            )?;
            expected_final = current;
            return Ok(());
        }
        fetch_captured_head(
            service,
            plan,
            &pinned,
            private.path(),
            &private_ref,
            &lease,
            cancellation,
        )?;
        let head = pinned.command(service, true)?.args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &private_ref,
        ]);
        let head = service
            .run_checked(&head, cancellation)
            .map_err(|error| error.reported_detail())?;
        if parse_utf8_line(&head.stdout, "fetched_pr_head").map_err(|error| error.to_string())?
            != plan.request.expected_head.as_str()
        {
            return Err(
                "The fetched pull-request head changed; wait for the review to update before checking it out"
                    .into(),
            );
        }
        pinned.check(plan)?;
        if service
            .recheck_existing_pr_checkout(&plan.request, plan.disposition, cancellation)
            .map_err(|error| error.to_string())?
            != *plan
        {
            return Err(
                "The checkout or its configuration changed during fetch; refresh it".into(),
            );
        }
        if plan.current_head != plan.request.expected_head {
            let ancestor = pinned
                .command(service, true)?
                .args([
                    "merge-base",
                    "--is-ancestor",
                    plan.current_head.as_str(),
                    plan.request.expected_head.as_str(),
                ])
                .env("GIT_NO_REPLACE_OBJECTS", "1");
            service.run_checked(&ancestor, cancellation).map_err(|_| {
                "The local PR branch is ahead or diverged; its commits were preserved".to_owned()
            })?;
        }
        let repair = matches!(
            plan.disposition,
            PrCheckoutDisposition::RepairTracking | PrCheckoutDisposition::FastForwardAndRepair
        );
        if repair {
            repair_tracking(
                service,
                plan,
                &pinned,
                private.path(),
                cancellation,
                &mut changed,
            )?;
        }
        let settled = service
            .recheck_existing_pr_checkout(
                &plan.request,
                plan.disposition,
                if changed { &settling } else { cancellation },
            )
            .map_err(|error| error.to_string())?;
        // Repair intentionally changes only tracking configuration. Every
        // physical identity and the exact original commit must still match.
        if settled.worktree != plan.worktree
            || settled.git_dir != plan.git_dir
            || settled.common_dir != plan.common_dir
            || settled.current_head != plan.current_head
            || settled.remote != plan.remote
            || settled.remote_tracking != plan.remote_tracking
            || settled.dirty != plan.dirty
        {
            return Err("The checkout changed while its upstream was configured; inspect the retained operation".into());
        }
        let update = |cancellation: &CancellationToken| {
            transaction(
                service,
                &settled,
                &pinned,
                private.path(),
                &lease,
                false,
                cancellation,
            )
        };
        if changed {
            update(&settling)?;
        } else {
            until_effects(cancellation, private.path(), update)?;
        }
        changed = true;
        // Cleanup is also a Git mutation that can invoke repository policy.
        // Keep its descendants inside the operation lease and perform final
        // checkout verification only after it has settled.
        let cleanup = pinned
            .command(service, false)?
            .args([
                "update-ref",
                "-d",
                &private_ref,
                plan.request.expected_head.as_str(),
            ])
            .inherit_file(lease.clone())
            .map_err(|error| error.to_string())?;
        service.run_checked(&cleanup, &settling).map_err(|error| {
            format!("Checkout updated, but private-ref cleanup was refused: {error}")
        })?;
        drop(cleanup);
        let current = service
            .recheck_existing_pr_checkout(&plan.request, plan.disposition, &settling)
            .map_err(|error| error.to_string())?;
        pinned.check(plan)?;
        if current.disposition != PrCheckoutDisposition::AlreadyCurrent
            || current.worktree != plan.worktree
            || current.git_dir != plan.git_dir
            || current.common_dir != plan.common_dir
            || current.dirty != plan.dirty
        {
            return Err("The checkout changed before its final verification".into());
        }
        // Bind final effective tracking and HEAD inside a fresh effect-free
        // native reference transaction, while its HEAD/branch locks are held.
        transaction(
            service,
            &current,
            &pinned,
            private.path(),
            &lease,
            true,
            &settling,
        )?;
        expected_final = current;
        Ok(())
    })();
    let retained_directory = pinned
        .location(2)
        .unwrap_or_else(|_| plan.common_dir.path.clone())
        .join(private_name);
    drop(lease);
    test_phase("before_lease_observation");
    let settlement = settle_lease(&lease_observer, leftover_wait());
    let state = || -> String {
        match service.recheck_existing_pr_checkout(
            &plan.request,
            plan.disposition,
            &CancellationToken::default(),
        ) {
            Ok(current) => format!(
                "Current branch {} at {}; upstream state {:?}",
                current.request.branch.as_str(),
                current.current_head,
                current.disposition
            ),
            Err(error) => format!("Current checkout could not be verified: {error}"),
        }
    };
    let effects = changed
        || private.path().join("checkout-started").exists()
        || private.path().join("ref-committed").exists();
    // Decided by the commands' own result. None of them had begun to change
    // the checkout, and what they started is no reason to call it unknown.
    if !effects
        && cancellation.is_cancelled()
        && let Err(detail) = attempt
    {
        match discard_fetched(service, &pinned, &private_ref) {
            Ok(()) => {
                return Err(PrCheckoutFailure::cancelled(
                    plan.path(),
                    settlement == LeaseSettlement::Held,
                ));
            }
            Err(error) => {
                attempt = Err(format!(
                    "{}. What it had fetched could not be removed: {error}",
                    detail.trim_end_matches('.')
                ));
            }
        }
    }
    let attempt = match settlement {
        LeaseSettlement::Free => attempt,
        LeaseSettlement::Released => attempt.and(Err("The operation lease remained held after its command and has now been released. Its holder could not be identified; a policy or Git descendant, or an unrelated child before exec, may have inherited it. Refresh and inspect the checkout before continuing".to_owned())),
        LeaseSettlement::Held => {
            const LEFT_RUNNING: &str = "Something this checkout started is still running, such as a program left by a Git hook or Git's credential cache. It was not stopped, and may still change the worktree. Refresh and inspect the checkout before continuing";
            Err(match attempt {
                Ok(()) => LEFT_RUNNING.to_owned(),
                Err(detail) => format!("{}. {LEFT_RUNNING}", detail.trim_end_matches('.')),
            })
        }
    };
    if let Err(detail) = attempt {
        let current = state();
        let detail = format!(
            "{}. {current}. Operation evidence: {}",
            detail.trim_end_matches('.'),
            retained_directory.display()
        );
        let _retained_path = private.keep();
        return Err(PrCheckoutFailure {
            kind: if effects || settlement != LeaseSettlement::Free {
                PrCheckoutFailureKind::PartialOrUnknown
            } else {
                PrCheckoutFailureKind::Refused
            },
            detail,
            path: plan.path().to_owned(),
            retained_ref: Some(private_ref),
        });
    }
    // The prior native proof may precede the last owned policy child's
    // effects. Reached only once all inherited leases have truly retired,
    // including children that exited before the first observer flock.
    let final_state = service.recheck_existing_pr_checkout(
        &plan.request,
        plan.disposition,
        &CancellationToken::default(),
    );
    if !matches!(&final_state, Ok(current) if current == &expected_final) {
        let detail = match final_state {
            Ok(_) => "The checkout changed after its last policy hook; refresh it before opening"
                .to_owned(),
            Err(error) => {
                format!("The checkout could not be verified after its last policy hook: {error}")
            }
        };
        let detail = format!(
            "{detail}. Operation evidence: {}",
            retained_directory.display()
        );
        let _retained_path = private.keep();
        return Err(PrCheckoutFailure {
            kind: PrCheckoutFailureKind::PartialOrUnknown,
            detail,
            path: plan.path().to_owned(),
            retained_ref: Some(private_ref),
        });
    }
    if let Err(detail) = pinned.check(plan) {
        let detail = format!(
            "{detail}. {}. Operation evidence: {}",
            state(),
            retained_directory.display()
        );
        let _retained_path = private.keep();
        return Err(PrCheckoutFailure {
            kind: PrCheckoutFailureKind::PartialOrUnknown,
            detail,
            path: plan.path().to_owned(),
            retained_ref: Some(private_ref),
        });
    }
    Ok(verified())
}
