//! Reviewed PR identity carried through the existing creation journal.
use super::*;
use crate::github::{GitHubRepoKey, remote_repository_key};

/// Immutable consent for a new PR checkout. It does not authorize opening an
/// existing, different local commit or changing the selected PR source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrWorktreeCreationConsent {
    head_repository: GitHubRepoKey,
    head_branch: ValidatedBranchName,
    expected_head: Oid,
    remote: String,
    track: bool,
    /// The branch is gone from GitHub, so the reviewed commit itself is
    /// fetched and the new branch has no upstream.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    head_branch_deleted: bool,
}

impl PrWorktreeCreationConsent {
    pub fn new(
        head_repository: GitHubRepoKey,
        head_branch: ValidatedBranchName,
        expected_head: Oid,
        remote: String,
        track: bool,
    ) -> Result<Self, ValidationError> {
        let consent = Self {
            head_repository,
            head_branch,
            expected_head,
            remote,
            track,
            head_branch_deleted: false,
        };
        consent.validate()?;
        Ok(consent)
    }

    /// Consent for a pull request whose branch no longer exists on GitHub.
    pub fn of_deleted_branch(
        head_repository: GitHubRepoKey,
        head_branch: ValidatedBranchName,
        expected_head: Oid,
        remote: String,
    ) -> Result<Self, ValidationError> {
        Ok(Self {
            head_branch_deleted: true,
            ..Self::new(head_repository, head_branch, expected_head, remote, false)?
        })
    }

    pub fn head_repository(&self) -> &GitHubRepoKey {
        &self.head_repository
    }
    pub fn head_branch(&self) -> &ValidatedBranchName {
        &self.head_branch
    }
    pub fn expected_head(&self) -> &Oid {
        &self.expected_head
    }
    pub fn remote(&self) -> &str {
        &self.remote
    }
    pub fn tracks_remote(&self) -> bool {
        self.track
    }

    fn remote_ref(&self) -> String {
        format!("refs/remotes/{}/{}", self.remote, self.head_branch.as_str())
    }

    fn validate(&self) -> Result<(), ValidationError> {
        Oid::parse_object(self.expected_head.as_str())?;
        ValidatedBranchName::parse(self.head_branch.as_str())?;
        BaseRevision::remote_ref(self.remote_ref())?;
        if self.track && self.head_branch_deleted {
            return Err(ValidationError::InvalidBase(
                "A branch deleted from GitHub can't be the new branch's upstream".into(),
            ));
        }
        if self.remote.starts_with('-') || self.remote.starts_with('/') || self.remote.contains(':')
        {
            return Err(ValidationError::InvalidRemote(self.remote.clone()));
        }
        GitHubRepoKey::new(
            &self.head_repository.host,
            self.head_repository.port,
            &self.head_repository.owner,
            &self.head_repository.name,
        )
        .map_err(|error| ValidationError::InvalidBase(error.to_string()))?;
        Ok(())
    }

    pub(super) fn validate_request(
        &self,
        request: &CreateWorktreeRequest,
    ) -> Result<(), ValidationError> {
        self.validate()?;
        let matches = if self.track {
            matches!(&request.base, BaseRevision::RemoteRef(reference) if reference == &self.remote_ref())
        } else {
            matches!(&request.base, BaseRevision::ObjectId(oid) if oid == self.expected_head.as_str())
                || matches!(&request.base, BaseRevision::LocalBranch(branch) if branch == &request.branch)
        };
        if request.track != self.track || !matches {
            return Err(ValidationError::InvalidBase(
                "The selected base or tracking differs from the reviewed PR checkout".into(),
            ));
        }
        Ok(())
    }
}

fn branch_holds_other_commits(branch: &ValidatedBranchName) -> RepositoryError {
    ValidationError::InvalidBranch(format!(
        "The existing local branch {} has commits that this pull request doesn't, so it was left as it is. Check out the pull request again to get it on a separate local branch",
        branch.as_str()
    ))
    .into()
}

