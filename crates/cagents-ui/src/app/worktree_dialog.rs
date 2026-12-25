//! The dialog that starts a worktree creation.
//!
//! The dialog owns the request until Git has accepted it as a creation it can
//! run: it stays open, read-only, while the branch, base and destination are
//! resolved, and a resolution that fails lands back in it with what the user
//! typed and the reason next to the field it concerns. Only a resolved
//! request closes it and becomes a creation row in the sidebar; if that
//! creation fails later, the row reopens this dialog with the same input.

use super::*;
use crate::{
    device_service::Unanswered,
    model::OperationId,
    repository::{
        BaseRevision, LocalCopy, ValidationError, WorktreeInput, WorktreeOutcome, WorktreeRefs,
        WorktreeStart,
    },
    worktree_creation::{self, Refusal},
};

mod branch_field;
mod linear_issue;

pub(super) use linear_issue::IssueAnswer;

/// What the user typed, kept verbatim so a failed attempt never has to be
/// typed again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeDraft {
    pub branch: String,
    pub base: String,
    pub destination: String,
    pub(super) pr_checkout: Option<super::pr_checkout_ui::PrCheckoutOrigin>,
    /// The removed worktree this draft makes again, by its name, in the
    /// folder `destination` names.
    pub(super) recreates: Option<String>,
    /// The chat that ran in the worktree this makes again, to go on there.
    pub(super) resumes: Option<super::resume_ui::ReturningChat>,
    /// The chat's branch the person agreed to start again. Editing the Branch
    /// field takes that back.
    pub(super) restarts: Option<String>,
    /// What Linear said about the issue `branch` names.
    pub(super) issue: Option<linear_issue::IssueLookup>,
    /// Whether the project's setup is left out. Kept while there is no setup
    /// to leave out, as a later try may find it again.
    pub(super) skip_setup: bool,
    /// Why the setup asked for can't be used. The dialog may close before
    /// anyone reads it there, so it is said once there is a worktree.
    pub(super) invalid_setup: Option<String>,
}

impl WorktreeDraft {
    pub fn branch(branch: impl Into<String>) -> Self {
        Self {
            branch: branch.into(),
            ..Self::default()
        }
    }

    /// Whether the person agreed that `request` starts its branch again. A
    /// remote that couldn't be asked may still have it.
    fn restarts(&self, request: &CreateWorktreeRequest) -> bool {
        self.restarts.as_deref() == Some(request.branch.as_str())
            && request.resolution_warnings.is_empty()
    }

    /// Whether an optional field is set, so the options holding it must show.
    fn uses_options(&self) -> bool {
        !self.base.trim().is_empty() || !self.destination.trim().is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeField {
    Branch,
    Base,
    Destination,
}

impl WorktreeField {
    fn focus_id(self) -> widget::Id {
        match self {
            Self::Branch => worktree_dialog_focus_id(),
            Self::Base => widget::Id::new("dialog.worktree.base"),
            Self::Destination => widget::Id::new("dialog.worktree.destination"),
        }
    }

    fn optional(self) -> bool {
        !matches!(self, Self::Branch)
    }

    fn focus(self) -> Task<Message> {
        iced::widget::operation::focus(self.focus_id()).map(cosmic::Action::App)
    }
}

/// Why a request was refused, attributed to the field that has to change
/// when there is one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInputError {
    pub field: Option<WorktreeField>,
    pub message: String,
    /// More about a refused branch, such as commands to copy.
    detail: Option<String>,
    /// The worktree that has the branch already, where it can be opened.
    pub existing: Option<PathBuf>,
    /// The chat's own branch, gone, where it can be started again.
    pub restarts: Option<String>,
    /// The one that has it and whose folder is gone, where cagents can be
    /// asked to clear Git's record of it.
    dead: Option<PathBuf>,
    /// It refuses a base because the branch exists.
    branch_exists: bool,
}

impl WorktreeInputError {
    fn at(field: WorktreeField, message: impl Into<String>) -> Self {
        Self {
            field: Some(field),
            message: message.into(),
            detail: None,
            existing: None,
            restarts: None,
            dead: None,
            branch_exists: false,
        }
    }

    pub fn general(message: impl AsRef<str>) -> Self {
        Self {
            field: None,
            message: sentence(message.as_ref()),
            detail: None,
            existing: None,
            restarts: None,
            dead: None,
            branch_exists: false,
        }
    }

    /// A detail recorded elsewhere, such as the journal's, shown as written.
    fn recorded(detail: &str) -> Self {
        Self {
            field: None,
            message: punctuated(detail),
            detail: None,
            existing: None,
            restarts: None,
            dead: None,
            branch_exists: false,
        }
    }

    /// Reads a resolution failure as something the form can show.
    pub fn from_resolution(error: &Refusal, draft: &WorktreeDraft) -> Self {
        let Refusal::Invalid(validation) = error else {
            let message = error.to_string();
            return Self::general(if draft.resumes.is_some() {
                without_elsewhere(&message)
            } else {
                message
            });
        };
        let custom_destination = !draft.destination.trim().is_empty();
        match validation {
            ValidationError::InvalidBranch(detail) => Self::at(
                WorktreeField::Branch,
                invalid_value(detail, &draft.branch, "branch name"),
            ),
            ValidationError::BranchCheckedOut {
                branch,
                path,
                missing,
                record,
            } => {
                let (message, way_out) = ValidationError::branch_checked_out(
                    branch,
                    &super::display_path(path),
                    path,
                    *missing,
                    record,
                );
                Self {
                    detail: way_out.as_deref().map(punctuated),
                    existing: (!missing).then(|| path.clone()),
                    dead: (*missing && record.clearable()).then(|| path.clone()),
                    ..Self::at(WorktreeField::Branch, punctuated(&message))
                }
            }
            ValidationError::InvalidBase(detail) => Self {
                branch_exists: detail.ends_with(crate::repository::BASE_OF_EXISTING_BRANCH),
                ..Self::at(
                    WorktreeField::Base,
                    invalid_value(detail, &draft.base, "base revision"),
                )
            },
            ValidationError::TrackingRequiresBranch => {
                Self::at(WorktreeField::Base, "Tracking needs a branch as the base.")
            }
            ValidationError::DestinationOccupied if draft.resumes.is_some() => Self::general(
                "Something else is now where this chat's worktree was. Move it away, then try again.",
            ),
            ValidationError::DestinationOccupied if custom_destination => Self::at(
                WorktreeField::Destination,
                "Something already exists at this destination. Choose a new folder.",
            ),
            ValidationError::DestinationOccupied => Self::at(
                WorktreeField::Destination,
                "The worktree folder for this branch already exists. Choose another destination.",
            ),
            ValidationError::DestinationOutsideRoot => Self::at(
                WorktreeField::Destination,
                "The destination must be a new folder inside an existing one.",
            ),
            ValidationError::DestinationSymlink => Self::at(
                WorktreeField::Destination,
                "The destination may not be a symbolic link.",
            ),
            ValidationError::InvalidDestinationRoot => Self::at(
                WorktreeField::Destination,
                "The destination's parent is not a folder.",
            ),
            ValidationError::Io(detail) if custom_destination => Self::at(
                WorktreeField::Destination,
                format!("This destination cannot be used: {detail}."),
            ),
            _ => Self::general(error.to_string()),
        }
    }
}

/// A validation detail is either the rejected value itself or a sentence
/// about it. Git names cannot contain whitespace, so a detail without any is
/// the value.
fn invalid_value(detail: &str, typed: &str, noun: &str) -> String {
    if detail.is_empty() {
        format!("“{}” does not name a {noun}.", typed.trim())
    } else if detail == typed.trim() || !detail.contains(char::is_whitespace) {
        format!("“{detail}” is not a valid {noun}.")
    } else {
        // Such a detail usually leads with a branch name, whose case is
        // significant: it is punctuated, never capitalized.
        punctuated(detail)
    }
}

/// `refusal` to replace a missing worktree's record without its advice to
/// make the worktree elsewhere: a chat goes on only in the folder it ran in.
fn without_elsewhere(refusal: &str) -> String {
    let Some((before, advice)) = refusal.split_once("To leave it as it is, ") else {
        return refusal.to_owned();
    };
    // It ends the refusal unless something follows.
    let rest = advice.split_once(". ").map_or("", |(_, rest)| rest);
    format!("{before}{rest}").trim_end().to_owned()
}

/// A message ending as a sentence does. The last of several lines is a command
/// to run, which a full stop would change.
pub(super) fn punctuated(message: &str) -> String {
    let mut message = message.trim().to_owned();
    if !message.is_empty() && !message.contains('\n') && !message.ends_with(['.', '!', '?']) {
        message.push('.');
    }
    message
}

/// A fixed message from our own code as a sentence; not for text that can
/// lead with a name the user typed.
fn sentence(message: &str) -> String {
    let message = punctuated(message);
    let mut chars = message.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// A resolution in flight: the dialog is read-only until it answers, and
/// cancelling the dialog stops it.
#[derive(Debug, Clone)]
struct Resolution {
    id: OperationId,
    token: CancellationToken,
}

/// Worktree setup state shown inside the creation dialog when a repository
/// defines `.cagents/worktree.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WorktreeSetupView {
    #[default]
    Absent,
    Ready {
        primary: PathBuf,
        plan: crate::worktree_setup::SetupPlan,
        trusted: bool,
        skip: bool,
        trusting: bool,
        trust_error: Option<String>,
    },
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct WorktreeDialog {
    /// Names this opening of the dialog, so that an answer to an earlier one
    /// about the same repository isn't taken for its own.
    pub(super) id: uuid::Uuid,
    project_id: ProjectId,
    repository: PathBuf,
    pub(super) draft: WorktreeDraft,
    advanced: bool,
    checkout_notice: Option<String>,
    resolving: Option<Resolution>,
    /// Git's record of the worktree that has the branch is being removed.
    clearing: bool,
    setup_probe: Option<CancellationToken>,
    setup: WorktreeSetupView,
    /// Stops reading the branches and comparing them.
    refs_probe: CancellationToken,
    /// Stops asking Linear about the issue the Branch field named.
    issue_probe: CancellationToken,
    /// Whether reading the branches has ended, with them or without.
    refs_settled: bool,
    /// Create was pressed before it was known what the text names.
    create_when_answered: bool,
    /// The branches there were when the dialog opened, once they are read.
    refs: Option<Box<WorktreeRefs>>,
    /// A name that a request found a branch for. Those read here may lack it,
    /// as only its remote knows it.
    existing: Option<String>,
    /// The field typed in last.
    edited: Option<WorktreeField>,
    /// The branches it could mean.
    suggested: Option<(WorktreeField, Vec<String>)>,
    /// How far local branches are ahead of and behind their remote copies,
    /// as each was asked about, `None` until Git says.
    pub(super) compared: HashMap<LocalCopy, Option<(u64, u64)>>,
    /// Where the repository's computer puts a worktree by default, once it
    /// has said. Until then its setup isn't known either, so nothing is
    /// created before that.
    default_parent: Option<String>,
    /// Create was pressed before that; it goes on once it is known.
    submit_when_loaded: bool,
    error: Option<WorktreeInputError>,
    /// The failed creation this dialog reopened. Its row stays until this
    /// input resolves, so cancelling the dialog loses nothing.
    replaces: Option<OperationId>,
}

impl WorktreeDialog {
    pub(super) fn set_checkout_notice(&mut self, notice: String) {
        self.checkout_notice = Some(notice);
    }

    pub fn new(project_id: ProjectId, repository: PathBuf, draft: WorktreeDraft) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            project_id,
            repository,
            // A recreated worktree's folder is shown beneath the title, so
            // the options holding it start folded.
            advanced: draft.uses_options() && draft.recreates.is_none(),
            checkout_notice: draft
                .pr_checkout
                .as_ref()
                .map(|origin| origin.notice.clone()),
            draft,
            resolving: None,
            clearing: false,
            setup_probe: None,
            setup: WorktreeSetupView::Absent,
            refs_probe: CancellationToken::new(),
            issue_probe: CancellationToken::new(),
            refs_settled: false,
            create_when_answered: false,
            refs: None,
            existing: None,
            edited: None,
            suggested: None,
            compared: HashMap::new(),
            default_parent: None,
            submit_when_loaded: false,
            error: None,
            replaces: None,
        }
    }

    /// Shows `error` beside its field, opening the options when the field is
    /// one of theirs, and moves the cursor there.
    fn show_error(&mut self, mut error: WorktreeInputError) -> Task<Message> {
        // A chat only goes on in the folder it ran in, on its own branch, so
        // there is no option to open for another.
        if self.draft.resumes.is_some() {
            error.field = error.field.filter(|field| !field.optional());
        }
        let field = error.field.unwrap_or(WorktreeField::Branch);
        self.advanced |= field.optional();
        self.error = Some(error);
        field.focus()
    }

    /// Whether something that was pressed here has yet to be answered.
    fn busy(&self) -> bool {
        self.resolving.is_some() || self.submit_when_loaded || self.clearing
    }

    /// Edits a field. An error about that field no longer describes it, nor
    /// does one about the base once the branch it was refused for changes; any
    /// other still does.
    pub fn edit(&mut self, field: WorktreeField, value: String) {
        if self.busy()
            || (self.checkout_notice.is_some()
                && matches!(field, WorktreeField::Branch | WorktreeField::Base))
        {
            return;
        }
        let value = match field {
            WorktreeField::Branch
                if self.draft.branch.is_empty() && value.chars().nth(1).is_some() =>
            {
                branch_field::pasted_name(&value)
            }
            _ => value,
        };
        // What was asked for is being changed.
        self.create_when_answered = false;
        if field == WorktreeField::Branch {
            self.draft.restarts = None;
        }
        *match field {
            WorktreeField::Branch => &mut self.draft.branch,
            WorktreeField::Base => &mut self.draft.base,
            WorktreeField::Destination => &mut self.draft.destination,
        } = value;
        if self.error.as_ref().is_some_and(|error| {
            error.field == Some(field)
                || (field == WorktreeField::Branch && error.field == Some(WorktreeField::Base))
        }) {
            self.error = None;
        }
        self.edited = Some(field);
        self.suggest();
    }

    /// Starts from `base`, or from the default when that is empty, and shows
    /// the options that say so. The button pressed for it goes away, so the
    /// keyboard moves to a field that stays.
    pub fn use_base(&mut self, base: String) -> Task<Message> {
        if self.busy() {
            return Task::none();
        }
        self.edit(WorktreeField::Base, base);
        self.settle_suggestions();
        self.advanced |= self.draft.uses_options();
        if self.advanced {
            WorktreeField::Base.focus()
        } else {
            WorktreeField::Branch.focus()
        }
    }

    pub fn toggle_options(&mut self) {
        if !self.busy() {
            self.advanced = !self.advanced;
        }
    }

    pub fn toggle_setup_skip(&mut self) {
        if self.busy() {
            return;
        }
        if let WorktreeSetupView::Ready { skip, trusting, .. } = &mut self.setup
            && !*trusting
        {
            *skip = !*skip;
        }
    }

    fn setup_intent(&self) -> Option<crate::repository::WorktreeSetupIntent> {
        let WorktreeSetupView::Ready {
            primary,
            plan,
            skip,
            ..
        } = &self.setup
        else {
            return None;
        };
        Some(crate::repository::WorktreeSetupIntent {
            primary: Some(primary.clone()),
            plan: Some(plan.clone()),
            skip: *skip,
            handled: Some(false),
        })
    }

    /// The input a creation keeps, with what became of its setup.
    fn submitted_draft(&self) -> WorktreeDraft {
        let mut draft = self.draft.clone();
        if let WorktreeSetupView::Ready { skip, .. } = &self.setup {
            draft.skip_setup = *skip;
        }
        draft.invalid_setup = match &self.setup {
            WorktreeSetupView::Invalid(error) if !draft.skip_setup => Some(error.clone()),
            _ => None,
        };
        draft
    }

    /// What can be checked without Git: that there is a branch, and that it
    /// is one Git would accept.
    fn validate(&self) -> Result<(), WorktreeInputError> {
        let branch = self.draft.requested_branch().trim();
        if branch.is_empty() {
            return Err(WorktreeInputError::at(
                WorktreeField::Branch,
                "Enter a branch name or a Linear issue.",
            ));
        }
        crate::repository::worktree_branch_input(branch)
            .map(drop)
            .map_err(|error| WorktreeInputError::from_resolution(&error.into(), &self.draft))
    }

    /// The branch the input stands for where that isn't what was typed, as
    /// for a Linear issue URL or a name with spaces, shown before it is
    /// created.
    fn branch_preview(&self) -> Option<String> {
        let typed = self.draft.branch.trim();
        crate::repository::worktree_branch_input(typed)
            .ok()
            .filter(|branch| branch != typed)
    }

    /// Whether a request found the branch that is asked for.
    fn told_existing(&self) -> bool {
        self.existing.as_deref() == Some(self.draft.requested_branch().trim())
    }

    /// Whether the branch exists, as far as is known here. A pull request's
    /// checkout settles that itself.
    fn names_existing(&self) -> bool {
        self.checkout_notice.is_none()
            && (self.told_existing()
                || self
                    .refs
                    .as_ref()
                    .and_then(|refs| refs.outcome(self.draft.requested_branch(), ""))
                    .is_some_and(|outcome| outcome.checks_out_existing()))
    }

    /// Whether there is a base that the request has no use for, as its branch
    /// exists already.
    fn base_unused(&self) -> bool {
        !self.draft.base.trim().is_empty() && self.names_existing()
    }

    /// The base to ask for. One without a use stays in the draft for a new
    /// branch.
    fn requested_base(&self) -> &str {
        if self.base_unused() {
            ""
        } else {
            &self.draft.base
        }
    }

    /// What the request would create, where the branches here say. A pull
    /// request's checkout says so itself, and a recreated worktree's title
    /// does unless there is a base to speak of.
    fn outcome(&self) -> Option<WorktreeOutcome> {
        if self.checkout_notice.is_some() || (self.draft.recreates.is_some() && !self.base_unused())
        {
            return None;
        }
        let branch = self.draft.requested_branch();
        let read = self
            .refs
            .as_ref()
            .and_then(|refs| refs.outcome(branch, self.requested_base()));
        if !self.told_existing()
            || read
                .as_ref()
                .is_some_and(WorktreeOutcome::checks_out_existing)
        {
            return read;
        }
        let branch = crate::repository::worktree_branch_input(branch).ok()?;
        Some(WorktreeOutcome {
            start: WorktreeStart::Existing { branch },
            local_copy: None,
        })
    }

    /// [`Self::outcome`] as the form says it: not beside an error about the
    /// branch, which says why nothing is created for it. Another name clears
    /// that error.
    fn shown_outcome(&self) -> Option<WorktreeOutcome> {
        let refused = self
            .error
            .as_ref()
            .is_some_and(|error| error.field == Some(WorktreeField::Branch));
        if refused { None } else { self.outcome() }
    }

    /// Says that `branch`, which was to be checked out, isn't there, so that
    /// no other commit is taken for it unasked. The branches are read again,
    /// and the next request makes a new one from the base in the form.
    fn refuse_missing(&mut self, branch: &str) -> Task<Message> {
        let base = self.draft.base.trim();
        let from = if base.is_empty() {
            String::new()
        } else {
            format!(" from {}", base.strip_prefix("refs/heads/").unwrap_or(base))
        };
        let error = WorktreeInputError::at(
            WorktreeField::Branch,
            format!("{branch} wasn't found any more. Create again to make it a new branch{from}."),
        );
        self.existing = None;
        self.refs = None;
        self.refs_settled = false;
        let refs =
            load_worktree_refs_task(self.id, self.repository.clone(), self.refs_probe.clone());
        Task::batch([self.show_error(error), refs])
    }

    fn can_submit(&self) -> bool {
        !self.busy() && !self.create_when_answered && !self.draft.branch.trim().is_empty()
    }

    /// Stops a resolution or background setup probe the user no longer wants.
    pub fn cancel(&self) {
        if let Some(resolution) = &self.resolving {
            resolution.token.cancel();
        }
        if let Some(probe) = &self.setup_probe {
            probe.cancel();
        }
        self.refs_probe.cancel();
        self.issue_probe.cancel();
    }
}

impl Cagents {
    /// Opens the dialog on `draft`, with `error` beside the field it concerns,
    /// and puts the cursor where the user has to act.
    pub(super) fn open_worktree_dialog(
        &mut self,
        project_id: ProjectId,
        repository: PathBuf,
        draft: WorktreeDraft,
        error: Option<WorktreeInputError>,
    ) -> Task<Message> {
        // Worktrees are made with the Git of the computer this window is on.
        if self.refuse_project_elsewhere(project_id) {
            return Task::none();
        }
        if let Some(replaced) = self.dialogs.worktree.take() {
            replaced.cancel();
        }
        let dialog = self
            .dialogs
            .worktree
            .insert(WorktreeDialog::new(project_id, repository, draft));
        let focus = match error {
            Some(error) => dialog.show_error(error),
            None => WorktreeField::Branch.focus(),
        };
        let refs = load_worktree_refs_task(
            dialog.id,
            dialog.repository.clone(),
            dialog.refs_probe.clone(),
        );
        dialog.draft.forget_unanswered();
        let issue = dialog.ask_linear();
        let project = self.load_worktree_project();
        Task::batch([focus, project, refs, issue])
    }

    pub(super) fn finish_worktree_refs_load(
        &mut self,
        dialog: uuid::Uuid,
        result: Result<Box<WorktreeRefs>, String>,
    ) -> Task<Message> {
        let Some(dialog) = self
            .dialogs
            .worktree
            .as_mut()
            .filter(|open| open.id == dialog)
        else {
            return Task::none();
        };
        dialog.refs_settled = true;
        match result {
            Ok(refs) => {
                dialog.refs = Some(refs);
                dialog.keep_existing_branch();
                // What was typed while they were read.
                dialog.suggest();
            }
            // The request itself reads them again and reports what is wrong.
            Err(error) => {
                tracing::debug!(%error, "the branches for a new worktree could not be read");
            }
        }
        self.continue_worktree_dialog()
    }

    /// Asks Git how far the local branch the request starts at is from its
    /// remote copy, unless it was asked before.
    pub(super) fn compare_worktree_base(&mut self) -> Task<Message> {
        let Some(dialog) = &mut self.dialogs.worktree else {
            return Task::none();
        };
        let Some(copy) = dialog.outcome().and_then(|outcome| outcome.local_copy) else {
            return Task::none();
        };
        let Some(directory) = dialog.refs.as_ref().map(|refs| refs.directory.clone()) else {
            return Task::none();
        };
        if dialog.compared.contains_key(&copy) {
            return Task::none();
        }
        dialog.compared.insert(copy.clone(), None);
        let token = dialog.refs_probe.clone();
        cosmic::task::future(async move {
            let asked = copy.clone();
            let counts = tokio::task::spawn_blocking(move || {
                worktree_creation::compare_commits(
                    &directory,
                    &asked.oid,
                    &asked.remote_oid,
                    &token,
                )
                .inspect_err(|error| {
                    tracing::debug!(%error, "a branch and its remote copy could not be compared");
                })
                .ok()
            })
            .await
            .ok()
            .flatten();
            Message::WorktreeBaseCompared {
                copy: Box::new(copy),
                counts,
            }
        })
    }

    /// Keeps what Git counted. One it couldn't count is asked about again the
    /// next time the input leads to it.
    pub(super) fn finish_worktree_base_comparison(
        &mut self,
        copy: LocalCopy,
        counts: Option<(u64, u64)>,
    ) {
        let Some(dialog) = &mut self.dialogs.worktree else {
            return;
        };
        if counts.is_some() {
            dialog.compared.insert(copy, counts);
        } else if dialog.compared.get(&copy).is_some_and(Option::is_none) {
            dialog.compared.remove(&copy);
        }
    }

    /// Asks the repository's computer what the open dialog shows about it.
    fn load_worktree_project(&mut self) -> Task<Message> {
        let managed_directory = self.settings.managed_worktree_directory.clone();
        let Some(dialog) = &mut self.dialogs.worktree else {
            return Task::none();
        };
        let token = CancellationToken::new();
        dialog.setup_probe = Some(token.clone());
        let (dialog, repository) = (dialog.id, dialog.repository.clone());
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                worktree_creation::load_project(&repository, managed_directory, &token)
            })
            .await
            .map_err(|error| Unanswered::Unreached(error.to_string()))
            .and_then(|result| result);
            Message::WorktreeProjectLoaded {
                dialog,
                result: result.map(Box::new),
            }
        })
    }

    pub(super) fn finish_worktree_project_load(
        &mut self,
        dialog: uuid::Uuid,
        result: Result<worktree_creation::Project, Unanswered>,
    ) -> Task<Message> {
        let Some(dialog) = self
            .dialogs
            .worktree
            .as_mut()
            .filter(|open| open.id == dialog)
        else {
            return Task::none();
        };
        dialog.setup_probe = None;
        let submit = std::mem::take(&mut dialog.submit_when_loaded);
        let project = match result {
            Ok(project) => project,
            // An older device still creates worktrees, with less to choose.
            Err(Unanswered::Outdated(notice)) => {
                let (project_id, draft) = (dialog.project_id, dialog.draft.clone());
                dialog.cancel();
                self.dialogs.worktree = None;
                return self.open_outdated_device_worktrees(project_id, &draft, notice);
            }
            Err(error) => {
                return dialog.show_error(WorktreeInputError::general(error.to_string()));
            }
        };
        dialog.default_parent = Some(project.managed_directory);
        dialog.setup = match project.setup {
            Ok(Some(loaded)) => WorktreeSetupView::Ready {
                primary: loaded.primary,
                plan: loaded.plan,
                trusted: loaded.trusted,
                skip: dialog.draft.skip_setup,
                trusting: false,
                trust_error: None,
            },
            Ok(None) => WorktreeSetupView::Absent,
            Err(message) => WorktreeSetupView::Invalid(message),
        };
        if submit {
            self.submit_worktree_dialog()
        } else {
            Task::none()
        }
    }

    pub(super) fn trust_worktree_setup(&mut self) -> Task<Message> {
        let Some(dialog) = self.dialogs.worktree.as_mut() else {
            return Task::none();
        };
        if dialog.busy() {
            return Task::none();
        }
        let id = dialog.id;
        let WorktreeSetupView::Ready {
            primary,
            plan,
            trusted,
            trusting,
            trust_error,
            ..
        } = &mut dialog.setup
        else {
            return Task::none();
        };
        if *trusted || *trusting {
            return Task::none();
        }
        *trusting = true;
        *trust_error = None;
        let primary = primary.clone();
        let plan = plan.clone();
        let fingerprint = plan.fingerprint.clone();
        let token = CancellationToken::new();
        dialog.setup_probe = Some(token.clone());
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                worktree_creation::trust_setup(primary, plan, &token)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::WorktreeSetupTrusted {
                dialog: id,
                fingerprint,
                result,
            }
        })
    }

    pub(super) fn finish_worktree_setup_trust(
        &mut self,
        dialog: uuid::Uuid,
        fingerprint: String,
        result: Result<(), String>,
    ) {
        let Some(dialog) = self
            .dialogs
            .worktree
            .as_mut()
            .filter(|open| open.id == dialog)
        else {
            return;
        };
        dialog.setup_probe = None;
        if let WorktreeSetupView::Ready {
            plan,
            trusted,
            skip,
            trusting,
            trust_error,
            ..
        } = &mut dialog.setup
            && plan.fingerprint == fingerprint
        {
            *trusting = false;
            match result {
                Ok(()) => {
                    *trusted = true;
                    *skip = false;
                    *trust_error = None;
                }
                Err(error) => {
                    *trust_error = Some(error);
                }
            }
        }
    }

    pub(super) fn prepare_worktree_setup_task(
        &self,
        operation: crate::model::OperationId,
        worktree: PathBuf,
        intent: &crate::repository::WorktreeSetupIntent,
    ) -> Task<Message> {
        if intent.skip {
            return Task::none();
        }
        let (Some(primary), Some(plan)) = (intent.primary.clone(), intent.plan.clone()) else {
            return Task::none();
        };
        // A device keeps the journal of what is created there.
        let journal = self
            .session
            .as_ref()
            .filter(|_| !crate::device::is_remote())
            .map(|session| session.operation_store());
        let asked = Instant::now();
        cosmic::task::future(async move {
            let target = worktree.clone();
            let result = tokio::task::spawn_blocking(move || {
                let Some(journal) = journal else {
                    return worktree_creation::prepare_created_setup(
                        operation, primary, target, plan,
                    );
                };
                let prepared = worktree_creation::prepare_recorded_setup(
                    journal.as_ref(),
                    operation,
                    &primary,
                    &target,
                    &plan,
                    &CancellationToken::new(),
                );
                // Commands are marked once they start: a restart offers again
                // what never did. Otherwise the person hears how it went, so
                // there is nothing left to offer.
                let has_commands = prepared
                    .as_ref()
                    .is_ok_and(|prepared| prepared.command.is_some());
                if !has_commands
                    && let Err(error) =
                        crate::repository::mark_worktree_setup_handled(journal.as_ref(), operation)
                {
                    tracing::warn!(%error, "couldn't record that a worktree's setup was handed over");
                }
                prepared
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::WorktreeSetupPrepared {
                creation: operation,
                asked,
                worktree,
                result: result.map(Box::new),
            }
        })
    }

    pub(super) fn finish_worktree_setup_prepare(
        &mut self,
        creation: OperationId,
        asked: Instant,
        worktree: PathBuf,
        result: Result<crate::worktree_setup::SetupPreparation, String>,
    ) -> Task<Message> {
        let chosen = self.take_chosen_setup(creation);
        match result {
            Ok(prepared) => {
                if prepared.skipped {
                    if chosen {
                        self.status = Some(TransientNotice::success(
                            Raised::Asked,
                            "Another window is already setting it up.",
                        ));
                    }
                    return Task::none();
                }
                if let Some(notice) = worktree_setup_notice(&prepared) {
                    self.status = Some(notice);
                }
                if let Some(command) = prepared.command {
                    // Its terminal would take the keyboard from someone who
                    // went on while the files were copied, and is refused
                    // while the workspace is reopening.
                    if (self.input_focus.input_trace.pressed_since(asked)
                        || self.workspace_write_held())
                        && self.offer_ready_setup(creation)
                    {
                        return Task::none();
                    }
                    return self.start_worktree_setup(creation, worktree, command);
                }
                Task::none()
            }
            Err(error) => {
                // A device that couldn't answer lists the setup as waiting.
                self.device_ui.creations.setup_failed(creation);
                let place = if crate::device::is_remote() {
                    "a terminal on the device"
                } else {
                    "a terminal"
                };
                self.status = Some(
                    TransientNotice::warning(
                        Raised::Asked,
                        format!(
                            "Created the worktree, but couldn't finish setting it up. If it's still there, you can run `cagents work setup prepare {}` in {place}: it copies the files and prints the setup command.",
                            cagents::process::shell_quote(
                                &worktree.display().to_string()
                            ),
                        ),
                    )
                    .with_cause(error),
                );
                Task::none()
            }
        }
    }

    /// Resolves the dialog's request, keeping it open until Git answers.
    pub(super) fn submit_worktree_dialog(&mut self) -> Task<Message> {
        if self.refuse_workspace_write() {
            return Task::none();
        }
        if let Some(project) = self
            .dialogs
            .worktree
            .as_ref()
            .map(|dialog| dialog.project_id)
            && self.refuse_project_elsewhere(project)
        {
            return Task::none();
        }
        // A device keeps the journal of what is created there.
        let remote = crate::device::is_remote();
        if self.session.is_none() && !remote {
            if let Some(dialog) = &mut self.dialogs.worktree {
                dialog.error = Some(WorktreeInputError::general(
                    "This window can't save what it does right now, so it can't make a worktree. Restart Cagents, then try again.",
                ));
            }
            return Task::none();
        }
        if self
            .dialogs
            .worktree
            .as_ref()
            .and_then(|dialog| dialog.draft.pr_checkout.as_ref())
            .is_some_and(|origin| !self.pr_creation_origin_is_current(origin))
        {
            return self.dialogs.worktree.as_mut().unwrap().show_error(
                WorktreeInputError::general(
                    "The pull request changed or closed. Start the checkout again from its page.",
                ),
            );
        }
        let managed_directory = self.settings.managed_worktree_directory.clone();
        let Some(dialog) = &mut self.dialogs.worktree else {
            return Task::none();
        };
        if dialog.busy() {
            return Task::none();
        }
        if let Err(error) = dialog.validate() {
            return dialog.show_error(error);
        }
        if dialog.waits() {
            dialog.create_when_answered = true;
            return Task::none();
        }
        if dialog.default_parent.is_none() {
            dialog.error = None;
            dialog.submit_when_loaded = true;
            return if dialog.setup_probe.is_some() {
                Task::none()
            } else {
                self.load_worktree_project()
            };
        }
        let operation_id = OperationId::new();
        let token = CancellationToken::new();
        dialog.error = None;
        dialog.resolving = Some(Resolution {
            id: operation_id,
            token: token.clone(),
        });
        let project_id = dialog.project_id;
        let draft = dialog.draft.clone();
        let input = WorktreeInput {
            repository: dialog.repository.clone(),
            input: draft.requested_branch().to_owned(),
            base: dialog.requested_base().to_owned(),
            managed_directory,
            destination: draft.destination.clone(),
            operation_id,
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                worktree_creation::resolve_input(
                    input,
                    draft
                        .pr_checkout
                        .as_ref()
                        .map(|origin| origin.consent.clone()),
                    &token,
                )
                .map_err(|error| WorktreeInputError::from_resolution(&error, &draft))
            })
            .await
            .map_err(|error| WorktreeInputError::general(error.to_string()))
            .and_then(|result| result);
            Message::WorktreeInputResolved {
                project_id,
                operation_id,
                result: result.map(Box::new),
            }
        })
    }

    /// Hands a resolved request to the journal, or puts the refusal back in
    /// front of the user. An answer for a dialog that has since been
    /// cancelled or replaced is dropped: nothing was created for it.
    pub(super) fn finish_worktree_input(
        &mut self,
        project_id: ProjectId,
        operation_id: OperationId,
        result: Result<CreateWorktreeRequest, WorktreeInputError>,
    ) -> Task<Message> {
        if self.workspace_write_held()
            && result.is_ok()
            && let Some(dialog) = self.dialogs.worktree.as_mut().filter(|dialog| {
                dialog.project_id == project_id
                    && dialog
                        .resolving
                        .as_ref()
                        .is_some_and(|resolution| resolution.id == operation_id)
            })
        {
            dialog.resolving = None;
            return dialog.show_error(WorktreeInputError::general(chat_ui::WAITING_FOR_WORKSPACE));
        }
        if self
            .dialogs
            .worktree
            .as_ref()
            .filter(|dialog| {
                dialog.project_id == project_id
                    && dialog
                        .resolving
                        .as_ref()
                        .is_some_and(|resolution| resolution.id == operation_id)
            })
            .and_then(|dialog| dialog.draft.pr_checkout.as_ref())
            .is_some_and(|origin| !self.pr_creation_origin_is_current(origin))
        {
            let dialog = self.dialogs.worktree.as_mut().unwrap();
            dialog.resolving = None;
            return dialog.show_error(WorktreeInputError::general(
                "The pull request changed while this was being prepared. Start the checkout again from its page.",
            ));
        }
        let Some(dialog) = self.dialogs.worktree.as_mut().filter(|dialog| {
            dialog.project_id == project_id
                && dialog
                    .resolving
                    .as_ref()
                    .is_some_and(|resolution| resolution.id == operation_id)
        }) else {
            return Task::none();
        };
        dialog.resolving = None;
        match result {
            // A returning chat's branch is answered for below.
            Ok(request)
                if dialog.draft.resumes.is_none()
                    && dialog.names_existing()
                    && !request.checks_out_existing() =>
            {
                dialog.refuse_missing(request.branch.as_str())
            }
            Ok(mut request) => {
                if let Some(chat) = &dialog.draft.resumes
                    && !request.checks_out_existing()
                    && !dialog.draft.restarts(&request)
                {
                    let missing = no_branch(chat, &request);
                    return dialog.show_error(missing);
                }
                let draft = dialog.submitted_draft();
                let replaces = dialog.replaces;
                request.setup_intent = dialog.setup_intent();
                dialog.refs_probe.cancel();
                self.dialogs.worktree = None;
                if let Some(replaced) = replaces {
                    let _ = self.dismiss_worktree_operation(replaced);
                }
                let start = self.start_worktree_operation(project_id, request, Some(draft));
                Task::batch([self.focus_after_dialog(), start])
            }
            // The line about the branch says what the refusal would, and the
            // next Create goes on without the base.
            Err(error) if error.branch_exists && dialog.checkout_notice.is_none() => {
                dialog.existing = Some(dialog.draft.requested_branch().trim().to_owned());
                WorktreeField::Branch.focus()
            }
            Err(error) => dialog.show_error(error),
        }
    }

    /// Leaves the dialog for the worktree that has its branch already.
    pub(super) fn open_existing_worktree(&mut self, path: PathBuf) -> Task<Message> {
        let Some(dialog) = self.dialogs.worktree.take() else {
            return Task::none();
        };
        dialog.cancel();
        self.open_project_worktree(Some(dialog.project_id), path)
    }

    /// Starts the chat's branch again, as the dialog's error offers.
    pub(super) fn restart_worktree_branch(&mut self) -> Task<Message> {
        let Some(dialog) = self
            .dialogs
            .worktree
            .as_mut()
            .filter(|dialog| !dialog.busy())
        else {
            return Task::none();
        };
        let Some(branch) = dialog
            .error
            .as_ref()
            .and_then(|error| error.restarts.clone())
        else {
            return Task::none();
        };
        dialog.draft.restarts = Some(branch);
        self.submit_worktree_dialog()
    }

    /// Frees the dialog's branch from a worktree whose folder is gone. The
    /// daemon checks first that nothing only Git's record has would be lost.
    pub(super) fn remove_dead_worktree(&mut self) -> Task<Message> {
        if self.refuse_workspace_write() {
            return Task::none();
        }
        let Some(dialog) = self
            .dialogs
            .worktree
            .as_mut()
            .filter(|dialog| !dialog.busy())
        else {
            return Task::none();
        };
        let Some(path) = dialog.error.as_ref().and_then(|error| error.dead.clone()) else {
            return Task::none();
        };
        dialog.clearing = true;
        let id = dialog.id;
        let subject = worktree_deletion::Subject {
            repository: dialog.repository.clone(),
            path: path.clone(),
            device_main: self
                .sidebar_model
                .project(dialog.project_id)
                .filter(|_| crate::device::is_remote())
                .map(super::worktree_ui::project_main_checkout),
        };
        cosmic::task::future(async move {
            Message::DeadWorktreeRemoved {
                dialog: id,
                path,
                result: worktree_deletion::record_removed(subject).await,
            }
        })
    }

    /// Leaves the dialog ready for Create, or says why the record stays.
    pub(super) fn finish_dead_worktree(
        &mut self,
        id: uuid::Uuid,
        path: PathBuf,
        result: Result<Box<worktree_deletion::Done>, String>,
    ) -> Task<Message> {
        if let Ok(done) = &result {
            self.forget_worktree_creation(&path);
            if let Some(saved) = &done.saved {
                let label = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                );
                let notice = TransientNotice::success(
                    Raised::Asked,
                    format!(
                        "Removed Git's record of worktree {label}. Commits it had moved away \
                         from are in a Git snapshot."
                    ),
                );
                self.status = Some(worktree_deletion::with_retrieval(
                    notice,
                    &[(label, saved.clone())],
                ));
            }
        }
        let Some(dialog) = self
            .dialogs
            .worktree
            .as_mut()
            .filter(|dialog| dialog.id == id)
        else {
            return Task::none();
        };
        dialog.clearing = false;
        match result {
            Ok(_) => {
                dialog.error = None;
                let (repository, project) = (dialog.repository.clone(), dialog.project_id);
                Task::batch([
                    WorktreeField::Branch.focus(),
                    self.repository_load_task(repository, Some(project), false),
                ])
            }
            Err(reason) => {
                let message = format!(
                    "Git's record of the worktree at {} wasn't removed.",
                    super::display_path(&path)
                );
                dialog.show_error(WorktreeInputError {
                    detail: Some(punctuated(&reason)),
                    dead: Some(path),
                    ..WorktreeInputError::at(WorktreeField::Branch, message)
                })
            }
        }
    }

    /// Reopens a failed creation's input in the dialog, with the failure
    /// beside it; `submit` runs it again straight away. The row that
    /// reported the failure goes once the input resolves again.
    pub(super) fn reopen_worktree_operation(
        &mut self,
        id: OperationId,
        submit: bool,
    ) -> Task<Message> {
        if self.dialogs.worktree.is_some() {
            return Task::none();
        }
        let Some((project_id, repository, draft, failure, existed)) =
            self.worktree_operations.get(&id).and_then(|operation| {
                operation.reopenable_draft().map(|draft| {
                    (
                        operation.project(),
                        operation.repository().map(Path::to_path_buf),
                        draft.clone(),
                        operation.failure().map(WorktreeInputError::recorded),
                        operation.checks_out_existing(),
                    )
                })
            })
        else {
            return Task::none();
        };
        // The input resolves again against the root it was first resolved
        // against, which for a pull request checkout is not the project's.
        let Some(repository) = repository.or_else(|| {
            self.sidebar_model
                .project(project_id)
                .map(|project| project.repository.clone())
        }) else {
            return Task::none();
        };
        let error = failure.filter(|_| !submit);
        let focus = self.open_worktree_dialog(project_id, repository, draft, error);
        if let Some(dialog) = &mut self.dialogs.worktree {
            dialog.replaces = Some(id);
            dialog.existing = existed.then(|| dialog.draft.requested_branch().trim().to_owned());
        }
        if submit {
            Task::batch([focus, self.submit_worktree_dialog()])
        } else {
            focus
        }
    }

    /// The dialog's surface, and what a click on the backdrop does: nothing
    /// while a resolution is running, so a stray click cannot throw it away.
    pub(super) fn worktree_dialog_view(&self) -> Option<(Element<'_, Message>, Option<Message>)> {
        let dialog = self.dialogs.worktree.as_ref()?;
        let editable = !dialog.busy();
        let field_error = |field| {
            dialog
                .error
                .as_ref()
                .filter(|error| error.field == Some(field))
                .map(|error| error.message.as_str())
        };
        let input = |field: WorktreeField, placeholder, value, on_input: fn(String) -> Message| {
            let mut input = crate::ui_controls::field::text(placeholder, value)
                .id(field.focus_id())
                .on_submit(|_| Message::SubmitWorktree);
            if editable
                && !(dialog.checkout_notice.is_some()
                    && matches!(field, WorktreeField::Branch | WorktreeField::Base))
            {
                input = input.on_input(on_input);
            }
            if let Some(error) = field_error(field) {
                input = input.error(error);
            }
            input
        };
        let project = self
            .sidebar_model
            .project(dialog.project_id)
            .map_or("project", |project| project.name.as_str());

        let branch_error = dialog
            .error
            .as_ref()
            .filter(|error| error.field == Some(WorktreeField::Branch));
        let branch_note = branch_error
            .map(|error| {
                let note = error_note(&error.message);
                if let Some(path) = &error.existing {
                    note_with_button(
                        note,
                        "Open worktree",
                        "dialog.worktree.open-existing",
                        editable.then(|| Message::OpenExistingWorktree(path.clone())),
                    )
                } else if error.dead.is_some() {
                    note_with_button(
                        note,
                        "Remove its record",
                        "dialog.worktree.remove-dead",
                        editable.then_some(Message::RemoveDeadWorktree),
                    )
                } else if error.restarts.is_some() {
                    note_with_button(
                        note,
                        "Start again and resume",
                        "dialog.worktree.restart-branch",
                        editable.then_some(Message::RestartWorktreeBranch),
                    )
                } else {
                    note
                }
            })
            .map(|error| match dialog.issue_note(editable) {
                // The branch it is about came from the issue.
                Some(issue) => widget::column::with_children(vec![error, issue])
                    .spacing(space::XS)
                    .into(),
                None => error,
            })
            .or_else(|| dialog.issue_note(editable))
            .or_else(|| {
                dialog
                    .branch_preview()
                    .map(|branch| design::caption(format!("Branch: {branch}")).into())
            });
        let heading: Vec<Element<'_, Message>> = match &dialog.draft.recreates {
            Some(name) => vec![
                design::title(format!("Recreate worktree {name}")).into(),
                design::caption(if dialog.draft.resumes.is_some() {
                    format!(
                        "This chat's worktree was removed from {project}. This checks out the branch below in the folder it was in, then resumes the chat."
                    )
                } else {
                    format!(
                        "It was removed from {project}. This checks out its branch again in the folder it was in."
                    )
                })
                .into(),
                // The label stays whole and the path gives way at its start,
                // so the folder's own name, at its end, stays in view.
                widget::row::with_children(vec![
                    design::caption("Folder").into(),
                    crate::ui_controls::FadeText::caption(dialog.draft.destination.trim())
                        .edge(crate::ui_controls::FadeEdge::Start)
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(space::XS)
                .into(),
            ],
            None => vec![
                design::title(format!("New worktree in {project}")).into(),
                design::caption(
                    "A second copy of the project on its own branch, so work here doesn't touch the rest.",
                )
                .into(),
            ],
        };
        let mut rows: Vec<Element<'_, Message>> = vec![
            widget::column::with_children(heading)
                .spacing(space::XS)
                .into(),
            field(
                "Branch or Linear issue",
                input(
                    WorktreeField::Branch,
                    "feature/name or ENG-123",
                    &dialog.draft.branch,
                    Message::WorktreeBranchChanged,
                ),
                branch_note,
            ),
            crate::ui_controls::button::quiet("Base branch & destination")
                .instead("Hide options", dialog.advanced)
                .icon(if dialog.advanced {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                })
                .id(widget::Id::new("dialog.worktree.options"))
                .on_press_maybe(editable.then_some(Message::ToggleWorktreeAdvanced))
                .into(),
        ];
        if let Some(suggestions) = dialog.suggestions(WorktreeField::Branch, editable) {
            rows.insert(2, suggestions);
        }
        if let Some(detail) = branch_error.and_then(|error| error.detail.as_deref()) {
            rows.insert(2, error_block(detail, "dialog.worktree.error-detail"));
        }
        if let Some(chat) = &dialog.draft.resumes {
            // The options name another base or folder, which it can't go on in.
            rows.pop();
            rows.extend(
                chat.caveats(&dialog.draft.branch)
                    .into_iter()
                    .map(|caveat| design::caption(caveat).into()),
            );
        }
        if let Some(notice) = &dialog.checkout_notice {
            rows.insert(1, design::caption(notice).into());
        }
        if dialog.advanced {
            rows.push(field(
                "Base branch (optional)",
                input(
                    WorktreeField::Base,
                    "Repository default",
                    &dialog.draft.base,
                    Message::WorktreeBaseChanged,
                ),
                field_error(WorktreeField::Base).map(|message| {
                    let note = error_note(message);
                    if dialog.draft.base.trim().is_empty() || dialog.checkout_notice.is_some() {
                        return note;
                    }
                    note_with_button(
                        note,
                        CLEAR_BASE,
                        "dialog.worktree.clear-refused-base",
                        editable.then(|| Message::UseWorktreeBase(String::new())),
                    )
                }),
            ));
            rows.extend(dialog.suggestions(WorktreeField::Base, editable));
            rows.push(field(
                "Destination (optional)",
                input(
                    WorktreeField::Destination,
                    "Managed worktree folder",
                    &dialog.draft.destination,
                    Message::WorktreeDestinationChanged,
                ),
                Some(field_error(WorktreeField::Destination).map_or_else(
                    || {
                        design::caption(format!(
                            "Default parent: {}. Relative paths start at the repository root.",
                            // Whole, as it may be typed into the field above,
                            // where ~ would be a folder of that name.
                            dialog
                                .default_parent
                                .as_deref()
                                .or((!crate::device::is_remote())
                                    .then_some(self.settings.managed_worktree_directory.as_str()))
                                .unwrap_or("the device's own setting")
                        ))
                        .into()
                    },
                    error_note,
                )),
            ));
        }
        if let Some(outcome) = dialog.shown_outcome() {
            rows.push(outcome_row(
                &outcome,
                &dialog.compared,
                dialog.base_unused(),
                editable,
            ));
            // As the sidebar last read the main checkout.
            let uncommitted = matches!(outcome.start, WorktreeStart::NewBranch { .. })
                && self
                    .sidebar_model
                    .project(dialog.project_id)
                    .is_some_and(|project| {
                        project.worktrees.iter().any(|worktree| {
                            project.is_primary_worktree(&worktree.path)
                                && worktree
                                    .dirty
                                    .as_ref()
                                    .is_some_and(crate::repository::DirtyState::is_dirty)
                        })
                    });
            if uncommitted {
                rows.push(
                    design::caption("Uncommitted changes in the main checkout stay there.").into(),
                );
            }
        }
        if let Some(setup_section) = worktree_setup_section(&dialog.setup, editable) {
            rows.push(setup_section);
        }
        // An error about the request as a whole leads the body, beside the
        // Branch field that takes the cursor, so it is in view even when
        // the open options fill the dialog.
        if let Some(error) = dialog.error.as_ref().filter(|error| error.field.is_none()) {
            rows.insert(1, error_block(&error.message, "dialog.worktree.error"));
        }
        let working = if dialog.clearing {
            Some("Checking and removing Git's record…")
        } else if dialog.submit_when_loaded {
            Some("Reading the project's setup…")
        } else if dialog.busy() {
            Some("Checking the branch and destination…")
        } else {
            dialog
                .create_when_answered
                .then_some("Looking up what this names…")
        };
        let status: Element<'_, Message> = if let Some(working) = working {
            widget::row::with_children(vec![
                crate::ui_controls::activity_spinner(14.0, design::muted_icon_color),
                design::caption(working).into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        } else {
            iced::widget::Space::new().width(Length::Fill).into()
        };
        let actions = widget::row::with_children(vec![
            status,
            crate::ui_controls::button::secondary("Cancel")
                .id(widget::Id::new("dialog.worktree.cancel"))
                .on_press(Message::CancelDialog)
                .into(),
            crate::ui_controls::button::primary(if dialog.draft.resumes.is_some() {
                "Recreate and resume"
            } else if dialog.draft.recreates.is_some() {
                "Recreate worktree"
            } else {
                "Create worktree"
            })
            .instead("Creating…", working.is_some() && !dialog.clearing)
            .id(widget::Id::new("dialog.worktree.create"))
            .on_press_maybe(dialog.can_submit().then_some(Message::SubmitWorktree))
            .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
        Some((
            // A long Git error scrolls with the fields; Cancel and Create
            // stay in reach.
            dialog_ui::scrolling_surface_with_actions(
                widget::column::with_children(rows).spacing(space::M),
                actions,
                520.0,
                dialog_ui::MAX_HEIGHT,
            ),
            editable.then_some(Message::CancelDialog),
        ))
    }
}

/// Why a chat can't go on with the branch `request` names, which isn't there:
/// it went, as after a merge, the name is another, or not every remote could
/// say. One that went can be started again, as `request` would.
fn no_branch(
    chat: &super::resume_ui::ReturningChat,
    request: &CreateWorktreeRequest,
) -> WorktreeInputError {
    let branch = request.branch.as_str();
    let message = if !request.resolution_warnings.is_empty() {
        format!(
            "There is no branch {branch} here, and not every remote could be asked for it. Try again once they can be reached, or enter another branch."
        )
    } else if chat.was_on(branch) {
        let base = match &request.base {
            BaseRevision::LocalBranch(base) => base.as_str().to_owned(),
            BaseRevision::RemoteRef(base) => base
                .strip_prefix("refs/remotes/")
                .unwrap_or(base)
                .to_owned(),
            BaseRevision::ObjectId(base) => format!("commit {}", base.get(..8).unwrap_or(base)),
        };
        return WorktreeInputError {
            restarts: Some(branch.to_owned()),
            ..WorktreeInputError::at(
                WorktreeField::Branch,
                format!(
                    "The branch {branch} no longer exists. Start it again from {base}, which may not have this chat's commits, or enter another branch."
                ),
            )
        };
    } else {
        format!("There is no branch {branch}. Check its name.")
    };
    WorktreeInputError::at(WorktreeField::Branch, message)
}

/// Empties the Base branch field.
const CLEAR_BASE: &str = "Clear base branch";

/// What `outcome` creates and which commits that leaves out, with the base
/// that has them.
fn outcome_text(
    outcome: &WorktreeOutcome,
    compared: &HashMap<LocalCopy, Option<(u64, u64)>>,
) -> (String, Option<String>) {
    let copy = outcome.local_copy.as_ref();
    let from_remote = matches!(
        (&outcome.start, copy),
        (WorktreeStart::NewBranch { base }, Some(copy)) if *base == copy.remote
    );
    let mut text = match &outcome.start {
        WorktreeStart::NewBranch { base } if copy.is_some() && !from_remote => {
            format!("Creates a new branch from your local {base}")
        }
        WorktreeStart::NewBranch { base } => format!("Creates a new branch from {base}"),
        WorktreeStart::Existing { branch } => format!("Checks out the existing branch {branch}"),
        WorktreeStart::Remote { remote, branch } => format!("Checks out {branch} from {remote}"),
    };
    let commits = |count: u64| if count == 1 { "commit" } else { "commits" };
    let counted = copy.and_then(|copy| Some((copy, (*compared.get(copy)?)?)));
    let fuller = match counted {
        Some((copy, (ahead @ 1.., _))) if from_remote => {
            text.push_str(&format!(
                ", without {ahead} {} from your local {}",
                commits(ahead),
                copy.local
            ));
            Some(copy.local.clone())
        }
        Some((copy, (_, behind @ 1..))) if !from_remote => {
            text.push_str(&format!(
                ", which is {behind} {} behind {}",
                commits(behind),
                copy.remote
            ));
            Some(copy.remote.clone())
        }
        _ => None,
    };
    text.push('.');
    (text, fuller)
}

/// The line that says what will be created. A new branch that leaves out
/// commits its base's copy has warns, and offers that copy instead; an
/// existing one says that the base isn't used, and offers to clear it.
fn outcome_row<'a>(
    outcome: &WorktreeOutcome,
    compared: &HashMap<LocalCopy, Option<(u64, u64)>>,
    base_unused: bool,
    editable: bool,
) -> Element<'a, Message> {
    let (mut text, fuller) = outcome_text(outcome, compared);
    let offer = if base_unused {
        text.push_str(" Base branch is only for a new branch, so it isn't used.");
        Some((CLEAR_BASE.to_owned(), String::new()))
    } else {
        fuller
            .filter(|_| matches!(outcome.start, WorktreeStart::NewBranch { .. }))
            .map(|base| (format!("Use {base}"), base))
    };
    let text = widget::text::caption(text)
        .size(design::TEXT_CAPTION)
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .class(cosmic::theme::Text::Custom(if offer.is_some() {
            design::warning_text
        } else {
            design::muted_text
        }));
    widget::row::with_capacity(2)
        .push(text)
        .push_maybe(offer.map(|(label, base)| {
            crate::ui_controls::button::secondary(label)
                .id(widget::Id::new("dialog.worktree.use-other-base"))
                .on_press_maybe(editable.then_some(Message::UseWorktreeBase(base)))
        }))
        .spacing(space::S)
        .align_y(Alignment::Center)
        .into()
}