impl WorktreeJournal {
    pub(super) fn valid_pr_checkout_evidence(&self) -> bool {
        self.pr_checkout.as_ref().is_none_or(|consent| {
            consent.validate_request(&self.request).is_ok()
                && self.base_oid.as_deref().is_none_or(|oid| oid == consent.expected_head.as_str())
                && (self.state != WorktreeOperationState::Created
                    || (self.base_oid.as_deref() == Some(consent.expected_head.as_str())
                        && matches!(&self.outcome, Some(WorktreeCreationOutcome::Created {worktree, ..})
                            if worktree.head_oid.as_deref() == Some(consent.expected_head.as_str()))))
        })
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Resolve the original PR draft without turning a matching unmounted
    /// read-only branch into an ordinary base-override error. The worker still
    /// requires its exact original commit before accepting any Git effect.
    pub fn resolve_worktree_request_for_pr(
        &self,
        input: &WorktreeInput,
        consent: &PrWorktreeCreationConsent,
        cancellation: &CancellationToken,
    ) -> Result<CreateWorktreeRequest, RepositoryError> {
        consent.validate()?;
        let mut input = input.clone();
        if !consent.track {
            if input.base.trim() != consent.expected_head.as_str() {
                return Err(ValidationError::InvalidBase(
                    "The read-only PR base changed; prepare checkout again".into(),
                )
                .into());
            }
            input.base.clear();
        }
        let mut request = self.resolve_worktree_request(&input, cancellation)?;
        if !consent.track && !request.track {
            let existing = self.resolve_optional_ref(
                &request.repository,
                &request.branch.full_ref(),
                cancellation,
            )?;
            request.base = if existing.as_ref() == Some(&consent.expected_head) {
                BaseRevision::LocalBranch(request.branch.clone())
            } else {
                // A branch that is behind this commit is moved forward to it
                // once it has been fetched, and any other is refused then.
                BaseRevision::object_id(consent.expected_head.as_str())?
            };
        }
        consent.validate_request(&request)?;
        Ok(request)
    }

    pub(super) fn validate_pr_creation_tracking(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        settled: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let scope = if settled {
            &request.destination
        } else {
            &request.repository
        };
        self.validate_pr_creation_tracking_at(request, consent, scope, settled, cancellation)
    }

    pub(super) fn validate_pr_creation_tracking_at(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        scope: &Path,
        require_exact: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let read = |key: &str| {
            self.pr_values(scope, key, cancellation)
                .map_err(ValidationError::InvalidBase)
        };
        let remote = read(&format!("branch.{}.remote", request.branch.as_str()))?;
        let merge = read(&format!("branch.{}.merge", request.branch.as_str()))?;
        let absent = remote.is_empty() && merge.is_empty();
        let correct =
            remote == [consent.remote.clone()] && merge == [consent.head_branch.full_ref()];
        if (!consent.track && !absent) || (consent.track && !correct && (require_exact || !absent))
        {
            return Err(ValidationError::InvalidBranch(
                "The local branch tracking differs from the reviewed PR choice; existing configuration was preserved. Reconcile it explicitly before opening".into(),
            ).into());
        }
        Ok(())
    }

    pub(super) fn reviewed_pr_creation_endpoint(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        cancellation: &CancellationToken,
    ) -> Result<String, RepositoryError> {
        self.validate_pr_creation_tracking(request, consent, false, cancellation)?;
        self.reviewed_pr_creation_endpoint_at(request, consent, &request.repository, cancellation)
    }

    pub(super) fn reviewed_pr_creation_endpoint_at(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        scope: &Path,
        cancellation: &CancellationToken,
    ) -> Result<String, RepositoryError> {
        consent.validate_request(request)?;
        self.checked_remote(scope, &consent.remote, cancellation)?;
        let values = self
            .pr_values(
                scope,
                &format!("remote.{}.url", consent.remote),
                cancellation,
            )
            .map_err(ValidationError::InvalidBase)?;
        if values.len() != 1
            || !remote_repository_key(&values[0])
                .is_some_and(|source| source.same_repository(&consent.head_repository))
        {
            return Err(ValidationError::InvalidBase(
                "The PR remote no longer names its reviewed head repository".into(),
            )
            .into());
        }
        if consent.track {
            self.validate_pr_checkout_push_behavior(
                scope,
                &request.branch,
                &consent.head_branch,
                &consent.remote,
                cancellation,
            )
            .map_err(ValidationError::InvalidBase)?;
            let push = self
                .pr_values(
                    scope,
                    &format!("remote.{}.pushurl", consent.remote),
                    cancellation,
                )
                .map_err(ValidationError::InvalidBase)?;
            if push.len() > 1
                || push.first().is_some_and(|url| {
                    !remote_repository_key(url)
                        .is_some_and(|source| source.same_repository(&consent.head_repository))
                })
            {
                return Err(ValidationError::InvalidBase(
                    "The PR remote push destination changed; reconcile it explicitly".into(),
                )
                .into());
            }
        }
        Ok(values[0].clone())
    }

    pub(super) fn fetch_reviewed_pr_creation_head(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let endpoint = self.reviewed_pr_creation_endpoint(request, consent, cancellation)?;
        let count = match std::env::var_os("GIT_CONFIG_COUNT") {
            None => 0,
            Some(value) => value
                .to_str()
                .and_then(|value| value.parse::<u32>().ok())
                .ok_or_else(|| {
                    ValidationError::InvalidBase(
                        "Invalid Git environment configuration count".into(),
                    )
                })?,
        };
        if count >= i32::MAX as u32 {
            return Err(ValidationError::InvalidBase(
                "Git environment configuration count is too large".into(),
            )
            .into());
        }
        let alias = format!("cagents-pr-create-{}", Uuid::new_v4().simple());
        let (source, fetched) = if consent.head_branch_deleted {
            let commit = consent.expected_head.as_str().to_owned();
            (commit.clone(), commit)
        } else {
            let tracking = consent.remote_ref();
            // Forced, as the remote's own refspec is: a rewritten branch
            // replaces the copy of what it was.
            (
                format!("+{}:{tracking}", consent.head_branch.full_ref()),
                tracking,
            )
        };
        // Carry the captured raw endpoint in environment config. Git applies
        // ordinary URL rewrites once; a delayed remote.name.url change cannot
        // redirect this fetch. Credentials never enter argv or failure logs.
        // Like `refresh_base`, it doesn't hand on the operation's lease.
        let command = self
            .git_mutation(
                &request.repository,
                [
                    OsString::from("fetch"),
                    "--quiet".into(),
                    "--no-tags".into(),
                    "--no-recurse-submodules".into(),
                    "--no-write-fetch-head".into(),
                    "--refmap=".into(),
                    "--end-of-options".into(),
                    alias.clone().into(),
                    source.into(),
                ],
            )
            .env("GIT_CONFIG_COUNT", (count + 1).to_string())
            .env(
                format!("GIT_CONFIG_KEY_{count}"),
                format!("remote.{alias}.url"),
            )
            .env(format!("GIT_CONFIG_VALUE_{count}"), endpoint)
            .env("GIT_NO_REPLACE_OBJECTS", "1");
        let output = self.executor.execute(&command, cancellation);
        match output {
            Ok(output) if output.success => {}
            Ok(output) => {
                return Err(ProcessFailure {
                    kind: ProcessFailureKind::Exit,
                    program: self.git.clone(),
                    exit_code: output.exit_code,
                    signal: output.signal,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    started: true,
                    message:
                        "Fetching the reviewed PR source failed; inspect the remote and try again"
                            .into(),
                }
                .into());
            }
            Err(mut failure) => {
                failure.stdout.clear();
                failure.stderr.clear();
                failure.message = "Fetching the reviewed PR source did not complete; refresh and inspect the checkout".into();
                return Err(failure.into());
            }
        }
        let fetched =
            self.resolve_optional_revision(&request.repository, &fetched, cancellation)?;
        if fetched.as_ref() != Some(&consent.expected_head) {
            return Err(ValidationError::InvalidBase(
                "The fetched PR branch differs from the reviewed commit; wait for the review to update and try again. No worktree was created".into(),
            ).into());
        }
        Ok(())
    }

    /// Refuses a local branch, at `existing`, that holds the reviewed commit
    /// and more, which can be seen before anything is fetched.
    pub(super) fn refuse_branch_past_reviewed_head(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        existing: &str,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let head = consent.expected_head.as_str();
        if existing == head {
            return Ok(());
        }
        let past = self.git_read(
            &request.repository,
            ["merge-base", "--is-ancestor", head, existing],
        );
        // Git also fails when the reviewed commit isn't here yet.
        if self.run(&past, cancellation)?.success {
            return Err(branch_holds_other_commits(&request.branch));
        }
        Ok(())
    }

    /// Moves a local branch that nothing has checked out forward from
    /// `existing` to the reviewed commit, which has been fetched.
    pub(super) fn advance_branch_to_reviewed_head(
        &self,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        existing: &str,
        lease: &fs::File,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        let head = consent.expected_head.as_str();
        let behind = self.git_read(
            &request.repository,
            ["merge-base", "--is-ancestor", existing, head],
        );
        let output = self.run(&behind, cancellation)?;
        if output.exit_code == Some(1) {
            return Err(branch_holds_other_commits(&request.branch));
        }
        if !output.success {
            return Err(git_failure(&behind, output).into());
        }
        // The fetch may have taken long enough for somebody to check it out.
        for worktree in self.list_worktrees(&request.repository, cancellation)? {
            let missing = !worktree.path.exists();
            if request.replaces_missing && missing_registration(&worktree, &request.destination) {
                continue;
            }
            // A rebase detaches HEAD and moves its branch when it finishes,
            // which it can't once the branch has moved.
            let holds = worktree.branch.as_deref() == Some(request.branch.full_ref().as_str())
                || (worktree.detached
                    && !missing
                    && self
                        .operation_state(&worktree.path, false, cancellation)?
                        .is_some_and(|operation| {
                            operation.kind == OperationKind::Rebase
                                && operation.subject.as_deref() == Some(request.branch.as_str())
                        }));
            if holds {
                return Err(ValidationError::BranchCheckedOut {
                    branch: request.branch.as_str().to_owned(),
                    path: worktree.path,
                    missing,
                }
                .into());
            }
        }
        let reference = request.branch.full_ref();
        let mut advance = self.git_mutation(
            &request.repository,
            [
                "update-ref",
                "--no-deref",
                "-m",
                "cagents: fast-forward to the pull request",
                reference.as_str(),
                head,
                existing,
            ],
        );
        advance.inherited_lease = Some(inherited_worktree_lease(lease)?);
        self.run_checked(&advance, cancellation)?;
        Ok(())
    }

    pub(super) fn guard_created_pr_checkout_report(
        &self,
        journal: &WorktreeJournal,
        mut report: WorktreeOperationReport,
    ) -> WorktreeOperationReport {
        if report.state == WorktreeOperationState::Created
            && journal.pr_checkout.is_some()
            && let Err(error) = self.validate_created_pr_checkout(journal)
        {
            // Applied remains a description of the original creation. A
            // changed current checkout cannot authorize a new UI opening.
            report.state = WorktreeOperationState::OutcomeUnknown;
            report.outcome = None;
            report.detail = format!(
                "The recorded PR checkout no longer matches its reviewed source or commit: {error}; inspect it before opening"
            );
        }
        report
    }

    pub(super) fn validate_created_pr_checkout(
        &self,
        journal: &WorktreeJournal,
    ) -> Result<(), RepositoryError> {
        let Some(consent) = &journal.pr_checkout else {
            return Ok(());
        };
        if !journal.valid_pr_checkout_evidence() {
            return Err(ValidationError::InvalidBase(
                "Recorded PR consent and checkout disagree".into(),
            )
            .into());
        }
        let cancellation = CancellationToken::new();
        self.reviewed_pr_creation_endpoint(&journal.request, consent, &cancellation)?;
        self.reviewed_pr_creation_endpoint_at(
            &journal.request,
            consent,
            &journal.request.destination,
            &cancellation,
        )?;
        self.validate_pr_creation_tracking(&journal.request, consent, true, &cancellation)?;
        let residual = self.reconcile_worktree(&journal.request, &cancellation)?;
        let matching = residual.registered_worktree.as_ref().is_some_and(|record| {
            record.head_oid.as_deref() == Some(consent.expected_head.as_str())
                && record.branch.as_deref() == Some(journal.request.branch.full_ref().as_str())
                && !record.bare
                && !record.detached
        });
        if !matching
            || self.common_dir(&journal.request.repository, &cancellation)? != journal.common_dir
            || journal.admin_dir.as_ref()
                != Some(&self.git_dir(&journal.request.destination, &cancellation)?)
        {
            return Err(ValidationError::InvalidBase(
                "The created PR checkout changed; refresh and inspect it".into(),
            )
            .into());
        }
        Ok(())
    }
}