/// `note` about a field, with a button for the way out of what it says.
fn note_with_button<'a>(
    note: Element<'a, Message>,
    label: &'static str,
    id: &'static str,
    press: Option<Message>,
) -> Element<'a, Message> {
    widget::row::with_children(vec![
        widget::container(note).width(Length::Fill).into(),
        crate::ui_controls::button::secondary(label)
            .id(widget::Id::new(id))
            .on_press_maybe(press)
            .into(),
    ])
    .spacing(space::S)
    .align_y(Alignment::Center)
    .into()
}

/// A labelled input with the one line under it that is about it, shown
/// together when the keyboard focuses the input.
pub(super) fn field<'a>(
    label: &'a str,
    input: impl Into<Element<'a, Message>>,
    note: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    crate::interaction::focus_group(
        widget::column::with_capacity(3)
            .push(design::caption(label))
            .push(input)
            .push_maybe(note)
            .spacing(space::XS),
    )
}

pub(super) fn error_note(message: &str) -> Element<'_, Message> {
    widget::text::caption(message)
        .size(design::TEXT_CAPTION)
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .class(cosmic::theme::Text::Custom(design::destructive_text))
        .into()
}

/// An error too long for a note, or with commands to select and copy, across
/// the whole dialog.
fn error_block<'a>(message: &'a str, id: &'static str) -> Element<'a, Message> {
    widget::container(
        widget::selectable_text(message)
            .size(design::TEXT_BODY)
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .width(Length::Fill)
            .class(cosmic::theme::Text::Custom(design::destructive_text)),
    )
    .id(widget::Id::new(id))
    .into()
}

/// The worktree dialog's first field, focused when it opens.
pub(super) fn worktree_dialog_focus_id() -> widget::Id {
    widget::Id::new("dialog.worktree.branch")
}

fn load_worktree_refs_task(
    dialog: uuid::Uuid,
    repository: PathBuf,
    token: CancellationToken,
) -> Task<Message> {
    if !crate::device::is_remote() && !repository.exists() {
        // Answered all the same, as Create may wait for it.
        return Task::done(cosmic::Action::App(Message::WorktreeRefsLoaded {
            dialog,
            result: Err("the repository's folder is missing".into()),
        }));
    }
    cosmic::task::future(async move {
        let result = tokio::task::spawn_blocking(move || {
            worktree_creation::load_branches(&repository, &token).map(Box::new)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
        Message::WorktreeRefsLoaded { dialog, result }
    })
}

/// Builds the canonical setup terminal recipe marked with
/// `CAGENTS_WORKTREE_SETUP=1` so upgrade/recovery never replays it automatically.
pub(super) fn worktree_setup_launch_recipe(
    working_directory: PathBuf,
    command: String,
) -> LaunchRecipe {
    let mut environment = BTreeMap::new();
    environment.insert("CAGENTS_WORKTREE_SETUP".to_owned(), "1".to_owned());
    let unset_environment = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    LaunchRecipe {
        program: "/bin/sh".to_owned(),
        arguments: vec!["-c".to_owned(), command],
        working_directory,
        environment,
        unset_environment,
    }
}

/// Says which copy patterns found nothing, by name for the first few. Setup
/// doesn't tell a missing file from a link or one it can't read.
fn nothing_to_copy(patterns: &[String]) -> String {
    const NAMED: usize = 3;
    let mut named = patterns
        .iter()
        .take(NAMED)
        .map(|pattern| format!("`{pattern}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if patterns.len() > NAMED {
        named.push_str(&format!(" and {} more", patterns.len() - NAMED));
    }
    format!(
        "Setup found nothing it can copy for {named}. It leaves out links and anything it can't read."
    )
}

/// What setup did besides starting its terminal, when it did anything, found
/// nothing to copy or held its commands back. The dialog that could trust them
/// has closed by then, so the notice names the commands that do.
fn worktree_setup_notice(
    prepared: &crate::worktree_setup::SetupPreparation,
) -> Option<TransientNotice> {
    let copied = prepared.copied.len();
    let skipped = prepared.skipped_paths.len();
    let mut message = Vec::new();
    if copied > 0 || skipped > 0 {
        let mut summary = format!(
            "Worktree setup copied {copied} {}",
            if copied == 1 { "file" } else { "files" }
        );
        if skipped > 0 {
            summary.push_str(&format!(" and left out {skipped}"));
        }
        summary.push('.');
        message.push(summary);
    }
    if !prepared.missing_patterns.is_empty() {
        message.push(nothing_to_copy(&prepared.missing_patterns));
    }
    if prepared.trust_required {
        message.push(
            "Its setup commands didn't run because you haven't trusted them. To run them, open a terminal in the worktree. Read them with `cagents work setup show`, trust them with `cagents work setup trust`, then enter `cagents work setup run .`"
                .to_owned(),
        );
    }
    if message.is_empty() {
        return None;
    }
    let message = message.join(" ");
    Some(if skipped > 0 || prepared.trust_required {
        TransientNotice::warning(Raised::Asked, message)
    } else {
        TransientNotice::success(Raised::Asked, message)
    })
}

fn worktree_setup_summary(plan: &crate::worktree_setup::SetupPlan) -> String {
    let mut parts = Vec::new();
    if !plan.copy.is_empty() {
        let n = plan.copy.len();
        parts.push(format!(
            "Copies {n} {}",
            if n == 1 { "path" } else { "paths" }
        ));
    }
    if !plan.commands.is_empty() {
        let n = plan.commands.len();
        parts.push(format!(
            "Runs {n} {}",
            if n == 1 { "command" } else { "commands" }
        ));
    }
    if parts.is_empty() {
        "No copy paths or commands configured".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn worktree_setup_section<'a>(
    setup: &'a WorktreeSetupView,
    editable: bool,
) -> Option<Element<'a, Message>> {
    match setup {
        WorktreeSetupView::Absent => None,
        WorktreeSetupView::Invalid(message) => Some(
            widget::container(
                widget::column::with_children(vec![
                    design::heading("Worktree setup (.cagents/worktree.toml)").into(),
                    widget::text::caption(format!(
                        "Config is invalid and will be skipped: {message}"
                    ))
                    .size(design::TEXT_CAPTION)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into(),
                ])
                .spacing(space::XS),
            )
            .padding(space::S)
            .width(Length::Fill)
            .class(design::surface(
                Some(design::control_surface_fill),
                [design::RADIUS_S; 4],
                true,
            ))
            .id(widget::Id::new("dialog.worktree.setup"))
            .into(),
        ),
        WorktreeSetupView::Ready {
            plan,
            trusted,
            skip,
            trusting,
            trust_error,
            ..
        } => {
            let mut items: Vec<Element<'a, Message>> = vec![
                widget::row::with_children(vec![
                    design::heading("Worktree setup").into(),
                    iced::widget::Space::new().width(Length::Fill).into(),
                    design::caption(".cagents/worktree.toml").into(),
                ])
                .align_y(Alignment::Center)
                .into(),
                design::caption(worktree_setup_summary(plan)).into(),
            ];
            if !skip {
                if !plan.copy.is_empty() {
                    let shown: Vec<&str> = plan.copy.iter().take(3).map(String::as_str).collect();
                    let extra = plan.copy.len().saturating_sub(shown.len());
                    let copy_line = if extra > 0 {
                        format!("Copy: {} (+{extra} more)", shown.join(", "))
                    } else {
                        format!("Copy: {}", shown.join(", "))
                    };
                    items.push(design::caption(copy_line).into());
                }
                if !plan.commands.is_empty() {
                    let shown: Vec<&str> =
                        plan.commands.iter().take(3).map(String::as_str).collect();
                    let extra = plan.commands.len().saturating_sub(shown.len());
                    let mut preview = shown.join("\n");
                    if extra > 0 {
                        preview.push_str(&format!("\n(+{extra} more)"));
                    }
                    items.push(
                        widget::text::caption(preview)
                            .font(iced::Font::MONOSPACE)
                            .size(design::TEXT_CAPTION)
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .into(),
                    );
                }
            }
            if let Some(error) = trust_error {
                items.push(error_note(error));
            }
            let status_note: Element<'a, Message> = if *skip {
                design::caption("Skipped for this worktree.").into()
            } else if plan.requires_trust() && !trusted {
                widget::text::caption(if plan.copy.is_empty() {
                    "Commands don't run until you trust them."
                } else {
                    "Commands don't run until you trust them. Files are copied either way."
                })
                .size(design::TEXT_CAPTION)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .into()
            } else if plan.requires_trust() {
                widget::text::caption("Trusted — runs in a setup terminal after creation.")
                    .size(design::TEXT_CAPTION)
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .class(cosmic::theme::Text::Custom(design::success_text))
                    .into()
            } else {
                design::caption("Copies files automatically after creation.").into()
            };
            let mut action_row: Vec<Element<'a, Message>> =
                vec![widget::container(status_note).width(Length::Fill).into()];
            if !skip && plan.requires_trust() && !trusted {
                action_row.push(
                    crate::ui_controls::button::secondary("Trust commands")
                        .instead("Trusting…", *trusting)
                        .id(widget::Id::new("dialog.worktree.setup.trust"))
                        .on_press_maybe(
                            (editable && !*trusting).then_some(Message::TrustWorktreeSetup),
                        )
                        .into(),
                );
            }
            action_row.push(
                crate::ui_controls::button::quiet("Skip setup")
                    .instead("Run setup", *skip)
                    .id(widget::Id::new("dialog.worktree.setup.skip"))
                    .on_press_maybe(
                        (editable && !*trusting).then_some(Message::ToggleWorktreeSetupSkip),
                    )
                    .into(),
            );
            items.push(
                widget::row::with_children(action_row)
                    .spacing(space::S)
                    .align_y(Alignment::Center)
                    .into(),
            );
            Some(
                widget::container(widget::column::with_children(items).spacing(space::XS))
                    .padding(space::S)
                    .width(Length::Fill)
                    .class(design::surface(
                        Some(design::control_surface_fill),
                        [design::RADIUS_S; 4],
                        true,
                    ))
                    .id(widget::Id::new("dialog.worktree.setup"))
                    .into(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::DeadRecord;
    use crate::repository::{
        WorktreeCreationOutcome, WorktreeOperationState, WorktreeProgressEvent,
        WorktreeProgressStage,
    };
    use crate::worktree_creation::{Project, Setup};

    struct Fixture {
        app: Cagents,
        project: ProjectId,
        _state: tempfile::TempDir,
    }

    /// An app with a durable journal and one Git project in the sidebar.
    fn fixture() -> Fixture {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let state = tempfile::tempdir().unwrap();
        let (session, _) = SessionRuntime::open(
            state.path().join("state.sqlite3"),
            crate::model::BootId::new("test"),
        )
        .unwrap();
        app.session = Some(session);
        let project = ProjectId::new();
        app.sidebar_model
            .projects
            .push(crate::sidebar::SidebarProject::new(
                project,
                RepositoryId::new(),
                "cagents".into(),
                "/repo".into(),
                Vec::new(),
                Vec::new(),
            ));
        let _ = app.update(Message::Sidebar(SidebarAction::NewWorktree {
            project_id: project,
            repository: PathBuf::from("/repo"),
        }));
        Fixture {
            app,
            project,
            _state: state,
        }
    }

    fn dialog(app: &Cagents) -> &WorktreeDialog {
        app.dialogs.worktree.as_ref().expect("the dialog is open")
    }

    /// The project has `setup`, which Create waits to hear.
    fn setup_read(app: &mut Cagents, setup: Option<Setup>) {
        setup_answered(app, Ok(setup));
    }

    fn setup_answered(app: &mut Cagents, setup: Result<Option<Setup>, String>) {
        let dialog = dialog(app).id;
        drop(app.update(Message::WorktreeProjectLoaded {
            dialog,
            result: Ok(Box::new(Project {
                managed_directory: ".worktrees".into(),
                setup,
            })),
        }));
    }

    /// The branches could not be read, so Create waits for them no longer.
    fn branches_unread(app: &mut Cagents) {
        let dialog = dialog(app).id;
        drop(app.update(Message::WorktreeRefsLoaded {
            dialog,
            result: Err("unread".into()),
        }));
    }

    fn resolution(app: &Cagents) -> OperationId {
        dialog(app)
            .resolving
            .as_ref()
            .expect("the request is resolving")
            .id
    }

    #[test]
    fn new_pr_checkout_retains_original_owner_through_resolution_worker_and_publication() {
        use crate::model::WorktreeId;
        use crate::repository::{
            BaseRevision, PrWorktreeCreationConsent, ValidatedBranchName, WorktreeLock,
            WorktreeRecord,
        };
        for boundary in [
            "submit",
            "resolved",
            "accepted",
            "lost",
            "changed",
            "published",
        ] {
            let Fixture {
                mut app,
                project,
                _state,
            } = fixture();
            drop(app.update(Message::CancelDialog));
            let (card, task) = app.add_pull_requests_card("/repo".into());
            drop(task);
            let mut loaded =
                crate::pull_request_review::test_support::loaded(Vec::new(), Vec::new());
            loaded.pull_request.head_repository =
                Some(crate::github::GitHubHeadRepository { name: "r".into() });
            loaded.pull_request.head_repository_owner = Some(crate::github::GitHubActor {
                login: "o".into(),
                name: None,
                is_bot: false,
            });
            let mut target = crate::pull_request_review::test_support::target(1);
            target.pull_request = Arc::new(loaded.pull_request.clone());
            let Some(CardRuntime::PullRequests(pane)) = app.cards.get_mut(&card) else {
                panic!("review");
            };
            drop(
                pane.review
                    .update(pull_request_review::Action::Open(target)),
            );
            let generation = pane.review.selection_generation();
            // This app owns a real review cache. Complete its miss before
            // answering the live load that the cache completion starts.
            drop(pane.review.update(pull_request_review::Action::Cached {
                generation,
                result: Ok(None),
            }));
            drop(pane.review.update(pull_request_review::Action::Loaded {
                generation,
                load: 1,
                result: Ok(Arc::new(loaded.clone())),
            }));
            assert!(matches!(
                pane.review.load_state(),
                pull_request_review::LoadState::Ready
            ));
            drop(pane.review.take_effects());
            drop(pane.review.update(pull_request_review::Action::Checkout));
            let effects = pane.review.take_effects();
            let [pull_request_review::Effect::Checkout(target)] = effects.as_slice() else {
                panic!("checkout");
            };
            let target = target.clone();
            let origin = super::super::pr_checkout_ui::PrCheckoutOrigin {
                card,
                project,
                generation,
                consent: PrWorktreeCreationConsent::new(
                    target.head_repository.clone().unwrap(),
                    ValidatedBranchName::parse(&target.head_ref_name).unwrap(),
                    target.head.clone(),
                    "origin".into(),
                    true,
                )
                .unwrap(),
                target,
                notice: "Reviewed PR".into(),
            };
            drop(app.open_worktree_dialog(
                project,
                "/repo".into(),
                WorktreeDraft {
                    branch: "origin/feature".into(),
                    pr_checkout: Some(origin.clone()),
                    ..Default::default()
                },
                None,
            ));
            let mut id = OperationId::new();
            if boundary != "submit" {
                setup_read(&mut app, None);
                // Accept but do not poll the read-only resolution Task.
                drop(app.update(Message::SubmitWorktree));
                id = resolution(&app);
            }
            let request = CreateWorktreeRequest {
                resolution_warnings: Vec::new(),
                replaces_missing: false,
                repository: "/repo".into(),
                managed_root: "/worktrees".into(),
                managed_ignore_root: None,
                destination: "/worktrees/feature".into(),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                base: BaseRevision::remote_ref("refs/remotes/origin/feature").unwrap(),
                track: true,
                operation_id: id,
                setup_intent: None,
            };
            if matches!(boundary, "accepted" | "lost" | "changed" | "published") {
                // Accept the actual operation Task and hold it before worker execution.
                drop(app.update(Message::WorktreeInputResolved {
                    project_id: project,
                    operation_id: id,
                    result: Ok(Box::new(request.clone())),
                }));
                assert!(app.worktree_operations[&id].pr_creation_running(card));
                assert_eq!(app.worktree_operations[&id].pr_origin(), Some(&origin));
                drop(app.update(Message::CloseCardUnasked(card)));
                assert!(app.cards.contains_key(&card));
            }
            if matches!(boundary, "lost" | "changed") {
                drop(app.update(Message::DeviceWorktreeLost {
                    operation: id,
                    generation: 1,
                    reason: "broken pipe".into(),
                }));
            }
            if boundary == "lost" {
                // The device goes on without this window, so the pane can
                // close, and that cancels nothing there.
                drop(app.update(Message::CloseCardUnasked(card)));
                drop(app.update(Message::CommitClose(card)));
                assert!(!app.cards.contains_key(&card));
                drop(app.catch_up_device_creations(false));
                drop(app.update(Message::CancelDialog));
                let operation = &app.worktree_operations[&id];
                assert!(operation.pr_origin().is_none());
                assert!(operation.outdated_origin_for_test().is_none());
                assert!(!operation.pr_cancellation_for_test().unwrap().is_cancelled());
                continue;
            }
            // Deliver same-OID metadata adoption through the actual App reducer behind the dialog.
            loaded.pull_request.head_ref_name = "renamed".into();
            drop(app.update(Message::PullRequestReview {
                card,
                action: pull_request_review::Action::Loaded {
                    generation,
                    load: 1,
                    result: Ok(Arc::new(loaded)),
                },
            }));
            match boundary {
                "submit" => {
                    drop(app.update(Message::SubmitWorktree));
                    assert!(dialog(&app).error.is_some());
                    assert!(dialog(&app).resolving.is_none());
                }
                "resolved" => {
                    drop(app.update(Message::WorktreeInputResolved {
                        project_id: project,
                        operation_id: id,
                        result: Ok(Box::new(request.clone())),
                    }));
                    assert!(dialog(&app).error.is_some());
                }
                "changed" => {
                    // It goes on there too, and says what changed once ready.
                    let operation = &app.worktree_operations[&id];
                    assert!(operation.pr_origin().is_none());
                    assert_eq!(operation.outdated_origin_for_test(), Some(&origin));
                    assert!(operation.failure().is_some());
                }
                _ => assert!(
                    app.worktree_operations[&id]
                        .pr_cancellation_for_test()
                        .unwrap()
                        .is_cancelled()
                ),
            }
            if boundary == "published" {
                // Substitute only a completed journal report; this checks reducer publication, not a live Git worker.
                let outcome = WorktreeCreationOutcome::Created {
                    worktree: WorktreeRecord {
                        id: WorktreeId::new(),
                        path: request.destination.clone(),
                        created_at_unix_ms: None,
                        head_oid: Some(origin.target.head.as_str().into()),
                        branch: Some("refs/heads/feature".into()),
                        detached: false,
                        bare: false,
                        lock: WorktreeLock {
                            locked: false,
                            reason: None,
                        },
                        prunable_reason: None,
                    },
                    warnings: Vec::new(),
                };
                drop(app.finish_worktree_operation(
                    id,
                    1,
                    Ok(crate::repository::WorktreeOperationReport {
                        operation_id: id,
                        generation: 1,
                        request: Some(request.clone()),
                        state: WorktreeOperationState::Created,
                        outcome: Some(outcome.clone()),
                        detail: "Created".into(),
                        created_at_unix_ms: 1,
                    }),
                ));
                let active = app.active_workspace.clone();
                let count = app.sidebar_model.project(project).unwrap().worktrees.len();
                let WorktreeCreationOutcome::Created { worktree, warnings } = outcome else {
                    unreachable!();
                };
                drop(app.update(Message::PrWorktreeCreated {
                    creation: id,
                    origin: Box::new(origin),
                    repository: request.repository,
                    worktree,
                    warnings,
                }));
                assert_eq!(app.active_workspace, active);
                assert_eq!(
                    app.sidebar_model.project(project).unwrap().worktrees.len(),
                    count
                );
                assert!(
                    app.status
                        .as_ref()
                        .unwrap()
                        .message
                        .contains("changed while it was being made")
                );
                assert!(app.notice_stands(NoticeKey::WorktreeCreate(id)));
            }
            if matches!(boundary, "submit" | "resolved") {
                assert!(app.worktree_operations.is_empty());
            }
        }
    }

    #[test]
    fn submitting_without_a_valid_branch_explains_why_and_starts_nothing() {
        let Fixture { mut app, .. } = fixture();
        let _ = app.update(Message::SubmitWorktree);
        let error = dialog(&app)
            .error
            .clone()
            .expect("empty input is explained");
        assert_eq!(error.field, Some(WorktreeField::Branch));
        assert!(dialog(&app).resolving.is_none());

        let _ = app.update(Message::WorktreeBranchChanged("feature..one".into()));
        assert!(
            dialog(&app).error.is_none(),
            "editing the field clears what was said about it"
        );
        let _ = app.update(Message::SubmitWorktree);
        let error = dialog(&app).error.clone().unwrap();
        assert_eq!(error.field, Some(WorktreeField::Branch));
        assert_eq!(error.message, "“feature..one” is not a valid branch name.");
        assert!(dialog(&app).resolving.is_none());
        assert!(app.worktree_operations.is_empty());
    }

    /// The dialog stays open and read-only while Git resolves the request,
    /// and a refusal comes back into it with everything that was typed
    /// (#499).
    #[test]
    fn a_refused_request_returns_to_the_dialog_with_its_input() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("main".into()));
        let _ = app.update(Message::ToggleWorktreeAdvanced);
        let _ = app.update(Message::WorktreeBaseChanged("develop".into()));
        let _ = app.update(Message::ToggleWorktreeAdvanced);
        branches_unread(&mut app);
        setup_read(&mut app, None);
        let _ = app.update(Message::SubmitWorktree);
        let id = resolution(&app);
        assert!(
            app.worktree_operations.is_empty(),
            "no sidebar row before the request resolves"
        );

        let _ = app.update(Message::WorktreeBranchChanged("typed while busy".into()));
        let _ = app.update(Message::SubmitWorktree);
        assert_eq!(dialog(&app).draft.branch, "main");
        assert_eq!(resolution(&app), id, "a second submit starts nothing");

        let refusal = WorktreeInputError::from_resolution(
            &ValidationError::InvalidBase("main already exists; clear Base branch".into()).into(),
            &dialog(&app).draft,
        );
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: OperationId::new(),
            result: Err(WorktreeInputError::general("stale")),
        });
        assert_eq!(
            resolution(&app),
            id,
            "another resolution's answer is ignored"
        );

        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: id,
            result: Err(refusal.clone()),
        });
        let dialog = dialog(&app);
        assert!(dialog.resolving.is_none());
        assert_eq!(dialog.error.as_ref(), Some(&refusal));
        assert_eq!(refusal.field, Some(WorktreeField::Base));
        assert!(dialog.advanced, "the field the error is about is shown");
        assert_eq!(
            dialog.draft,
            WorktreeDraft {
                base: "develop".into(),
                ..WorktreeDraft::branch("main")
            }
        );
        assert!(app.worktree_operations.is_empty());
    }

    #[test]
    fn cancelling_a_resolution_stops_it_and_drops_its_answer() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
        setup_read(&mut app, None);
        let _ = app.update(Message::SubmitWorktree);
        let id = resolution(&app);
        let token = dialog(&app).resolving.as_ref().unwrap().token.clone();
        let _ = app.update(Message::CancelDialog);
        assert!(app.dialogs.worktree.is_none());
        assert!(token.is_cancelled());

        // A new dialog is not answered by the old resolution.
        let _ = app.update(Message::Sidebar(SidebarAction::NewWorktree {
            project_id: project,
            repository: PathBuf::from("/repo"),
        }));
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: id,
            result: Err(WorktreeInputError::general("cancelled")),
        });
        assert!(dialog(&app).error.is_none());
        assert!(app.worktree_operations.is_empty());
    }

    fn escape(captured: bool) -> Message {
        let key = keyboard::Key::Named(keyboard::key::Named::Escape);
        Message::KeyEvent {
            event: keyboard::Event::KeyPressed {
                key: key.clone(),
                modified_key: key,
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            },
            captured,
        }
    }

    /// A long Git error scrolls with the fields; Cancel and Create stay in
    /// reach at the scaled minimum window, with the options open too.
    #[test]
    fn worktree_actions_stay_in_reach_beside_a_long_error() {
        use super::super::dialog_ui::tests::{assert_actions_stay_in_reach, long_message};
        let Fixture {
            mut app, _state, ..
        } = fixture();
        let dialog = app.dialogs.worktree.as_mut().unwrap();
        dialog.draft.branch = "feature/topic".into();
        dialog.advanced = true;
        dialog.error = Some(WorktreeInputError {
            field: None,
            message: long_message(),
            detail: None,
            existing: None,
            restarts: None,
            dead: None,
            branch_exists: false,
        });
        assert_actions_stay_in_reach(
            || super::super::dialog_ui::overlay(app.worktree_dialog_view().unwrap().0, None, 1.0),
            &["dialog.worktree.cancel", "dialog.worktree.create"].map(widget::Id::new),
        );
    }

    /// An error about the request as a whole starts in view when the open
    /// options already fill the dialog, beside the Branch field that takes
    /// the cursor, rather than below the fold.
    #[test]
    fn a_request_error_starts_in_view_with_the_options_open() {
        use super::super::dialog_ui::tests::{
            SCALED_MINIMUM_WINDOW, action_geometry, long_message,
        };
        let Fixture {
            mut app, _state, ..
        } = fixture();
        let dialog = app.dialogs.worktree.as_mut().unwrap();
        dialog.draft.branch = "feature/topic".into();
        dialog.advanced = true;
        dialog.error = Some(WorktreeInputError {
            field: None,
            message: long_message(),
            detail: None,
            existing: None,
            restarts: None,
            dead: None,
            branch_exists: false,
        });
        let (_, viewport, content, error) = action_geometry(
            super::super::dialog_ui::overlay(app.worktree_dialog_view().unwrap().0, None, 1.0),
            SCALED_MINIMUM_WINDOW,
            &widget::Id::new("dialog.worktree.error"),
        );
        assert!(content > viewport.height, "the body scrolls");
        assert!(error.height > 0.0, "the error is shown");
        assert!(
            error.y >= viewport.y
                && error.y + 2.0 * design::TEXT_BODY <= viewport.y + viewport.height,
            "the error starts in view: {error:?} in {viewport:?}"
        );
    }

    /// The commands of a refusal get the dialog's width below the sentence and
    /// its button, which stays whole.
    #[test]
    fn a_long_way_out_goes_below_the_button_at_the_scaled_minimum_window() {
        use super::super::dialog_ui::tests::{
            SCALED_MINIMUM_WINDOW, action_geometry, long_message,
        };
        let Fixture {
            mut app, _state, ..
        } = fixture();
        let dialog = app.dialogs.worktree.as_mut().unwrap();
        dialog.draft.branch = "feature/topic".into();
        let place = PathBuf::from(format!("/elsewhere/{}", "topic".repeat(20)));
        dialog.error = Some(WorktreeInputError {
            detail: Some(long_message()),
            dead: Some(place.clone()),
            ..WorktreeInputError::at(
                WorktreeField::Branch,
                format!(
                    "Git's record of the worktree at {} wasn't removed.",
                    place.display()
                ),
            )
        });
        let geometry = |window, id: &'static str| {
            let (_, viewport, _, bounds) = action_geometry(
                super::super::dialog_ui::overlay(app.worktree_dialog_view().unwrap().0, None, 1.0),
                window,
                &widget::Id::new(id),
            );
            (viewport, bounds)
        };
        let remove = "dialog.worktree.remove-dead";
        let (_, natural) = geometry(iced::Size::new(1200.0, 900.0), remove);
        let (viewport, button) = geometry(SCALED_MINIMUM_WINDOW, remove);
        assert!(natural.width > 0.0, "{natural:?}");
        assert_eq!(button.size(), natural.size());
        assert!(
            button.x + button.width <= viewport.x + viewport.width,
            "{button:?} in {viewport:?}"
        );
        let (_, detail) = geometry(SCALED_MINIMUM_WINDOW, "dialog.worktree.error-detail");
        assert!(
            detail.y >= button.y + button.height,
            "{detail:?} below {button:?}"
        );
        assert!(
            detail.x < button.x && detail.x + detail.width >= button.x + button.width - 1.0,
            "{detail:?} is as wide as the note and {button:?}"
        );
    }

    /// Escape closes the dialog on the first press although its focused
    /// field captures the key to blur itself, and stops a running
    /// resolution.
    #[test]
    fn escape_from_a_focused_field_closes_the_dialog() {
        let Fixture { mut app, .. } = fixture();
        // Under a dialog mounted above the form, the key is not the form's.
        app.settings_ui.reset_confirm = true;
        let _ = app.update(escape(true));
        assert!(app.dialogs.worktree.is_some());
        app.settings_ui.reset_confirm = false;

        let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
        setup_read(&mut app, None);
        let _ = app.update(Message::SubmitWorktree);
        let token = dialog(&app).resolving.as_ref().unwrap().token.clone();
        let _ = app.update(escape(true));
        assert!(app.dialogs.worktree.is_none());
        assert!(token.is_cancelled());
    }

    fn request(id: OperationId) -> CreateWorktreeRequest {
        CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            replaces_missing: false,
            setup_intent: None,
            repository: "/repo".into(),
            managed_root: "/".into(),
            managed_ignore_root: None,
            destination: "/one".into(),
            branch: crate::repository::ValidatedBranchName::parse("feature/one").unwrap(),
            base: crate::repository::BaseRevision::object_id("a".repeat(40)).unwrap(),
            track: false,
            operation_id: id,
        }
    }

    /// Settles a creation as the journal does when Git created nothing.
    fn not_created(app: &mut Cagents, id: OperationId, detail: &str) {
        let _ = app.finish_worktree_operation(
            id,
            1,
            Ok(crate::repository::WorktreeOperationReport {
                operation_id: id,
                generation: 1,
                request: Some(request(id)),
                state: WorktreeOperationState::NotCreated,
                outcome: None,
                detail: detail.into(),
                created_at_unix_ms: 0,
            }),
        );
    }

    /// A chat's worktree is made again only on a branch there is: a name Git
    /// doesn't know would start a new branch without the chat's commits.
    #[test]
    fn a_returning_chat_takes_only_a_branch_there_is() {
        use crate::repository::{BaseRevision, ValidatedBranchName};
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        let chat = super::super::resume_ui::ReturningChat::for_test(Some("feature/one"));
        drop(app.open_worktree_dialog(
            project,
            "/repo".into(),
            WorktreeDraft {
                destination: "/one".into(),
                recreates: Some("one".into()),
                resumes: Some(chat),
                ..WorktreeDraft::branch("feature/one")
            },
            None,
        ));
        assert!(app.worktree_dialog_view().is_some());
        setup_read(&mut app, None);
        let answer = |app: &mut Cagents, base| {
            drop(app.update(Message::SubmitWorktree));
            let id = resolution(app);
            drop(app.update(Message::WorktreeInputResolved {
                project_id: project,
                operation_id: id,
                result: Ok(Box::new(CreateWorktreeRequest {
                    base,
                    ..request(id)
                })),
            }));
            id
        };
        let id = answer(&mut app, BaseRevision::object_id("a".repeat(40)).unwrap());
        let error = dialog(&app).error.as_ref().expect("it is refused");
        assert_eq!(error.field, Some(WorktreeField::Branch));
        assert!(
            error.message.contains("feature/one no longer exists"),
            "{}",
            error.message
        );
        assert!(!app.worktree_operations.contains_key(&id));

        let branch = ValidatedBranchName::parse("feature/one").unwrap();
        let id = answer(&mut app, BaseRevision::LocalBranch(branch));
        assert!(app.dialogs.worktree.is_none());
        assert!(app.worktree_operations.contains_key(&id));
    }

    /// A merged pull request often took the chat's branch along. It is started
    /// again only once the person says so, and no remote may still have it.
    #[test]
    fn a_chats_gone_branch_starts_again_only_when_asked() {
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        let chat = super::super::resume_ui::ReturningChat::for_test(Some("feature/one"));
        drop(app.open_worktree_dialog(
            project,
            "/repo".into(),
            WorktreeDraft {
                destination: "/one".into(),
                recreates: Some("one".into()),
                resumes: Some(chat),
                ..WorktreeDraft::branch("feature/one")
            },
            None,
        ));
        setup_read(&mut app, None);
        // The form took it for one there is, until the request looked.
        app.dialogs.worktree.as_mut().unwrap().existing = Some("feature/one".into());
        let answer = |app: &mut Cagents, asked: Message, unreachable: bool| {
            drop(app.update(asked));
            let id = resolution(app);
            let mut new = request(id);
            new.resolution_warnings
                .extend(unreachable.then(unreachable_remote));
            drop(app.update(Message::WorktreeInputResolved {
                project_id: project,
                operation_id: id,
                result: Ok(Box::new(new)),
            }));
            app.worktree_operations.contains_key(&id)
        };
        for _ in 0..2 {
            assert!(!answer(&mut app, Message::SubmitWorktree, false));
            let error = dialog(&app).error.as_ref().expect("it is refused");
            assert_eq!(error.restarts.as_deref(), Some("feature/one"));
            assert!(
                error
                    .message
                    .contains("from commit aaaaaaaa, which may not have"),
                "{}",
                error.message
            );
            assert!(app.worktree_dialog_view().is_some());
        }
        assert!(!answer(&mut app, Message::RestartWorktreeBranch, true));
        let error = dialog(&app).error.as_ref().expect("it is refused");
        assert_eq!(error.restarts, None, "a remote may still have it");

        // Another name takes the agreement back, though it is changed back.
        for typed in ["feature/on", "feature/one"] {
            drop(app.update(Message::WorktreeBranchChanged(typed.into())));
        }
        assert!(!answer(&mut app, Message::SubmitWorktree, false));
        assert!(answer(&mut app, Message::RestartWorktreeBranch, false));
        assert!(app.dialogs.worktree.is_none());
    }

    /// What Git says of a remote it couldn't ask.
    fn unreachable_remote() -> crate::process::ProcessFailure {
        crate::process::ProcessFailure {
            kind: crate::process::ProcessFailureKind::TimedOut,
            program: "git".into(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: "Could not check origin".into(),
            started: true,
        }
    }

    /// What the dialog says of a name that no branch has.
    #[test]
    fn a_branch_that_isnt_there_is_told_from_a_mistyped_or_unchecked_one() {
        let chat = super::super::resume_ui::ReturningChat::for_test(Some("feature/one"));
        let mut asked = request(OperationId::new());
        let said = |asked: &CreateWorktreeRequest| no_branch(&chat, asked).message;
        assert!(said(&asked).contains("no longer exists"));
        asked.resolution_warnings.push(unreachable_remote());
        assert!(said(&asked).contains("not every remote could be asked"));
        asked.resolution_warnings.clear();
        asked.branch = crate::repository::ValidatedBranchName::parse("feature/onne").unwrap();
        assert_eq!(
            said(&asked),
            "There is no branch feature/onne. Check its name."
        );
    }

    /// The creation of a worktree a chat waits for, as started by its dialog.
    fn returning_creation(app: &mut Cagents, project: ProjectId) -> OperationId {
        let id = OperationId::new();
        drop(app.start_worktree_operation(
            project,
            request(id),
            Some(WorktreeDraft {
                resumes: Some(super::super::resume_ui::ReturningChat::for_test(Some(
                    "feature/one",
                ))),
                ..WorktreeDraft::branch("feature/one")
            }),
        ));
        id
    }

    /// The chat goes on in the worktree made for it, unless the person
    /// cancelled, even when Git had finished before that reached it.
    #[tokio::test]
    async fn a_cancelled_creation_resumes_no_chat_though_git_finished_first() {
        use cosmic::iced::futures::StreamExt;
        for cancelled in [false, true] {
            let Fixture {
                mut app,
                project,
                _state,
            } = fixture();
            app.dialogs.worktree = None;
            let id = returning_creation(&mut app, project);
            if cancelled {
                drop(app.cancel_worktree_operation(id));
            }
            let done = app.finish_worktree_operation(
                id,
                1,
                Ok(crate::repository::WorktreeOperationReport {
                    operation_id: id,
                    generation: 1,
                    request: Some(request(id)),
                    state: WorktreeOperationState::Created,
                    outcome: Some(WorktreeCreationOutcome::Created {
                        worktree: crate::repository::WorktreeRecord {
                            id: crate::repository::stable_worktree_id(Path::new("/one")),
                            path: "/one".into(),
                            branch: Some("refs/heads/feature/one".into()),
                            head_oid: None,
                            detached: false,
                            bare: false,
                            lock: Default::default(),
                            prunable_reason: None,
                            created_at_unix_ms: None,
                        },
                        warnings: Vec::new(),
                    }),
                    detail: String::new(),
                    created_at_unix_ms: 0,
                }),
            );
            let mut replies = iced::runtime::task::into_stream(done).unwrap();
            let resumes = loop {
                let reply = replies.next().await.expect("the worktree is entered");
                if let iced::runtime::Action::Output(cosmic::Action::App(
                    Message::WorktreeCreated { resumes, .. },
                )) = reply
                {
                    break resumes;
                }
            };
            assert_eq!(resumes.is_some(), !cancelled);
            let told = app
                .notices
                .entries
                .iter()
                .any(|entry| entry.notice.message.contains("the chat wasn't resumed"));
            assert_eq!(told, cancelled);
        }
    }

    /// A creation that failed says what became of the chat waiting for it.
    #[test]
    fn a_failed_creation_says_its_chat_was_not_resumed() {
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        app.dialogs.worktree = None;
        let id = returning_creation(&mut app, project);
        not_created(&mut app, id, "The disk is full");
        assert_eq!(
            app.worktree_operations[&id].failure(),
            Some("The disk is full. The chat wasn't resumed.")
        );
    }

    /// A folder deleted without Git leaves a record that can hold work. The
    /// dialog says so, without advice it has no field for.
    #[test]
    fn a_returning_chat_replaces_no_record_that_holds_work() {
        use crate::repository::test_fixture::git::git;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let (repository, worktree) = (root.join("repo"), root.join("topic"));
        std::fs::create_dir(&repository).unwrap();
        git(&repository, &["init", "-q", "-b", "main"]);
        git(
            &repository,
            &["commit", "-q", "--allow-empty", "-m", "Start"],
        );
        let path = worktree.to_str().unwrap();
        git(&repository, &["worktree", "add", "-q", "-b", "topic", path]);
        std::fs::write(worktree.join("new.txt"), "only staged").unwrap();
        git(&worktree, &["add", "new.txt"]);
        std::fs::remove_dir_all(&worktree).unwrap();

        // One on no branch, whose commit only its record names.
        let detached = root.join("detached");
        let loose = detached.to_str().unwrap();
        git(&repository, &["branch", "other"]);
        git(
            &repository,
            &["worktree", "add", "-q", "--detach", loose, "main"],
        );
        git(
            &detached,
            &["commit", "-q", "--allow-empty", "-m", "On no branch"],
        );
        std::fs::remove_dir_all(&detached).unwrap();

        let said = |branch: &str, path: &str, resumes| {
            let refusal = Refusal::from(
                RepositoryService::system("git")
                    .resolve_worktree_request(
                        &WorktreeInput {
                            repository: repository.clone(),
                            input: branch.into(),
                            base: String::new(),
                            managed_directory: ".worktrees".into(),
                            destination: path.into(),
                            operation_id: OperationId::new(),
                        },
                        &CancellationToken::new(),
                    )
                    .unwrap_err(),
            );
            let draft = WorktreeDraft {
                destination: path.into(),
                resumes,
                ..WorktreeDraft::branch(branch)
            };
            WorktreeInputError::from_resolution(&refusal, &draft).message
        };
        for (branch, path, holds, way_on) in [
            (
                "topic",
                path,
                "still keeps staged changes",
                "git worktree repair",
            ),
            (
                "other",
                loose,
                "has 1 commit on no branch",
                "git branch NAME",
            ),
        ] {
            let plain = said(branch, path, None);
            assert!(plain.contains("another destination"), "{plain}");
            let chat = super::super::resume_ui::ReturningChat::for_test(Some(branch));
            let said = said(branch, path, Some(chat));
            assert!(said.contains(holds), "{said}");
            assert!(said.contains(way_on), "{said}");
            assert!(!said.contains("To leave it as it is"), "{said}");
            assert!(!said.contains("another destination"), "{said}");
        }
    }

    /// A resolved request closes the dialog and becomes a creation row; if the
    /// creation then fails cleanly, the row reopens the same input, and goes
    /// only once that input resolves again (#499).
    #[test]
    fn a_failed_creation_reopens_its_input_in_the_dialog() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
        let _ = app.update(Message::ToggleWorktreeAdvanced);
        let _ = app.update(Message::WorktreeDestinationChanged("../one".into()));
        setup_read(&mut app, None);
        let _ = app.update(Message::SubmitWorktree);
        let id = resolution(&app);
        let draft = dialog(&app).draft.clone();
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: id,
            result: Ok(Box::new(request(id))),
        });
        assert!(app.dialogs.worktree.is_none());
        assert!(app.worktree_operations[&id].reopenable_draft().is_none());

        not_created(
            &mut app,
            id,
            "fatal: a branch named 'feature/one' already exists",
        );
        assert!(app.sidebar_model.projects[0].operations[0].reopenable);

        let _ = app.update(Message::Sidebar(SidebarAction::EditWorktreeOperation(id)));
        let shown = dialog(&app);
        assert_eq!(shown.draft, draft);
        assert!(shown.advanced);
        assert!(shown.resolving.is_none());
        assert_eq!(
            shown.error.as_ref().map(|error| error.message.as_str()),
            Some("fatal: a branch named 'feature/one' already exists.")
        );
        let _ = app.update(Message::CancelDialog);
        assert!(
            app.worktree_operations.contains_key(&id),
            "cancelling the reopened dialog keeps the failure"
        );

        let _ = app.update(Message::Sidebar(SidebarAction::EditWorktreeOperation(id)));
        let _ = app.update(Message::WorktreeBranchChanged("feature/two".into()));
        setup_read(&mut app, None);
        let _ = app.update(Message::SubmitWorktree);
        let retry = resolution(&app);
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: retry,
            result: Ok(Box::new(request(retry))),
        });
        assert!(!app.worktree_operations.contains_key(&id));
        assert!(app.worktree_operations.contains_key(&retry));
    }

    /// The messages of the notices the status bar still says.
    fn answers(app: &Cagents) -> Vec<String> {
        app.notices
            .answers()
            .map(|entry| entry.notice.message.clone())
            .collect()
    }

    /// The notices whose key is of a creation.
    fn creation_notices(app: &Cagents) -> usize {
        app.notices
            .recent()
            .filter(|entry| matches!(entry.notice.key, Some(NoticeKey::WorktreeCreate(_))))
            .count()
    }

    /// The row of a failed creation can be out of sight, so a notice names the
    /// branch and the reason, and leads back to what was typed. It goes once
    /// that is created again.
    #[test]
    fn a_failed_creation_is_told_wherever_the_person_is() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let draft = WorktreeDraft::branch("feature/one");
        let _ = app.start_worktree_operation(project, request(id), Some(draft.clone()));
        assert_eq!(creation_notices(&app), 0);
        not_created(
            &mut app,
            id,
            "Preparing worktree\nfatal: the disk is full\n\nwhile writing",
        );

        assert_eq!(
            answers(&app),
            ["Couldn't create a worktree for feature/one: fatal: the disk is full."]
        );
        let entry = app.notices.answers().next().unwrap();
        assert_eq!(
            entry.notice.details.as_deref(),
            Some("Preparing worktree\nwhile writing")
        );
        assert_eq!(entry.notice.severity, NoticeSeverity::Error);
        assert_eq!(app.logged_actions(entry).len(), 1);

        let _ = app.update(Message::Sidebar(SidebarAction::EditWorktreeOperation(id)));
        assert_eq!(dialog(&app).draft, draft);
        let _ = app.update(Message::SubmitWorktree);
        assert_eq!(creation_notices(&app), 1, "nothing was created again yet");
        let retry = resolution(&app);
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: retry,
            result: Ok(Box::new(request(retry))),
        });
        assert_eq!(creation_notices(&app), 0);
    }

    /// The Worktrees pane's row says the reason too: once it was read there
    /// the status bar stops, and Notices keeps it until the row is dismissed.
    #[test]
    fn a_failed_creation_read_on_its_row_leaves_the_status_bar() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let _ = app.start_worktree_operation(
            project,
            request(id),
            Some(WorktreeDraft::branch("feature/one")),
        );
        not_created(&mut app, id, "network");
        drop(app.update_worktrees_ui(crate::worktrees_ui::Action::CreationReasonShown(id)));
        assert_eq!(answers(&app), Vec::<String>::new());
        assert_eq!(creation_notices(&app), 1);

        let _ = app.dismiss_worktree_operation(id);
        assert_eq!(creation_notices(&app), 0);
    }

    #[test]
    fn a_cancelled_creation_raises_no_notice() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let _ = app.start_worktree_operation(
            project,
            request(id),
            Some(WorktreeDraft::branch("feature/one")),
        );
        let _ = app.cancel_worktree_operation(id);
        not_created(&mut app, id, "termination requested before Git");
        assert_eq!(creation_notices(&app), 0);
    }

    /// Only a creation the journal settled as not created is offered back:
    /// any other ending may have left something behind.
    #[test]
    fn an_unsettled_failure_is_not_reopened() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let _ = app.start_worktree_operation(
            project,
            request(id),
            Some(WorktreeDraft::branch("feature/one")),
        );
        let _ = app.finish_worktree_operation(id, 1, Err("worker lost".into()));
        assert!(!app.sidebar_model.projects[0].operations[0].reopenable);
        let entry = app.notices.answers().next().unwrap();
        assert_eq!(
            entry.notice.message,
            "Couldn't confirm that a worktree for feature/one was created: worker lost."
        );
        assert!(app.logged_actions(entry).is_empty());
        let _ = app.update(Message::Sidebar(SidebarAction::RetryWorktreeOperation(id)));
        assert!(app.dialogs.worktree.is_none());
    }

    #[test]
    fn retrying_a_failed_creation_resubmits_its_input() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let _ = app.start_worktree_operation(
            project,
            request(id),
            Some(WorktreeDraft::branch("feature/one")),
        );
        not_created(&mut app, id, "network");

        let _ = app.update(Message::Sidebar(SidebarAction::RetryWorktreeOperation(id)));
        let shown = dialog(&app);
        assert_eq!(shown.draft, WorktreeDraft::branch("feature/one"));
        assert!(shown.error.is_none());
        assert!(shown.submit_when_loaded, "retry submits straight away");
        setup_read(&mut app, None);
        assert!(dialog(&app).resolving.is_some());
        assert!(app.worktree_operations.contains_key(&id));
    }

    fn setup() -> Setup {
        Setup {
            primary: "/repo".into(),
            plan: crate::worktree_setup::SetupPlan {
                copy: vec![".env".into()],
                commands: vec!["mise trust".into()],
                fingerprint: "abc123".into(),
            },
            trusted: false,
        }
    }

    /// Create pressed before the project's setup is read waits for it, so
    /// that the worktree gets it.
    #[test]
    fn a_create_waits_for_the_setup_it_would_leave_out() {
        let Fixture { mut app, .. } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
        let _ = app.update(Message::SubmitWorktree);
        assert!(dialog(&app).busy());
        assert!(dialog(&app).resolving.is_none());

        setup_read(&mut app, Some(setup()));
        assert!(dialog(&app).resolving.is_some());
        assert!(!dialog(&app).setup_intent().unwrap().skip);
    }

    /// Create may be pressed before the setup file turns out to be invalid,
    /// and the dialog closes, so the finished worktree comes with a warning.
    #[tokio::test]
    async fn an_invalid_setup_is_told_once_the_worktree_is_made() {
        use crate::repository::{WorktreeLock, WorktreeRecord};
        use cosmic::iced::futures::StreamExt;
        for skipped in [false, true] {
            let Fixture {
                mut app,
                project,
                _state,
            } = fixture();
            let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
            app.dialogs.worktree.as_mut().unwrap().draft.skip_setup = skipped;
            let _ = app.update(Message::SubmitWorktree);
            setup_answered(&mut app, Err("expected `=`".into()));
            let id = resolution(&app);
            let _ = app.update(Message::WorktreeInputResolved {
                project_id: project,
                operation_id: id,
                result: Ok(Box::new(request(id))),
            });
            let created = app.finish_worktree_operation(
                id,
                1,
                Ok(crate::repository::WorktreeOperationReport {
                    operation_id: id,
                    generation: 1,
                    request: Some(request(id)),
                    state: WorktreeOperationState::Created,
                    outcome: Some(WorktreeCreationOutcome::Created {
                        worktree: WorktreeRecord {
                            id: crate::model::WorktreeId::new(),
                            path: "/one".into(),
                            created_at_unix_ms: None,
                            head_oid: None,
                            branch: Some("refs/heads/feature/one".into()),
                            detached: false,
                            bare: false,
                            lock: WorktreeLock::default(),
                            prunable_reason: None,
                        },
                        warnings: Vec::new(),
                    }),
                    detail: "created".into(),
                    created_at_unix_ms: 0,
                }),
            );
            let sent: Vec<_> = iced::runtime::task::into_stream(created)
                .expect("the worktree is published")
                .collect()
                .await;
            let setup = sent.into_iter().find_map(|action| match action {
                iced::runtime::Action::Output(cosmic::Action::App(
                    message @ Message::WorktreeSetupPrepared { .. },
                )) => Some(message),
                _ => None,
            });
            assert_eq!(setup.is_none(), skipped);
            let Some(setup) = setup else {
                continue;
            };
            drop(app.update(setup));
            let notice = &app.notices.entries.back().expect("a notice").notice;
            assert_eq!(notice.severity, NoticeSeverity::Warning);
            assert!(notice.message.starts_with("Created the worktree, but"));
            assert!(
                notice.details.as_deref().is_some_and(
                    |details| details.contains("worktree.toml can't be used: expected")
                )
            );
        }
    }

    /// Trying again leaves the setup out as the first try did, also after a
    /// try that found no setup to leave out.
    #[test]
    fn a_retry_keeps_the_setup_skipped() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
        setup_read(&mut app, Some(setup()));
        let _ = app.update(Message::ToggleWorktreeSetupSkip);
        let _ = app.update(Message::SubmitWorktree);
        let mut id = resolution(&app);
        for setup in [Ok(None), Err("expected `=`".to_owned())] {
            let _ = app.update(Message::WorktreeInputResolved {
                project_id: project,
                operation_id: id,
                result: Ok(Box::new(request(id))),
            });
            not_created(&mut app, id, "network");
            let _ = app.update(Message::Sidebar(SidebarAction::RetryWorktreeOperation(id)));
            setup_answered(&mut app, setup);
            id = resolution(&app);
        }
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: id,
            result: Ok(Box::new(request(id))),
        });
        not_created(&mut app, id, "network");

        let _ = app.update(Message::Sidebar(SidebarAction::RetryWorktreeOperation(id)));
        setup_read(&mut app, Some(setup()));
        assert!(dialog(&app).resolving.is_some());
        let intent = dialog(&app).setup_intent().unwrap();
        assert!(intent.skip);

        // Trusting the commands still asks for them.
        let _ = app.update(Message::WorktreeSetupTrusted {
            dialog: dialog(&app).id,
            fingerprint: "abc123".into(),
            result: Ok(()),
        });
        assert!(!dialog(&app).setup_intent().unwrap().skip);
    }

    /// A pull request's checkout that is ready while this dialog is open
    /// waits until it closes, and leaves what was typed alone.
    #[test]
    fn a_prepared_checkout_waits_for_the_open_dialog() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("feature/one".into()));
        let opened = dialog(&app).id;
        let _ = app.update(Message::PullRequestCheckoutReady {
            card: CardId::new(),
            preparation: OperationId::new(),
            project,
            generation: 0,
            target: Box::new(pull_request_review::CheckoutTarget::read_only(
                "/repo".into(),
                7,
                crate::repository::Oid::parse("a".repeat(40)).unwrap(),
            )),
            result: Err("the fixture preparation ended".into()),
        });
        assert_eq!(dialog(&app).id, opened);
        assert_eq!(dialog(&app).draft.branch, "feature/one");
        assert_eq!(app.deferred_navigation.len(), 1);
        let _ = app.update(Message::CancelDialog);
        assert!(app.deferred_navigation.is_empty());
    }

    /// A creation started from a pull request checkout reopens against that
    /// checkout, so a relative destination resolves where it first did.
    #[test]
    fn a_reopened_creation_keeps_the_repository_it_was_resolved_against() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let checkout = PathBuf::from("/repo/checkouts/pr-7");
        let _ = app.start_worktree_operation(
            project,
            CreateWorktreeRequest {
                resolution_warnings: Vec::new(),
                repository: checkout.clone(),
                ..request(id)
            },
            Some(WorktreeDraft::branch("feature/one")),
        );
        not_created(&mut app, id, "network");

        let _ = app.update(Message::Sidebar(SidebarAction::EditWorktreeOperation(id)));
        assert_eq!(dialog(&app).repository, checkout);
    }

    #[test]
    fn a_command_that_ends_a_refusal_is_shown_as_it_is_to_be_run() {
        let refusal = Refusal::Other("Run this, then try again:\ntouch /mnt/disk".into());
        let shown = WorktreeInputError::from_resolution(&refusal, &WorktreeDraft::branch("main"));
        assert_eq!(shown.message.lines().last(), Some("touch /mnt/disk"));
    }

    #[test]
    fn resolution_failures_name_the_field_that_has_to_change() {
        let typed = WorktreeDraft::branch("main");
        let read = |error: ValidationError, draft: &WorktreeDraft| {
            WorktreeInputError::from_resolution(&error.into(), draft)
        };
        let checked_out = read(
            ValidationError::BranchCheckedOut {
                branch: "main".into(),
                path: "/repo".into(),
                missing: true,
                record: DeadRecord::Gone,
            },
            &typed,
        );
        assert_eq!(checked_out.field, Some(WorktreeField::Branch));
        assert_eq!(
            checked_out.message,
            "main is already checked out at /repo, but that folder is gone."
        );
        assert_eq!(
            checked_out.detail.as_deref(),
            Some(
                "`git worktree remove /repo` in the project frees the branch, and drops what only Git's record of it holds, such as staged changes or commits in its submodules. If the project is on another device, run the commands there."
            )
        );
        let quoted = ValidationError::BranchCheckedOut {
            branch: "main".into(),
            path: "/my work/it's".into(),
            missing: true,
            record: DeadRecord::Gone,
        };
        assert!(
            read(quoted, &typed).detail.unwrap().contains(
                r"`git worktree remove '/my work/it'\''s'` in the project frees the branch"
            )
        );
        // The place is written as elsewhere in the app, but a command is to be
        // pasted, where a quoted ~ would mean nothing.
        let home = crate::ui_controls::home_folder().expect("tests run with a home directory");
        let path = home.join("my work");
        let at_home = ValidationError::BranchCheckedOut {
            branch: "main".into(),
            path: path.clone(),
            missing: true,
            record: DeadRecord::Gone,
        };
        let refused = read(at_home, &typed);
        assert!(
            refused
                .message
                .starts_with("main is already checked out at ~/my work, but"),
            "{refused:?}"
        );
        assert!(
            refused
                .detail
                .as_ref()
                .is_some_and(|detail| detail.contains(&format!("remove '{}'`", path.display()))),
            "{refused:?}"
        );
        assert_eq!(checked_out.existing, None);
        assert_eq!(checked_out.dead.as_deref(), Some(Path::new("/repo")));
        for record in [
            DeadRecord::Unsure,
            DeadRecord::Locked(Some("on the blue disk".into())),
        ] {
            let kept = ValidationError::BranchCheckedOut {
                branch: "main".into(),
                path: "/repo".into(),
                missing: true,
                record,
            };
            let kept = read(kept, &typed);
            assert_eq!(kept.dead, None);
            assert!(!kept.message.contains("git worktree"), "{kept:?}");
            assert!(
                kept.detail
                    .is_some_and(|detail| detail.contains("`git worktree "))
            );
        }
        let occupied = read(ValidationError::DestinationOccupied, &typed);
        assert_eq!(occupied.field, Some(WorktreeField::Destination));
        assert!(occupied.message.contains("for this branch"));
        let custom = WorktreeDraft {
            destination: "../taken".into(),
            ..typed.clone()
        };
        assert!(
            read(ValidationError::DestinationOccupied, &custom)
                .message
                .contains("at this destination")
        );
        assert_eq!(
            read(ValidationError::Io("No such file".into()), &custom).field,
            Some(WorktreeField::Destination)
        );
        assert_eq!(
            read(ValidationError::Io("No such file".into()), &typed).field,
            None
        );
        let general = WorktreeInputError::from_resolution(
            &crate::repository::RepositoryError::InvalidOutput {
                field: "refs",
                reason: "truncated".into(),
            }
            .into(),
            &typed,
        );
        assert_eq!(general.field, None);
        assert_eq!(general.message, "Invalid git output for refs: truncated.");
    }

    #[test]
    fn a_branch_with_a_worktree_offers_that_worktree() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("topic".into()));
        setup_read(&mut app, None);
        let _ = app.update(Message::SubmitWorktree);
        let refusal = WorktreeInputError::from_resolution(
            &ValidationError::BranchCheckedOut {
                branch: "topic".into(),
                path: "/repo/topic".into(),
                missing: false,
                record: DeadRecord::Unsure,
            }
            .into(),
            &dialog(&app).draft,
        );
        assert_eq!(refusal.existing.as_deref(), Some(Path::new("/repo/topic")));
        let operation_id = resolution(&app);
        let _ = app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id,
            result: Err(refusal),
        });
        assert!(dialog(&app).error.is_some());
        // The error says that the branch isn't checked out here, so no line
        // says that it will be.
        let mut form = dialog(&app).clone();
        form.existing = Some("topic".into());
        assert!(form.outcome().is_some());
        assert_eq!(form.shown_outcome(), None);
        form.error = Some(WorktreeInputError::at(WorktreeField::Base, "Not a base."));
        assert_eq!(form.shown_outcome(), form.outcome());
        // It is about the branch, so another name takes the offer away.
        let mut renamed = dialog(&app).clone();
        renamed.edit(WorktreeField::Branch, "topic-2".into());
        assert_eq!(renamed.error, None);

        let _ = app.update(Message::OpenExistingWorktree("/repo/topic".into()));
        assert!(app.dialogs.worktree.is_none());
        assert!(app.worktree_operations.is_empty());
    }

    /// The way on is in the dialog, which keeps what was typed and says why
    /// when the record has to stay.
    #[test]
    fn a_branch_held_by_a_dead_worktree_can_be_freed_in_the_dialog() {
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        let _ = app.update(Message::WorktreeBranchChanged("topic".into()));
        let mut refusal = WorktreeInputError::from_resolution(
            &ValidationError::BranchCheckedOut {
                branch: "topic".into(),
                path: "/elsewhere/topic".into(),
                missing: true,
                record: DeadRecord::Gone,
            }
            .into(),
            &dialog(&app).draft,
        );
        app.dialogs.worktree.as_mut().unwrap().error = Some(refusal.clone());
        let id = dialog(&app).id;
        // Accept but do not poll the removal.
        drop(app.update(Message::RemoveDeadWorktree));
        assert!(dialog(&app).busy());
        let answer = |dialog, result| Message::DeadWorktreeRemoved {
            dialog,
            path: "/elsewhere/topic".into(),
            result,
        };

        // An answer for another opening of the dialog isn't this one's.
        drop(app.update(answer(uuid::Uuid::new_v4(), Ok(Box::default()))));
        assert!(dialog(&app).busy());

        drop(app.update(answer(
            id,
            Err("Git still keeps staged changes for it".into()),
        )));
        assert!(!dialog(&app).busy());
        let kept = dialog(&app).error.clone().unwrap();
        assert!(
            kept.message.ends_with("wasn't removed."),
            "{}",
            kept.message
        );
        assert_eq!(
            kept.detail.as_deref(),
            Some("Git still keeps staged changes for it.")
        );
        assert!(kept.dead.is_some(), "it can be tried again");

        drop(app.update(Message::RemoveDeadWorktree));
        drop(app.update(answer(id, Ok(Box::default()))));
        assert_eq!(dialog(&app).error, None);
        assert_eq!(dialog(&app).draft.branch, "topic");
        assert!(!dialog(&app).busy());
        assert!(app.worktree_operations.is_empty());

        // Without a record to clear there is nothing to press.
        refusal.dead = None;
        let form = app.dialogs.worktree.as_mut().unwrap();
        assert_eq!(form.project_id, project);
        form.error = Some(refusal);
        drop(app.update(Message::RemoveDeadWorktree));
        assert!(!dialog(&app).busy());
    }

    #[test]
    fn a_linear_url_previews_the_branch_it_creates() {
        let mut dialog = WorktreeDialog::new(
            ProjectId::new(),
            "/repo".into(),
            WorktreeDraft::branch("https://linear.app/team/issue/ENG-12/fix-the-thing"),
        );
        assert_eq!(
            dialog.branch_preview().as_deref(),
            Some("ENG-12-fix-the-thing")
        );
        dialog.edit(WorktreeField::Branch, "feature/one".into());
        assert_eq!(dialog.branch_preview(), None);
        // Git refuses spaces, so a name typed as words is joined, and shown.
        dialog.edit(WorktreeField::Branch, " my first  try ".into());
        assert_eq!(dialog.validate().map_err(|error| error.message), Ok(()));
        assert_eq!(dialog.branch_preview().as_deref(), Some("my-first-try"));
    }

    /// A local `main` two commits behind `origin/main` says so as the base
    /// of a new branch, and the remote one is a press away.
    #[test]
    fn a_stale_local_base_is_named_and_can_be_swapped_for_the_remote_one() {
        use crate::repository::test_fixture::git::git;
        let directory = tempfile::tempdir().unwrap();
        let origin = directory.path().join("origin");
        let clone = directory.path().join("clone");
        std::fs::create_dir(&origin).unwrap();
        let commit = |message| git(&origin, &["commit", "-q", "--allow-empty", "-m", message]);
        git(&origin, &["init", "-q", "-b", "main"]);
        commit("Start");
        git(
            directory.path(),
            &["clone", "-q", "origin", clone.to_str().unwrap()],
        );
        commit("One");
        commit("Two");
        git(&clone, &["fetch", "-q"]);

        let mut fixture = fixture();
        let app = &mut fixture.app;
        drop(app.open_worktree_dialog(
            fixture.project,
            clone.clone(),
            WorktreeDraft {
                base: "main".into(),
                ..WorktreeDraft::branch("feature/one")
            },
            None,
        ));
        let git = RepositoryService::system("git");
        let token = CancellationToken::new();
        let refs = git.worktree_refs(&clone, &token).unwrap();
        let id = dialog(app).id;
        drop(app.update(Message::WorktreeRefsLoaded {
            dialog: id,
            result: Ok(Box::new(refs.clone())),
        }));
        let said = |app: &Cagents| {
            let dialog = dialog(app);
            outcome_text(&dialog.outcome().unwrap(), &dialog.compared)
        };
        // Nothing is claimed before Git has counted.
        assert_eq!(
            said(app),
            ("Creates a new branch from your local main.".into(), None)
        );
        let copy = dialog(app).outcome().unwrap().local_copy.unwrap();
        // One that failed is asked about again, not given up on.
        assert!(dialog(app).compared.contains_key(&copy));
        drop(app.update(Message::WorktreeBaseCompared {
            copy: Box::new(copy.clone()),
            counts: None,
        }));
        assert!(!dialog(app).compared.contains_key(&copy));
        drop(app.update(Message::WorktreeBranchChanged("feature/two".into())));
        assert!(dialog(app).compared.contains_key(&copy));
        let counts = git
            .ahead_behind(&refs.directory, &copy.oid, &copy.remote_oid, &token)
            .unwrap();
        drop(app.update(Message::WorktreeBaseCompared {
            copy: Box::new(copy),
            counts: Some(counts),
        }));
        assert_eq!(
            said(app),
            (
                "Creates a new branch from your local main, which is 2 commits behind origin/main."
                    .into(),
                Some("origin/main".into())
            )
        );
        drop(app.update(Message::UseWorktreeBase("origin/main".into())));
        assert_eq!(dialog(app).draft.base, "origin/main");
        assert_eq!(
            said(app),
            ("Creates a new branch from origin/main.".into(), None)
        );
    }

    /// A clone with `mine` here, `theirs` only on its remote and `taken`
    /// checked out in a worktree, and the branches it has.
    fn clone_with_branches() -> (tempfile::TempDir, PathBuf, WorktreeRefs) {
        use crate::repository::test_fixture::git::git;
        let directory = tempfile::tempdir().unwrap();
        let origin = directory.path().join("origin");
        let clone = directory.path().join("clone");
        std::fs::create_dir(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "Start"]);
        git(&origin, &["branch", "theirs"]);
        git(
            directory.path(),
            &["clone", "-q", "origin", clone.to_str().unwrap()],
        );
        git(&clone, &["branch", "mine"]);
        git(
            &clone,
            &["worktree", "add", "-q", "-b", "taken", "../taken"],
        );
        let refs = RepositoryService::system("git")
            .worktree_refs(&clone, &CancellationToken::new())
            .unwrap();
        (directory, clone, refs)
    }

    /// The dialog on `clone` with `base` in it, its branches not read yet.
    fn dialog_with_base(app: &mut Cagents, project: ProjectId, clone: &Path, base: &str) {
        drop(app.open_worktree_dialog(
            project,
            clone.to_owned(),
            WorktreeDraft {
                base: base.into(),
                ..WorktreeDraft::default()
            },
            None,
        ));
    }

    fn branches_read(app: &mut Cagents, refs: &WorktreeRefs) {
        let dialog = dialog(app).id;
        drop(app.update(Message::WorktreeRefsLoaded {
            dialog,
            result: Ok(Box::new(refs.clone())),
        }));
    }

    /// What Git answers a request in `clone` with.
    fn resolved(
        clone: &Path,
        branch: &str,
        base: &str,
    ) -> Result<CreateWorktreeRequest, crate::repository::RepositoryError> {
        RepositoryService::system("git").resolve_worktree_request(
            &WorktreeInput {
                repository: clone.to_owned(),
                input: branch.into(),
                base: base.into(),
                managed_directory: ".worktrees".into(),
                destination: String::new(),
                operation_id: OperationId::new(),
            },
            &CancellationToken::new(),
        )
    }

    /// A branch deleted since the branches were read isn't made anew from the
    /// default one: the person is told, and the next request has the base.
    #[test]
    fn a_branch_that_went_away_is_not_made_from_another_commit() {
        use crate::repository::test_fixture::git::git;
        let (_directory, clone, refs) = clone_with_branches();
        for (branch, existing) in [
            ("mine", true),
            ("theirs", true),
            ("origin/theirs", true),
            ("feature/one", false),
        ] {
            let request = resolved(&clone, branch, "").unwrap();
            assert_eq!(request.checks_out_existing(), existing, "{branch}");
        }
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        dialog_with_base(&mut app, project, &clone, "origin/theirs");
        setup_read(&mut app, None);
        branches_read(&mut app, &refs);
        drop(app.update(Message::WorktreeBranchChanged("mine".into())));
        drop(app.update(Message::SubmitWorktree));
        let operation_id = resolution(&app);
        git(&clone, &["branch", "-q", "-D", "mine"]);
        let request = resolved(&clone, "mine", dialog(&app).requested_base()).unwrap();
        drop(app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id,
            result: Ok(Box::new(request)),
        }));
        assert!(app.worktree_operations.is_empty());
        let error = dialog(&app).error.clone().unwrap();
        assert_eq!(error.field, Some(WorktreeField::Branch));
        assert_eq!(
            error.message,
            "mine wasn't found any more. Create again to make it a new branch from origin/theirs."
        );

        // The next Create waits for the branches there are now.
        drop(app.update(Message::SubmitWorktree));
        assert!(dialog(&app).create_when_answered);
        let refs = RepositoryService::system("git")
            .worktree_refs(&clone, &CancellationToken::new())
            .unwrap();
        branches_read(&mut app, &refs);
        assert!(dialog(&app).resolving.is_some());
        assert_eq!(dialog(&app).requested_base(), "origin/theirs");
    }

    /// A branch only its remote knows is found by the request, and the dialog
    /// goes by that afterwards.
    #[test]
    fn a_branch_the_request_found_is_said_to_exist() {
        use crate::repository::test_fixture::git::git;
        let (directory, clone, refs) = clone_with_branches();
        git(&directory.path().join("origin"), &["branch", "fresh"]);
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        dialog_with_base(&mut app, project, &clone, "main");
        branches_read(&mut app, &refs);
        setup_read(&mut app, None);
        drop(app.update(Message::WorktreeBranchChanged("fresh".into())));
        assert!(!dialog(&app).base_unused());
        drop(app.update(Message::SubmitWorktree));
        let operation_id = resolution(&app);
        let refusal = resolved(&clone, "fresh", dialog(&app).requested_base()).unwrap_err();
        let refusal = WorktreeInputError::from_resolution(&refusal.into(), &dialog(&app).draft);
        drop(app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id,
            result: Err(refusal),
        }));
        let existing = Some(WorktreeStart::Existing {
            branch: "fresh".into(),
        });
        let start = |app: &Cagents| dialog(app).outcome().map(|outcome| outcome.start);
        assert_eq!(dialog(&app).error, None);
        assert!(dialog(&app).base_unused());
        assert_eq!(start(&app), existing);
        drop(app.update(Message::UseWorktreeBase(String::new())));
        assert_eq!(start(&app), existing);
        drop(app.update(Message::WorktreeBranchChanged("feature/one".into())));
        assert_ne!(start(&app), existing);
    }

    /// A creation that failed had said that its base isn't used, so trying it
    /// again needs no second press.
    #[test]
    fn a_retry_with_an_unused_base_goes_ahead() {
        let Fixture {
            mut app, project, ..
        } = fixture();
        let _ = app.update(Message::CancelDialog);
        let id = OperationId::new();
        let request = request(id);
        let _ = app.start_worktree_operation(
            project,
            CreateWorktreeRequest {
                base: crate::repository::BaseRevision::LocalBranch(request.branch.clone()),
                ..request
            },
            Some(WorktreeDraft {
                base: "main".into(),
                ..WorktreeDraft::branch("feature/one")
            }),
        );
        not_created(&mut app, id, "network");

        let _ = app.update(Message::Sidebar(SidebarAction::RetryWorktreeOperation(id)));
        setup_read(&mut app, None);
        assert!(dialog(&app).resolving.is_some());
        assert_eq!(dialog(&app).requested_base(), "");
        assert_eq!(dialog(&app).draft.base, "main");
    }

    #[test]
    fn an_existing_branch_is_checked_out_whatever_the_base_says() {
        let (_directory, clone, refs) = clone_with_branches();
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        dialog_with_base(&mut app, project, &clone, "refs/heads/main");
        branches_read(&mut app, &refs);
        let resolve = |base: &str, branch: &str| resolved(&clone, branch, base);
        for (branch, start) in [
            (
                "mine",
                WorktreeStart::Existing {
                    branch: "mine".into(),
                },
            ),
            (
                "theirs",
                WorktreeStart::Remote {
                    remote: "origin".into(),
                    branch: "theirs".into(),
                },
            ),
            (
                "taken",
                WorktreeStart::Existing {
                    branch: "taken".into(),
                },
            ),
        ] {
            drop(app.update(Message::PickWorktreeBranch(
                WorktreeField::Branch,
                branch.into(),
            )));
            let shown = dialog(&app);
            assert!(shown.base_unused(), "{branch}");
            assert_eq!(shown.outcome().unwrap().start, start);
            assert!(shown.can_submit());
            assert!(app.worktree_dialog_view().is_some());
            let refusal = resolve(&shown.draft.base, branch).unwrap_err().to_string();
            assert!(refusal.contains("clear Base branch"), "{refusal}");
            let resolved = resolve(shown.requested_base(), branch);
            if branch == "taken" {
                // The answer that offers its worktree, not one about the base.
                let error = resolved.unwrap_err();
                let error = WorktreeInputError::from_resolution(&error.into(), &shown.draft);
                assert!(error.existing.is_some(), "{error:?}");
            } else {
                assert_eq!(resolved.unwrap().branch.as_str(), branch);
            }
        }

        // A new name starts from the base there was.
        drop(app.update(Message::WorktreeBranchChanged("feature/one".into())));
        let shown = dialog(&app);
        assert!(!shown.base_unused());
        assert_eq!(shown.requested_base(), "refs/heads/main");
        assert_eq!(
            shown.outcome().unwrap().start,
            WorktreeStart::NewBranch {
                base: "main".into()
            }
        );

        drop(app.update(Message::WorktreeBranchChanged("mine".into())));
        drop(app.update(Message::UseWorktreeBase(String::new())));
        let shown = dialog(&app);
        assert!(shown.draft.base.is_empty());
        assert!(!shown.base_unused());
        assert_eq!(shown.draft.branch, "mine");
    }

    /// Create pressed while the branches are read waits for them, and stops
    /// where the base turns out not to be used: nobody had been told.
    #[test]
    fn a_create_with_a_base_waits_for_the_branches() {
        let (_directory, clone, refs) = clone_with_branches();
        for (branch, creates) in [("feature/one", true), ("mine", false)] {
            let Fixture {
                mut app,
                project,
                _state,
            } = fixture();
            dialog_with_base(&mut app, project, &clone, "main");
            setup_read(&mut app, None);
            drop(app.update(Message::WorktreeBranchChanged(branch.into())));
            drop(app.update(Message::SubmitWorktree));
            assert!(dialog(&app).create_when_answered, "{branch}");
            assert!(dialog(&app).resolving.is_none(), "{branch}");
            branches_read(&mut app, &refs);
            assert!(!dialog(&app).create_when_answered, "{branch}");
            assert_eq!(dialog(&app).resolving.is_some(), creates, "{branch}");
            if !creates {
                assert!(dialog(&app).base_unused());
                drop(app.update(Message::SubmitWorktree));
                assert!(dialog(&app).resolving.is_some(), "told, so it goes on");
            }
        }
    }

    #[test]
    fn a_refused_base_is_forgotten_with_the_branch_it_was_refused_for() {
        let mut dialog = WorktreeDialog::new(
            ProjectId::new(),
            "/repo".into(),
            WorktreeDraft {
                base: "main".into(),
                ..WorktreeDraft::branch("theirs")
            },
        );
        let refused = WorktreeInputError::at(WorktreeField::Base, "theirs already exists.");
        drop(dialog.show_error(refused.clone()));
        dialog.edit(WorktreeField::Destination, "../one".into());
        assert_eq!(dialog.error, Some(refused));
        dialog.edit(WorktreeField::Branch, "ours".into());
        assert_eq!(dialog.error, None);
        assert_eq!(dialog.draft.base, "main");
    }

    /// Work committed here and not pushed is missing from a worktree that
    /// starts at the remote branch, which is what starts one by default.
    #[test]
    fn a_remote_base_names_the_commits_it_leaves_out() {
        let copy = LocalCopy {
            local: "main".into(),
            oid: crate::repository::Oid::parse("1".repeat(40)).unwrap(),
            remote: "origin/main".into(),
            remote_oid: crate::repository::Oid::parse("2".repeat(40)).unwrap(),
        };
        let outcome = WorktreeOutcome {
            start: WorktreeStart::NewBranch {
                base: "origin/main".into(),
            },
            local_copy: Some(copy.clone()),
        };
        let said = |counts| outcome_text(&outcome, &HashMap::from([(copy.clone(), counts)]));
        let plain = "Creates a new branch from origin/main";
        for counts in [None, Some((0, 2))] {
            assert_eq!(said(counts), (format!("{plain}."), None));
        }
        assert_eq!(
            said(Some((1, 2))),
            (
                format!("{plain}, without 1 commit from your local main."),
                Some("main".into())
            )
        );
    }

    #[test]
    fn prepared_pr_checkout_keeps_its_head_branch_and_base_while_destination_is_editable() {
        let mut dialog = WorktreeDialog::new(
            ProjectId::new(),
            "/repo".into(),
            WorktreeDraft::branch("origin/feature"),
        );
        dialog.set_checkout_notice("Checks out feature tracking origin/feature.".into());
        dialog.edit(WorktreeField::Branch, "unrelated-local-branch".into());
        dialog.edit(WorktreeField::Base, "HEAD~20".into());
        dialog.edit(WorktreeField::Destination, "chosen-destination".into());
        assert_eq!(dialog.draft.branch, "origin/feature");
        assert!(dialog.draft.base.is_empty());
        assert_eq!(dialog.draft.destination, "chosen-destination");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn branch_menu_creation_keeps_ref_looking_and_hex_short_names_through_the_real_journal() {
        use crate::repository::{
            BaseRevision, CommandSpec, ProcessExecutor, SystemProcessExecutor,
        };
        use cosmic::iced::futures::StreamExt;
        const TEST: &str = "app::worktree_dialog::tests::branch_menu_creation_keeps_ref_looking_and_hex_short_names_through_the_real_journal";
        let Some(_git_fixture) = crate::repository::isolated_git_test(TEST) else {
            return;
        };
        fn git(root: &Path, args: &[&str]) -> String {
            let output = SystemProcessExecutor
                .execute(
                    &CommandSpec::new("git")
                        .cwd(root)
                        .args([
                            "-c",
                            "user.name=Fixture",
                            "-c",
                            "user.email=fixture@example.invalid",
                        ])
                        .args(args.iter().copied())
                        .timeout(Duration::from_secs(20))
                        .output_limits(1024 * 1024, 64 * 1024),
                    &CancellationToken::new(),
                )
                .unwrap();
            assert!(
                output.success,
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .unwrap()
                .trim_end_matches('\n')
                .to_owned()
        }
        // Poll only the actual creation chain. In particular, never poll the
        // watchers/default-terminal tasks returned by final UI publication.
        async fn creation_message(task: Task<Message>) -> Message {
            tokio::time::timeout(Duration::from_secs(30), async move {
                let mut stream =
                    iced::runtime::task::into_stream(task).expect("actual creation task");
                while let Some(action) = stream.next().await {
                    if let iced::runtime::Action::Output(cosmic::Action::App(message)) = action
                        && matches!(
                            &message,
                            Message::WorktreeInputResolved { .. }
                                | Message::WorktreeOperationFinished { .. }
                                | Message::WorktreeCreated { .. }
                        )
                    {
                        return message;
                    }
                }
                panic!("the actual creation worker must publish its next callback");
            })
            .await
            .expect("bounded creation callback")
        }
        for mode in [
            "prefix",
            "hex",
            "missing tag",
            "missing remote",
            "late missing tag",
            "late missing remote",
        ] {
            let mut fixture = fixture();
            drop(fixture.app.update(Message::CancelDialog));
            let files = crate::repository::retained_managed_fixture_directory();
            let root = files.path().join("repository");
            std::fs::create_dir(&root).unwrap();
            let root = root.canonicalize().unwrap();
            git(&root, &["init", "--template=", "-b", "main"]);
            std::fs::write(root.join("tracked"), b"colliding base\n").unwrap();
            git(&root, &["add", "tracked"]);
            git(&root, &["commit", "-m", "Colliding base"]);
            let first = git(&root, &["rev-parse", "HEAD"]);
            git(&root, &["branch", "topic", &first]);
            git(&root, &["tag", "refs/heads/topic", &first]);
            std::fs::write(root.join("tracked"), b"selected branch source\n").unwrap();
            git(&root, &["add", "tracked"]);
            git(&root, &["commit", "-m", "Selected branch"]);
            let selected = git(&root, &["rev-parse", "HEAD"]);
            assert_ne!(selected, first);
            let selected_branch = if mode == "hex" {
                first.clone()
            } else {
                "refs/heads/topic".into()
            };
            let full_ref = format!("refs/heads/{selected_branch}");
            git(&root, &["checkout", "-b", &selected_branch]);
            // Use Main's actual repository loader and accepted generation. Its
            // SidebarWorktree already strips the one full-ref prefix Git emits.
            let loaded = super::super::load_repository(
                &root,
                Some(fixture.project),
                CancellationToken::new(),
            )
            .unwrap();
            fixture.app.repository_load.sequence = 1;
            fixture
                .app
                .repository_load
                .generations
                .insert(fixture.project, 1);
            drop(fixture.app.update(Message::RepositoryLoaded {
                open_cards: false,
                project_id: fixture.project,
                generation: 1,
                result: Ok(Box::new(loaded)),
            }));
            let row = fixture
                .app
                .sidebar_model
                .project(fixture.project)
                .unwrap()
                .worktrees
                .iter()
                .find(|row| row.path == root)
                .unwrap();
            assert_eq!(row.branch.as_deref(), Some(selected_branch.as_str()));
            let worktree_id = row.id;
            fixture.app.settings.managed_worktree_directory = ".worktrees".into();
            drop(
                fixture
                    .app
                    .update(Message::Sidebar(SidebarAction::ProjectCommand {
                        project_id: fixture.project,
                        worktree_id: Some(worktree_id),
                        command: sidebar::ProjectCommand::NewWorktreeFromBranch,
                    })),
            );
            assert!(dialog(&fixture.app).draft.pr_checkout.is_none());
            branches_unread(&mut fixture.app);
            setup_read(&mut fixture.app, None);
            drop(fixture.app.update(Message::WorktreeBranchChanged(
                "derived-from-selected".into(),
            )));
            let unavailable_origin = files.path().join("unavailable-origin");
            let expected_base = if mode == "late missing remote" {
                // This is a user-edited explicit base on the actual generic form.
                // Configure a nonexistent LOCAL origin: fetch can fail safely but
                // no network access is necessary for this workflow.
                let reference = "refs/remotes/origin/topic".to_owned();
                git(
                    &root,
                    &[
                        "remote",
                        "add",
                        "origin",
                        unavailable_origin.to_str().unwrap(),
                    ],
                );
                git(&root, &["update-ref", &reference, &selected]);
                assert_eq!(git(&root, &["rev-parse", &reference]), selected);
                drop(
                    fixture
                        .app
                        .update(Message::WorktreeBaseChanged(reference.clone())),
                );
                reference
            } else {
                full_ref.clone()
            };
            if mode.starts_with("late missing ") {
                drop(
                    fixture.app.update(Message::WorktreeDestinationChanged(
                        files
                            .path()
                            .join("late-derived-destination")
                            .to_str()
                            .unwrap()
                            .into(),
                    )),
                );
            }
            if mode.starts_with("missing ") {
                let destination = files.path().join("keep-this-destination");
                let typed_destination = destination.to_str().unwrap().to_owned();
                drop(fixture.app.update(Message::WorktreeDestinationChanged(
                    typed_destination.clone(),
                )));
                let draft = dialog(&fixture.app).draft.clone();
                // The menu captured this exact local branch. Its disappearance
                // must not silently select a similarly spelled tag or remote.
                git(&root, &["checkout", "main"]);
                git(&root, &["update-ref", "-d", &full_ref]);
                assert!(git(&root, &["for-each-ref", "--format=%(refname)", &full_ref]).is_empty());
                if mode == "missing tag" {
                    git(
                        &root,
                        &["update-ref", &format!("refs/tags/{full_ref}"), &first],
                    );
                } else {
                    // Purely local configuration and cached tracking ref: neither
                    // resolution nor this test needs a network request or fetch.
                    git(&root, &["remote", "add", "refs", root.to_str().unwrap()]);
                    git(
                        &root,
                        &["update-ref", &format!("refs/remotes/{full_ref}"), &first],
                    );
                }
                let decoy = if mode == "missing tag" {
                    format!("refs/tags/{full_ref}")
                } else {
                    format!("refs/remotes/{full_ref}")
                };
                assert_eq!(git(&root, &["rev-parse", &decoy]), first);
                let input = creation_message(fixture.app.submit_worktree_dialog()).await;
                let Message::WorktreeInputResolved {
                    operation_id,
                    result: Err(error),
                    ..
                } = &input
                else {
                    panic!("{mode}: a missing explicit local branch must fail, not use the decoy");
                };
                let operation = *operation_id;
                assert_eq!(error.field, Some(WorktreeField::Base));
                drop(fixture.app.update(input));
                let form = dialog(&fixture.app);
                assert!(form.resolving.is_none());
                assert_eq!(
                    form.error.as_ref().unwrap().field,
                    Some(WorktreeField::Base)
                );
                assert_eq!(form.draft, draft);
                assert_eq!(form.draft.branch, "derived-from-selected");
                assert_eq!(form.draft.destination, typed_destination);
                assert_eq!(form.draft.base, full_ref);
                assert!(fixture.app.worktree_operations.is_empty());
                assert!(
                    fixture
                        .app
                        .session
                        .as_ref()
                        .unwrap()
                        .operation_store()
                        .journaled_worktree_operation(operation)
                        .unwrap()
                        .is_none()
                );
                assert!(!destination.exists());
                assert!(!root.join(".worktrees").exists());
                assert!(
                    git(
                        &root,
                        &[
                            "for-each-ref",
                            "--format=%(refname)",
                            "refs/heads/derived-from-selected"
                        ]
                    )
                    .is_empty()
                );
                assert_eq!(git(&root, &["rev-parse", "HEAD"]), selected);
                assert_eq!(
                    std::fs::read(root.join("tracked")).unwrap(),
                    b"selected branch source\n"
                );
                continue;
            }
            let input = creation_message(fixture.app.submit_worktree_dialog()).await;
            let Message::WorktreeInputResolved {
                project_id,
                operation_id,
                result: Ok(request),
            } = &input
            else {
                panic!("actual menu input must resolve successfully");
            };
            assert_eq!(*project_id, fixture.project);
            let operation = *operation_id;
            if mode == "late missing remote" {
                assert!(
                    matches!(&request.base, BaseRevision::RemoteRef(reference) if reference == &expected_base)
                );
            } else {
                let BaseRevision::LocalBranch(branch) = &request.base else {
                    panic!(
                        "a selected local branch must not become an object ID: {:?}",
                        request.base
                    );
                };
                assert_eq!(branch.as_str(), selected_branch);
            }
            assert_eq!(request.base.revision_argument(), expected_base);
            let destination = request.destination.clone();
            let setup_intent = request.setup_intent.clone();
            let late_draft = mode
                .starts_with("late missing ")
                .then(|| dialog(&fixture.app).draft.clone());
            if late_draft.is_some() {
                // Resolution already proved a typed local or remote ref. Remove
                // that exact ref before the physical journal worker runs; Git's
                // permissive rev-parse now resolves it through an unrelated tag.
                if mode == "late missing tag" {
                    git(&root, &["checkout", "main"]);
                }
                git(&root, &["update-ref", "-d", &expected_base]);
                let tag = format!("refs/tags/{expected_base}");
                git(&root, &["update-ref", &tag, &first]);
                assert!(
                    git(
                        &root,
                        &["for-each-ref", "--format=%(refname)", &expected_base]
                    )
                    .is_empty()
                );
                assert_eq!(
                    git(
                        &root,
                        &[
                            "rev-parse",
                            "--verify",
                            "--end-of-options",
                            &format!("{expected_base}^{{commit}}")
                        ]
                    ),
                    first
                );
            }
            if matches!(mode, "prefix" | "hex") {
                git(
                    &root,
                    &[
                        "update-ref",
                        "refs/tags/refs/heads/derived-from-selected",
                        &first,
                    ],
                );
            }
            let creation = fixture.app.update(input);
            let finished = creation_message(creation).await;
            let Message::WorktreeOperationFinished {
                result: Ok(report), ..
            } = &finished
            else {
                panic!("actual journal worker must return its report");
            };
            assert_eq!(report.operation_id, operation);
            if let Some(draft) = late_draft {
                assert_eq!(
                    report.state,
                    WorktreeOperationState::NotCreated,
                    "{report:?}"
                );
                assert!(matches!(
                    report.outcome,
                    Some(WorktreeCreationOutcome::NotCreated { .. })
                ));
                let recorded = report
                    .request
                    .as_ref()
                    .expect("failed journal retains the request");
                assert_eq!(recorded.base.revision_argument(), expected_base);
                assert_eq!(recorded.setup_intent, setup_intent);
                let settled = fixture.app.update(finished);
                tokio::time::timeout(Duration::from_secs(30), async move {
                    if let Some(mut stream) = iced::runtime::task::into_stream(settled) {
                        while let Some(action) = stream.next().await {
                            if let iced::runtime::Action::Output(cosmic::Action::App(message)) =
                                action
                            {
                                assert!(
                                    !matches!(
                                        message,
                                        Message::WorktreeCreated { .. }
                                            | Message::PrWorktreeCreated { .. }
                                    ),
                                    "a missing typed base cannot publish a created worktree"
                                );
                            }
                        }
                    }
                })
                .await
                .expect("failed creation reducer settles finitely");
                assert!(fixture.app.running_worktree_creation().is_none());
                assert_eq!(
                    fixture.app.worktree_operations[&operation].reopenable_draft(),
                    Some(&draft)
                );
                let journal = fixture
                    .app
                    .session
                    .as_ref()
                    .unwrap()
                    .operation_store()
                    .journaled_worktree_operation(operation)
                    .unwrap()
                    .expect("failed journal remains durable");
                assert_eq!(
                    journal.status,
                    crate::persistence::PendingOperationStatus::RolledBack
                );
                if mode == "late missing remote" {
                    // ProcessFailure retains stderr but not argv. The existing
                    // typed journal warnings prove that Git tried this unavailable
                    // local origin, rather than merely rejecting the final ref.
                    let warnings: Vec<crate::process::ProcessFailure> =
                        serde_json::from_value(journal.payload["warnings"].clone()).unwrap();
                    assert!(
                        warnings.iter().any(|failure| {
                            String::from_utf8_lossy(&failure.stderr)
                                .contains(unavailable_origin.to_str().unwrap())
                        }),
                        "a vanished remote cache must attempt the configured local origin"
                    );
                }
                assert!(!destination.exists());
                assert!(!root.join(".worktrees").exists());
                assert!(
                    git(
                        &root,
                        &[
                            "for-each-ref",
                            "--format=%(refname)",
                            "refs/heads/derived-from-selected"
                        ]
                    )
                    .is_empty()
                );
                assert_eq!(git(&root, &["rev-parse", "HEAD"]), selected);
                assert_eq!(
                    std::fs::read(root.join("tracked")).unwrap(),
                    b"selected branch source\n"
                );
                drop(fixture.app.reopen_worktree_operation(operation, false));
                let form = dialog(&fixture.app);
                assert_eq!(form.draft, draft);
                assert_eq!(form.draft.branch, "derived-from-selected");
                assert_eq!(form.draft.base, expected_base);
                assert!(form.resolving.is_none());
                assert!(
                    form.error
                        .as_ref()
                        .is_some_and(|error| !error.message.is_empty())
                );
                assert_eq!(form.replaces, Some(operation));
                assert_eq!(fixture.app.worktree_operations.len(), 1);
                continue;
            }
            assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
            let recorded = report
                .request
                .as_ref()
                .expect("journal retains the request");
            assert_eq!(recorded.base.revision_argument(), full_ref);
            assert_eq!(recorded.setup_intent, setup_intent);
            let publication = creation_message(fixture.app.update(finished)).await;
            let Message::WorktreeCreated { worktree, .. } = &publication else {
                panic!("actual generic completion must publish its created worktree");
            };
            let created = worktree.id;
            assert_eq!(worktree.path, destination);
            drop(fixture.app.update(publication));
            // The new row and the selection moving to it are projected
            // without waiting for the project's reload.
            crate::app::projection_oracle::assert_projected(&mut fixture.app);
            assert!(
                fixture
                    .app
                    .sidebar_model
                    .project(fixture.project)
                    .unwrap()
                    .worktrees
                    .iter()
                    .any(|row| row.id == created && row.path == destination)
            );
            let session = fixture.app.session.as_ref().unwrap();
            session.flush(Duration::from_secs(5)).unwrap();
            assert_eq!(
                session
                    .operation_store()
                    .load_worktree(created)
                    .unwrap()
                    .unwrap()
                    .path,
                destination
            );
            let destination_head = git(&destination, &["rev-parse", "HEAD"]);
            assert_eq!(destination_head, selected);
            assert_ne!(destination_head, first);
            assert_eq!(
                git(
                    &root,
                    &[
                        "show-ref",
                        "--verify",
                        "--hash",
                        "refs/heads/derived-from-selected"
                    ]
                ),
                selected
            );
            assert_eq!(
                git(
                    &root,
                    &["rev-parse", "refs/tags/refs/heads/derived-from-selected"]
                ),
                first
            );
            assert_eq!(git(&root, &["symbolic-ref", "HEAD"]), full_ref);
            assert_eq!(git(&root, &["rev-parse", "HEAD"]), selected);
            assert_eq!(git(&root, &["rev-parse", "refs/heads/topic"]), first);
            assert_eq!(
                git(&root, &["rev-parse", "refs/tags/refs/heads/topic"]),
                first
            );
            assert_eq!(
                std::fs::read(root.join("tracked")).unwrap(),
                b"selected branch source\n"
            );
            assert!(git(&root, &["status", "--porcelain=v1", "--untracked-files=no"]).is_empty());
        }
    }

    #[test]
    fn worktree_dialog_surfaces_setup_plan_trust_and_skip_choices() {
        let mut fixture = fixture();
        let repo = PathBuf::from("/tmp/repo");
        let _ = fixture.app.open_worktree_dialog(
            fixture.project,
            repo.clone(),
            WorktreeDraft::branch("feat/setup"),
            None,
        );
        let plan = crate::worktree_setup::SetupPlan {
            copy: vec![".env".into(), ".env.local".into()],
            commands: vec!["mise trust".into(), "cargo check".into()],
            fingerprint: "abc123".into(),
        };
        assert_eq!(
            worktree_setup_summary(&plan),
            "Copies 2 paths · Runs 2 commands"
        );
        let _ = fixture.app.update(Message::WorktreeProjectLoaded {
            dialog: dialog(&fixture.app).id,
            result: Ok(Box::new(Project {
                managed_directory: ".worktrees".into(),
                setup: Ok(Some(Setup {
                    primary: repo.clone(),
                    plan: plan.clone(),
                    trusted: false,
                })),
            })),
        });
        let intent = fixture
            .app
            .dialogs
            .worktree
            .as_ref()
            .unwrap()
            .setup_intent()
            .expect("setup intent populated once loaded");
        assert_eq!(intent.primary.as_deref(), Some(repo.as_path()));
        assert_eq!(intent.plan.as_ref(), Some(&plan));
        assert!(!intent.skip);

        // Skipping toggles the intent without discarding the loaded plan.
        let _ = fixture.app.update(Message::ToggleWorktreeSetupSkip);
        assert!(
            fixture
                .app
                .dialogs
                .worktree
                .as_ref()
                .unwrap()
                .setup_intent()
                .unwrap()
                .skip
        );

        // Trusting clears skip and marks the setup trusted.
        let _ = fixture.app.update(Message::WorktreeSetupTrusted {
            dialog: dialog(&fixture.app).id,
            fingerprint: "abc123".into(),
            result: Ok(()),
        });
        let dialog = fixture.app.dialogs.worktree.as_ref().unwrap();
        assert!(matches!(
            dialog.setup,
            WorktreeSetupView::Ready {
                trusted: true,
                skip: false,
                ..
            }
        ));
        assert!(fixture.app.worktree_dialog_view().is_some());
    }

    /// Untrusted commands start no terminal, and the notice says they were
    /// held back, and how to run them, beside what was copied.
    #[test]
    fn untrusted_setup_reports_its_copies_and_the_commands_it_held_back() {
        let mut app = fixture().app;
        let prepared = crate::worktree_setup::SetupPreparation {
            copied: vec![".env".into()],
            trust_required: true,
            ..Default::default()
        };
        let terminals = app.cards.len();
        drop(app.update(Message::WorktreeSetupPrepared {
            creation: OperationId::new(),
            asked: Instant::now(),
            worktree: "/tmp/worktree".into(),
            result: Ok(Box::new(prepared)),
        }));
        assert_eq!(app.cards.len(), terminals);
        let notice = &app.notices.entries.back().expect("a notice").notice;
        assert_eq!(
            notice.message,
            "Worktree setup copied 1 file. Its setup commands didn't run because you haven't trusted them. To run them, open a terminal in the worktree. Read them with `cagents work setup show`, trust them with `cagents work setup trust`, then enter `cagents work setup run .`"
        );
        assert_eq!(notice.severity, NoticeSeverity::Warning);
    }

    /// A copy pattern without a file is said, and is no warning.
    #[test]
    fn setup_names_the_patterns_it_found_nothing_for() {
        let notice = |copied: &[&str], missing: &[&str]| {
            worktree_setup_notice(&crate::worktree_setup::SetupPreparation {
                copied: copied.iter().map(PathBuf::from).collect(),
                missing_patterns: missing.iter().map(|name| (*name).to_owned()).collect(),
                ..Default::default()
            })
        };
        assert!(notice(&[], &[]).is_none());
        let only = notice(&[], &[".env"]).unwrap();
        assert_eq!(
            only.message,
            "Setup found nothing it can copy for `.env`. It leaves out links and anything it can't read."
        );
        assert_eq!(only.severity, NoticeSeverity::Success);
        let many = notice(&["a"], &[".env", "b", "c/*", "d", "e"]).unwrap();
        assert_eq!(
            many.message,
            "Worktree setup copied 1 file. Setup found nothing it can copy for `.env`, `b`, `c/*` and 2 more. It leaves out links and anything it can't read."
        );
        assert_eq!(many.severity, NoticeSeverity::Success);
    }

    /// Setup isn't offered again after it failed, so the notice names the
    /// command that does it, ready to paste.
    #[test]
    fn a_setup_that_failed_names_the_command_that_does_it() {
        let mut app = fixture().app;
        drop(app.update(Message::WorktreeSetupPrepared {
            creation: OperationId::new(),
            asked: Instant::now(),
            worktree: "/tmp/my worktree".into(),
            result: Err("The disk is full.".into()),
        }));
        let notice = &app.notices.entries.back().expect("a notice").notice;
        assert_eq!(
            notice.message,
            "Created the worktree, but couldn't finish setting it up. If it's still there, you can run `cagents work setup prepare '/tmp/my worktree'` in a terminal: it copies the files and prints the setup command."
        );
        assert_eq!(notice.details.as_deref(), Some("The disk is full."));
    }

    /// Creating on a device is the same dialog and the same row: Create waits
    /// for the device to say how it is set up, a lost connection leaves the
    /// row in place, and the worktree opens once the device lists it.
    #[test]
    fn a_device_creation_survives_its_connection_and_opens_its_worktree() {
        const CHILD: &str = "CAGENTS_TEST_DEVICE_CREATION";
        const TEST: &str = "app::worktree_dialog::tests::a_device_creation_survives_its_connection_and_opens_its_worktree";
        if std::env::var_os(CHILD).is_none() {
            let root = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env(CHILD, "1")
                .env("XDG_CONFIG_HOME", root.path().join("config"))
                .env("XDG_DATA_HOME", root.path().join("data"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        crate::device::save(crate::device::Device {
            name: "studio".into(),
            host: "build-host".into(),
            executable: "cagents".into(),
        })
        .unwrap();
        crate::device::select(Some("studio")).unwrap();
        let Fixture {
            mut app,
            project,
            _state,
        } = fixture();
        // A device window needs no journal of its own for this.
        app.session = None;
        let repository = PathBuf::from("/repo");
        let opened = dialog(&app).id;
        let loaded = |dialog, result| Message::WorktreeProjectLoaded { dialog, result };

        drop(app.update(Message::WorktreeBranchChanged("topic/one".into())));
        drop(app.update(Message::SubmitWorktree));
        assert!(dialog(&app).busy());
        assert!(dialog(&app).resolving.is_none(), "waits for the device");
        // The answer to a dialog that has been closed isn't this one's.
        drop(app.update(loaded(
            uuid::Uuid::new_v4(),
            Err(Unanswered::Unreached("cancelled".into())),
        )));
        assert!(dialog(&app).busy());
        // The device didn't answer: the dialog says so, and Create asks again.
        drop(app.update(loaded(opened, Err(Unanswered::Unreached("offline".into())))));
        assert!(!dialog(&app).busy());
        assert!(
            dialog(&app)
                .error
                .as_ref()
                .is_some_and(|error| error.message.contains("Offline"))
        );
        drop(app.update(Message::SubmitWorktree));
        drop(app.update(loaded(
            opened,
            Ok(Box::new(Project {
                managed_directory: "/srv/trees".into(),
                setup: Ok(None),
            })),
        )));
        assert_eq!(dialog(&app).default_parent.as_deref(), Some("/srv/trees"));
        let operation = resolution(&app);

        let destination = PathBuf::from("/srv/trees/topic-one");
        let request = CreateWorktreeRequest {
            repository: repository.clone(),
            managed_root: "/srv/trees".into(),
            managed_ignore_root: None,
            destination: destination.clone(),
            branch: crate::repository::ValidatedBranchName::parse("topic/one").unwrap(),
            base: crate::repository::BaseRevision::object_id("a".repeat(40)).unwrap(),
            track: false,
            operation_id: operation,
            setup_intent: None,
            resolution_warnings: Vec::new(),
            replaces_missing: false,
        };
        drop(app.update(Message::WorktreeInputResolved {
            project_id: project,
            operation_id: operation,
            result: Ok(Box::new(request.clone())),
        }));
        assert!(app.dialogs.worktree.is_none());
        let row = |app: &Cagents| {
            let rows = &app.sidebar_model.project(project).unwrap().operations;
            assert_eq!(rows.len(), 1, "{rows:?}");
            rows[0].clone()
        };
        assert_eq!(
            row(&app).phase,
            crate::sidebar::WorktreeOperationPhase::Working
        );

        // It goes on there: closing this window neither waits for it nor
        // stops it.
        assert!(app.running_worktree_creation().is_none());
        let generation = 1;
        drop(app.update(Message::DeviceWorktreeLost {
            operation,
            generation,
            reason: "broken pipe".into(),
        }));
        // It may not even have heard of it.
        assert!(!row(&app).detail.contains("carries on"));
        drop(app.catch_up_device_creations(false));
        drop(app.update(Message::WorktreeProgress(WorktreeProgressEvent {
            operation_id: operation,
            generation,
            stage: WorktreeProgressStage::RunningGit,
        })));
        drop(app.update(Message::DeviceWorktreeLost {
            operation,
            generation,
            reason: "broken pipe".into(),
        }));
        assert!(row(&app).detail.contains("studio carries on"));
        assert_eq!(
            row(&app).phase,
            crate::sidebar::WorktreeOperationPhase::Working
        );
        drop(
            app.update(Message::Sidebar(SidebarAction::CancelWorktreeOperation(
                operation,
            ))),
        );
        assert!(row(&app).detail.contains("cancelled once studio answers"));
        drop(app.catch_up_device_creations(false));
        assert!(row(&app).detail.contains("Cancelling"));

        // It was finished before the cancellation reached it.
        drop(app.update(Message::WorktreeOperationFinished {
            operation,
            generation,
            result: Ok(Box::new(crate::repository::WorktreeOperationReport {
                operation_id: operation,
                generation,
                request: Some(request),
                state: WorktreeOperationState::Created,
                outcome: Some(WorktreeCreationOutcome::Created {
                    worktree: crate::repository::WorktreeRecord {
                        id: crate::repository::stable_worktree_id(&destination),
                        path: destination,
                        branch: Some("refs/heads/topic/one".into()),
                        head_oid: None,
                        detached: false,
                        bare: false,
                        lock: crate::repository::WorktreeLock::default(),
                        prunable_reason: None,
                        created_at_unix_ms: None,
                    },
                    warnings: Vec::new(),
                }),
                detail: "Created".into(),
                created_at_unix_ms: 1,
            })),
        }));
        assert!(row(&app).detail.contains("Created"));

        // The device keeps the journal, so a dismissal has nothing to outlast
        // here, and nothing would forget it.
        app.report_notice(
            TransientNotice::warning(Raised::Background, "It couldn't be confirmed.")
                .with_key(NoticeKey::WorktreeCreate(operation)),
        );
        assert!(app.notice_stands(NoticeKey::WorktreeCreate(operation)));
        drop(app.acknowledge_notices(None));
        assert!(app.project_ui.dismissed_creations.is_empty());

        drop(app.update(Message::WorktreeSetupPrepared {
            creation: OperationId::new(),
            asked: Instant::now(),
            worktree: "/srv/trees/topic-one".into(),
            result: Err("The disk is full.".into()),
        }));
        let notice = &app.notices.entries.back().expect("a notice").notice;
        assert!(
            notice.message.contains(
                "`cagents work setup prepare /srv/trees/topic-one` in a terminal on the device:"
            ),
            "{}",
            notice.message
        );
    }

    #[test]
    fn invalid_worktree_setup_config_is_non_blocking_and_setup_recipe_is_marked() {
        let mut fixture = fixture();
        let repo = PathBuf::from("/tmp/repo");
        let _ = fixture.app.open_worktree_dialog(
            fixture.project,
            repo.clone(),
            WorktreeDraft::branch("feat/broken-config"),
            None,
        );
        let _ = fixture.app.update(Message::WorktreeProjectLoaded {
            dialog: dialog(&fixture.app).id,
            result: Ok(Box::new(Project {
                managed_directory: ".worktrees".into(),
                setup: Err("invalid TOML".into()),
            })),
        });
        let dialog = fixture.app.dialogs.worktree.as_ref().unwrap();
        assert!(
            dialog.can_submit(),
            "invalid setup config must not block creation"
        );
        assert!(dialog.setup_intent().is_none());
        assert!(fixture.app.worktree_dialog_view().is_some());

        let recipe = worktree_setup_launch_recipe(
            PathBuf::from("/tmp/worktree"),
            "mise trust && npm ci".into(),
        );
        assert!(crate::upgrade::is_worktree_setup_recipe(&recipe));
        assert_eq!(recipe.program, "/bin/sh");
        assert_eq!(recipe.arguments, vec!["-c", "mise trust && npm ci"]);
    }
}
