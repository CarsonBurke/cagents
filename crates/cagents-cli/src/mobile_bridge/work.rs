//! Starting work from the phone ([`api::Feature::StartWork`]): a channel in
//! an open project, in its main checkout, one of its worktrees or a new one,
//! and an agent in a channel with a first message.
//!
//! The phone may do only what the person could do at the desktop, through
//! the same daemon requests the desktop and the CLI make. It never names a
//! path: a project is named by the ID the `sessions` event lists it under,
//! matched against the open projects of a workspace model read for the
//! request; a channel by its ID; a worktree by the name the phone sees it
//! under, among the project's own. Providers and permission modes are those
//! a new conversation on the desktop offers, without what the person turned
//! off or policy on this computer forbids.

use std::{borrow::Cow, collections::BTreeMap, path::PathBuf, sync::Arc};

use cagents_mobile_api as api;

use cagents::{
    account::{
        Account, AccountHome, AccountId,
        home::Homes,
        observations::{CatalogObservation, Entry},
        registry::Registry,
        routing,
    },
    agent::Provider,
    agent_execution::{
        Accepted, Agent, Authority, Destination, Operation, Placement, Reply, Spec, Submit,
        Submitted, Target, valid_reasoning_effort,
    },
    chat::{Launch, compose, draft_commands::Place, draft_model, permission_mode},
    control::{ControlClient, ControlError},
    device_service,
    model::{ChannelId, ChannelTitleSource, LaunchRecipe, ProjectKind, TerminalId},
    names::is_bidi_control,
    new_agents::{self, Computer, Defaults, Harness, Replaced},
    project_location::files_written,
    settings::AppSettings,
    workspace_model::{self, ModelEdit, ModelProject, WorkspaceModel},
};

use super::{account_view::AccountView, history, translate};

/// The longest channel title the phone may give, in characters.
pub const MAX_TITLE_CHARS: usize = 200;
/// The longest branch name the phone may give, in bytes. Its folder name,
/// which the desktop derives from it, is held to 80 characters besides.
pub const MAX_BRANCH_BYTES: usize = 200;

/// Reads the person's settings for what a new conversation starts with.
pub type LoadSettings = Arc<dyn Fn() -> Result<AppSettings, api::Error> + Send + Sync>;

/// This computer's settings: the defaults when there are none yet, and
/// refused when they can't be read, since the defaults would turn back on
/// a provider the person turned off.
pub fn installation_settings() -> LoadSettings {
    Arc::new(|| {
        let unreadable = |detail: &dyn std::fmt::Display| api::Error {
            open_url: None,
            code: api::ErrorCode::Unavailable,
            message: format!("The computer couldn't read cagents' settings: {detail}"),
        };
        let path = cagents::instance::settings_path()
            .ok_or_else(|| unreadable(&"it has no place for them"))?;
        cagents::settings::load(path).map_err(|error| unreadable(&error))
    })
}

/// Held while a bridge changes the computer for its phone: makes a
/// worktree or channel, or starts an agent. Every bridge of this cagents
/// takes it from beside the daemon's socket, so one change runs at a time,
/// however many phones, or connections of one phone, ask.
pub struct ChangeLock {
    _held: cagents::instance::OwnedLock,
}

impl ChangeLock {
    /// Takes it without waiting, beside `socket`; refused while another
    /// bridge holds it, or when it can't be taken.
    pub fn take(socket: &std::path::Path) -> Result<Self, api::Error> {
        let path = socket.with_file_name(CHANGE_LOCK);
        match cagents::instance::owned_lock(&path, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(held) => Ok(Self { _held: held }),
            Err(held) if held.kind() == std::io::ErrorKind::WouldBlock => Err(error(
                api::ErrorCode::Unavailable,
                "Something else is being started on this computer; try again shortly.",
            )),
            Err(failed) => Err(error(
                api::ErrorCode::Unavailable,
                &format!("Couldn't start it: {failed}"),
            )),
        }
    }
}

/// The name of the [`ChangeLock`]'s file.
const CHANGE_LOCK: &str = "mobile-work.lock";

/// A start-work request whose parameters have been checked on their own.
#[derive(Debug)]
pub enum Request {
    Options {
        project: String,
        worktree: Option<String>,
        fresh: bool,
    },
    Commands {
        project: String,
        worktree: Option<String>,
        provider: String,
        account: Option<String>,
    },
    CreateWorktree {
        project: String,
        branch: String,
    },
    CreateChannel {
        project: String,
        channel: ChannelId,
        title: String,
        worktree: Option<String>,
    },
    StartSession {
        channel: ChannelId,
        surface: cagents::agent_execution::Surface,
        provider: String,
        choices: Choices,
        prompt: String,
        idempotency_key: String,
        attached: Option<Attached>,
    },
    SearchHistory(history::Query),
    ReopenConversation(TerminalId),
    ResumeConversation(history::Resume),
}

impl Request {
    /// The request `call` makes, or why its parameters don't fit; `None` for
    /// a call that isn't one of these.
    pub fn of(call: api::Call) -> Option<Result<Self, api::Error>> {
        Some(match call {
            api::Call::WorkOptions {
                project,
                worktree,
                fresh,
            } => Ok(Self::Options {
                project,
                worktree,
                fresh,
            }),
            api::Call::WorkCommands {
                project,
                worktree,
                provider,
                account,
            } => Ok(Self::Commands {
                project,
                worktree,
                provider,
                account,
            }),
            api::Call::CreateWorktree { project, branch } => {
                branch_folder(&branch).map(|_| Self::CreateWorktree { project, branch })
            }
            api::Call::CreateChannel {
                project,
                channel,
                title,
                worktree,
            } => (|| {
                Ok(Self::CreateChannel {
                    project,
                    channel: channel_id(&channel)?,
                    title: channel_title(&title)?,
                    worktree,
                })
            })(),
            api::Call::StartSession {
                channel,
                surface,
                provider,
                permission_mode,
                model,
                reasoning,
                account,
                prompt,
                idempotency_key,
            } => started(
                &channel,
                surface,
                provider,
                Choices {
                    permission_mode,
                    model,
                    reasoning,
                    account,
                },
                prompt,
                idempotency_key,
                None,
            ),
            api::Call::StartAttached(start) => {
                Attached::of(start.images, start.files, &start.prompt).and_then(|attached| {
                    started(
                        &start.channel,
                        api::Surface::Chat,
                        start.provider,
                        Choices {
                            permission_mode: start.permission_mode,
                            model: start.model,
                            reasoning: start.reasoning,
                            account: start.account,
                        },
                        start.prompt,
                        start.idempotency_key,
                        Some(attached),
                    )
                })
            }
            api::Call::SearchHistory {
                query,
                project,
                from,
            } => history::Query::of(query, project, from).map(Self::SearchHistory),
            api::Call::ReopenConversation { session } => session
                .parse()
                .map(Self::ReopenConversation)
                .map_err(|_| bad_request("Name the chat by a UUID.")),
            api::Call::ResumeConversation {
                conversation,
                prompt,
                idempotency_key,
            } => history::Resume::of(&conversation, prompt, idempotency_key)
                .map(Self::ResumeConversation),
            _ => return None,
        })
    }

    /// Takes the staged files it names, so that nothing else sends them. One
    /// that isn't there matters only if the agent hasn't started yet.
    pub fn take_files(&mut self, staged: &super::files::Files) {
        if let Self::StartSession {
            attached: Some(attached),
            ..
        } = self
            && !attached.uploads.is_empty()
        {
            attached.files = staged.take(&attached.uploads);
        }
    }

    /// Whether it changes the computer; reading the options, the commands or
    /// the histories doesn't.
    pub fn changes(&self) -> bool {
        !matches!(
            self,
            Self::Options { .. } | Self::Commands { .. } | Self::SearchHistory(_)
        )
    }

    /// Whether one bridge at a time may do it ([`ChangeLock`]). Going on with
    /// a conversation needs no turn: the daemon itself lets one agent have
    /// it, and it may take a while to find.
    pub fn takes_turns(&self) -> bool {
        self.changes() && !self.goes_on()
    }

    /// Whether it goes on with a saved conversation.
    pub fn goes_on(&self) -> bool {
        matches!(
            self,
            Self::ReopenConversation(_) | Self::ResumeConversation(_)
        )
    }

    /// Whether it waits for provider CLIs, which can take most of a minute.
    pub fn waits_for_providers(&self) -> bool {
        matches!(self, Self::Options { fresh: true, .. })
    }

    /// Whether it reads the commands a new chat can begin with.
    pub fn reads_commands(&self) -> bool {
        matches!(self, Self::Commands { .. })
    }

    /// Carries the request out over `control`, as the person, and says what
    /// the phone is told: the fields of its `ok`, or why not.
    pub fn run(
        self,
        control: &mut ControlClient,
        settings: &AppSettings,
    ) -> Result<Done, api::Error> {
        match self {
            Self::Options {
                project,
                worktree,
                fresh,
            } => {
                let model = read_model(control)?;
                let project = open_project(&model, &project)?;
                let main = main_checkout(project);
                let directory = match worktree {
                    Some(name) => Some(self::worktree(project, &name)?),
                    None => main.clone(),
                };
                let mut accounts = Accounts::read(control);
                if fresh {
                    accounts.renew_models(control, settings, &project.repository);
                }
                Ok(Done::Options(options(
                    project,
                    main.is_some(),
                    directory.as_deref(),
                    settings,
                    &accounts,
                )))
            }
            Self::Commands {
                project,
                worktree,
                provider,
                account,
            } => {
                let model = read_model(control)?;
                let project = open_project(&model, &project)?;
                let directory = match worktree {
                    Some(name) => self::worktree(project, &name)?,
                    None => main_checkout(project).ok_or_else(|| {
                        bad_request("This project has no main checkout to start in.")
                    })?,
                };
                let accounts = Accounts::read(control);
                let provider = offered_provider(settings, &accounts, &provider)?;
                let runs_as = accounts.chosen(&project.repository, provider, account.as_deref())?;
                commands(control, provider, directory, runs_as.first()).map(Done::Commands)
            }
            Self::CreateWorktree { project, branch } => {
                let model = read_model(control)?;
                let project = open_project(&model, &project)?;
                create_worktree(control, project, &branch).map(Done::Worktree)
            }
            Self::CreateChannel {
                project,
                channel,
                title,
                worktree,
            } => {
                let model = read_model(control)?;
                let project = open_project(&model, &project)?;
                create_channel(
                    control,
                    &model,
                    project,
                    channel,
                    title,
                    worktree.as_deref(),
                )
                .map(Done::Channel)
            }
            Self::StartSession {
                channel,
                surface,
                provider,
                choices,
                prompt,
                idempotency_key,
                attached,
            } => {
                // Asked before anything the phone chose is checked: what the
                // computer offers may have changed since it started.
                if control.continues_saved_conversations()
                    && let Some(earlier) = earlier(control, &idempotency_key)?
                {
                    return if asked_for(
                        &earlier.request,
                        channel,
                        surface,
                        &provider,
                        &choices,
                        &prompt,
                    ) {
                        Ok(Done::started(&earlier.accepted.agent))
                    } else {
                        Err(different_start())
                    };
                }
                let workspace = read_model(control)?;
                let (project, directory) = channel_home(&workspace, channel)?;
                let accounts = Accounts::read(control);
                // The start names its account, and policy is read for it.
                if accounts.registry.is_none() {
                    return Err(error(
                        api::ErrorCode::Unavailable,
                        "Couldn't read the computer's accounts; try again shortly.",
                    ));
                }
                let submit = submission(
                    settings,
                    &accounts,
                    project,
                    directory,
                    channel,
                    surface,
                    &provider,
                    choices,
                    prompt,
                    idempotency_key,
                )?;
                match attached {
                    None => accept(control, submit),
                    Some(attached) => attached.start(control, submit),
                }
                .map(|accepted| Done::started(&accepted.agent))
            }
            Self::SearchHistory(query) => history::search(control, query),
            Self::ReopenConversation(session) => history::reopen(control, session),
            Self::ResumeConversation(resume) => history::resume(control, resume),
        }
    }
}

/// A `session.start`, or with `attached` a `session.start_attached`, whose
/// parameters fit on their own.
fn started(
    channel: &str,
    surface: api::Surface,
    provider: String,
    choices: Choices,
    prompt: String,
    idempotency_key: String,
    attached: Option<Attached>,
) -> Result<Request, api::Error> {
    if uuid::Uuid::parse_str(&idempotency_key).is_err() {
        return Err(bad_request(
            "Start the agent with a UUID as its idempotency key.",
        ));
    }
    if prompt.trim().is_empty() {
        return Err(bad_request("Write the agent's first message."));
    }
    if choices
        .model
        .as_deref()
        .is_some_and(|model| model.trim().is_empty() || model != model.trim())
    {
        return Err(bad_request("Name the model by its ID."));
    }
    if choices
        .reasoning
        .as_deref()
        .is_some_and(|effort| !valid_reasoning_effort(effort))
    {
        return Err(bad_request("Name the reasoning effort as the agent does."));
    }
    Ok(Request::StartSession {
        channel: channel_id(channel)?,
        surface: match surface {
            api::Surface::Chat => cagents::agent_execution::Surface::Chat,
            api::Surface::Terminal => cagents::agent_execution::Surface::Terminal,
            api::Surface::Unknown => {
                return Err(bad_request(
                    "This computer's cagents can't start an agent there; update it.",
                ));
            }
        },
        provider,
        choices,
        prompt,
        idempotency_key,
        attached,
    })
}

/// What a new agent's first message carries.
#[derive(Debug)]
pub struct Attached {
    images: Vec<api::ImageUpload>,
    /// The staged files, as the phone names them.
    uploads: Vec<String>,
    /// Those files, once [`Request::take_files`] looked for them.
    files: Result<super::files::Taken, api::Error>,
}

impl Attached {
    fn of(
        images: Vec<api::ImageUpload>,
        uploads: Vec<String>,
        prompt: &str,
    ) -> Result<Self, api::Error> {
        if (images.is_empty() && uploads.is_empty())
            || images.len() > api::MAX_UPLOAD_IMAGES
            || uploads.len() > api::MAX_UPLOAD_FILES
        {
            return Err(bad_request(&format!(
                "Attach up to {} images and {} files to the first message.",
                api::MAX_UPLOAD_IMAGES,
                api::MAX_UPLOAD_FILES
            )));
        }
        if prompt.len() > api::MAX_IMAGE_TEXT_BYTES
            || images
                .iter()
                .any(|image| image.name.len() > api::MAX_IMAGE_NAME_BYTES)
        {
            return Err(bad_request("The message or an image name is too long."));
        }
        Ok(Self {
            images,
            uploads,
            files: Ok(super::files::Taken::default()),
        })
    }

    /// Has the daemon accept `submit` with these.
    fn start(self, control: &mut ControlClient, submit: Submit) -> Result<Accepted, api::Error> {
        if !control.starts_attached() {
            return Err(error(
                api::ErrorCode::Unavailable,
                "Update cagents on the computer to attach files to a new chat.",
            ));
        }
        let files = self.files?;
        let mut attachments = super::details::store_images(&self.images)?;
        attachments.extend(files.attachments());
        let sent = files.sent();
        match control.start_attached(Authority::default(), submit, attachments) {
            Ok(accepted) => {
                sent.delivered();
                Ok(accepted)
            }
            Err(failure) => {
                // One that may have started its agent has the files.
                if matches!(
                    failure,
                    ControlError::NotSent(_) | ControlError::Remote { .. }
                ) {
                    sent.refused();
                }
                Err(not_accepted(failure))
            }
        }
    }
}

/// What a request did, for its `ok`.
#[derive(Debug, PartialEq)]
pub enum Done {
    Options(api::StartOptions),
    Commands(api::Catalog),
    Worktree(String),
    Channel(ChannelId),
    Started {
        agent: String,
        session: Option<String>,
    },
    Saved(api::SavedConversations),
    Reopened(TerminalId),
}

impl Done {
    pub(super) fn started(agent: &Agent) -> Self {
        Self::Started {
            agent: agent.id.to_string(),
            session: agent
                .session
                .as_ref()
                .map(|session| session.id().to_string()),
        }
    }

    pub fn reply(self) -> api::Reply {
        let nothing = api::Reply::default();
        match self {
            Self::Options(options) => api::Reply {
                start: Some(Box::new(options)),
                ..nothing
            },
            Self::Commands(catalog) => api::Reply {
                catalog: Some(Box::new(catalog)),
                ..nothing
            },
            Self::Worktree(name) => api::Reply {
                worktree: Some(name),
                ..nothing
            },
            Self::Channel(id) => api::Reply {
                channel: Some(id.to_string()),
                ..nothing
            },
            Self::Started { agent, session } => api::Reply {
                agent: Some(agent),
                session,
                ..nothing
            },
            Self::Saved(saved) => api::Reply {
                saved: Some(Box::new(saved)),
                ..nothing
            },
            Self::Reopened(session) => api::Reply {
                session: Some(session.to_string()),
                ..nothing
            },
        }
    }
}

pub(super) fn bad_request(message: &str) -> api::Error {
    error(api::ErrorCode::BadRequest, message)
}

pub(super) fn not_found(message: &str) -> api::Error {
    error(api::ErrorCode::NotFound, message)
}

fn not_allowed(message: &str) -> api::Error {
    error(api::ErrorCode::NotAllowed, message)
}

pub(super) fn error(code: api::ErrorCode, message: &str) -> api::Error {
    api::Error {
        open_url: None,
        code,
        message: message.into(),
    }
}

fn channel_id(text: &str) -> Result<ChannelId, api::Error> {
    text.parse()
        .map_err(|_| bad_request("Name the channel by a UUID."))
}

/// A character that would make a name read otherwise than it is, or break
/// its line: a control character; a bidi mark, embedding, override or
/// isolate; a line or paragraph separator; or one that shows nothing, a
/// format character or a Hangul filler. The joiners stay, which emoji and
/// some scripts need.
fn hidden(character: char) -> bool {
    use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
    character.is_control()
        || is_bidi_control(character)
        || matches!(
            character.general_category(),
            GeneralCategory::LineSeparator | GeneralCategory::ParagraphSeparator
        )
        || (character.general_category() == GeneralCategory::Format
            && !matches!(character, '\u{200C}' | '\u{200D}'))
        || matches!(character, '\u{115F}' | '\u{1160}' | '\u{3164}' | '\u{FFA0}')
}

fn channel_title(title: &str) -> Result<String, api::Error> {
    let title = title.trim();
    if title.chars().count() > MAX_TITLE_CHARS || title.chars().any(hidden) {
        return Err(bad_request(&format!(
            "A channel's name is one line of at most {MAX_TITLE_CHARS} characters."
        )));
    }
    Ok(title.to_owned())
}

/// The folder a new worktree on `branch` gets in the project's managed
/// worktree folder: the branch with each `/` as `-`, as a desktop's new
/// worktree names it when no folder is given.
fn branch_folder(branch: &str) -> Result<String, api::Error> {
    if branch.is_empty()
        || branch != branch.trim()
        || branch.len() > MAX_BRANCH_BYTES
        || branch.chars().any(hidden)
    {
        return Err(bad_request("Name the new branch."));
    }
    let folder = branch.replace('/', "-");
    device_service::worktree_name(&folder).map_err(|_| {
        bad_request(
            "A branch name can have at most 80 letters, digits, dots, hyphens, underscores or slashes, and can't start with a hyphen.",
        )
    })?;
    Ok(folder)
}

pub(super) fn read_model(control: &mut ControlClient) -> Result<WorkspaceModel, api::Error> {
    control.read_workspace_model().map_err(not_done)
}

/// The open project the phone names by `id`, the text the `sessions` event
/// gives it as [`api::Project::id`]. The text is only ever compared with the
/// open projects' own: one the person hasn't opened, or has closed, isn't
/// found, whatever path it spells.
pub(super) fn open_project<'a>(
    model: &'a WorkspaceModel,
    id: &str,
) -> Result<&'a ModelProject, api::Error> {
    let mut named = model.projects.iter().filter(|project| {
        !model.closed_projects.contains(&project.repository)
            && translate::path_text(&project.repository) == id
    });
    match (named.next(), named.next()) {
        (Some(project), None) => Ok(project),
        _ => Err(not_found("That project isn't open on this computer.")),
    }
}

/// The project's linked worktrees on disk, each with the name the phone
/// sees it under.
pub(super) fn worktrees(project: &ModelProject) -> Vec<(String, PathBuf)> {
    if project.kind != ProjectKind::Git {
        return Vec::new();
    }
    workspace_model::linked_worktrees(&project.repository)
        .into_iter()
        .map(|checkout| {
            (
                translate::worktree_name(&project.repository, &checkout),
                checkout,
            )
        })
        .collect()
}

/// The one worktree of `project` the phone names `name`.
fn worktree(project: &ModelProject, name: &str) -> Result<PathBuf, api::Error> {
    let mut named = worktrees(project)
        .into_iter()
        .filter(|(held, _)| held == name);
    match (named.next(), named.next()) {
        (Some((_, checkout)), None) => Ok(checkout),
        (Some(_), Some(_)) => Err(bad_request(
            "More than one of the project's worktrees has that name.",
        )),
        (None, _) => Err(not_found("The project has no worktree of that name.")),
    }
}

/// Whether the project is a Git repository now. The registry keeps the kind of
/// one whose `.git` was removed from its folder, which is a plain folder again.
fn has_repository(project: &ModelProject) -> bool {
    project.kind == ProjectKind::Git
        && !matches!(
            cagents::project_location::recorded_repository(&project.repository),
            Ok(None)
        )
}

/// The project's main checkout: a folder itself, or the checkout of a Git
/// repository, as `cagents agent spawn` finds it. `None` when the repository
/// has none it can be found from, such as a bare one, or a separate Git
/// directory without a recorded checkout.
pub(super) fn main_checkout(project: &ModelProject) -> Option<PathBuf> {
    let repository = &project.repository;
    if project.kind == ProjectKind::Folder {
        return Some(repository.clone());
    }
    if !has_repository(project) {
        // Without its `HEAD`, a Git directory is no repository either.
        let metadata = ["objects", "refs"]
            .iter()
            .all(|name| repository.join(name).is_dir());
        return (!metadata).then(|| repository.clone());
    }
    let lexical = workspace_model::primary_checkout(repository);
    if lexical != repository {
        return Some(lexical.to_path_buf());
    }
    cagents::project_location::primary_git_checkout(
        repository,
        repository,
        &cagents::process::CancellationToken::new(),
    )
}

/// What the daemon's Accounts says, read once for a request: which
/// providers' CLIs it finds, the accounts new work runs on, and the models
/// each provider last listed. What it can't say is left out, as a window
/// leaves it before Accounts has answered.
#[derive(Default)]
pub(super) struct Accounts {
    /// Who can start an agent. What the daemon can't say rules nothing out.
    pub(super) computer: Computer,
    /// With the homes its accounts live in; absent when unreadable.
    pub(super) registry: Option<(Registry, Option<Homes>)>,
    /// Where the daemon's provider CLIs keep their own login.
    system_homes: BTreeMap<Provider, PathBuf>,
    catalogs: BTreeMap<Provider, CatalogObservation>,
    /// What each account's own CLI listed, which its provider's latest list
    /// stands in for where there is none.
    account_catalogs: BTreeMap<AccountId, CatalogObservation>,
    /// Each account's last reading: who it is signed in as and what it has
    /// left.
    pub(super) entries: BTreeMap<AccountId, Entry>,
}

impl Accounts {
    fn read(control: &mut ControlClient) -> Self {
        Self::answered(control).unwrap_or_default()
    }

    /// What the daemon says of them, where it does.
    pub(super) fn answered(control: &mut ControlClient) -> Option<Self> {
        match control.device_operation(device_service::Operation::AccountsRead) {
            Ok(device_service::Reply::Accounts(snapshot)) => Some(Self::of(&snapshot)),
            _ => None,
        }
    }

    /// Has the daemon ask again for the models of every account a new agent in
    /// `repository` can run as or the phone can choose, where its lists are
    /// out of date. One it can't read keeps what it last listed.
    fn renew_models(
        &mut self,
        control: &mut ControlClient,
        settings: &AppSettings,
        repository: &std::path::Path,
    ) {
        let accounts: std::collections::BTreeSet<AccountId> = offered(settings, self)
            .into_iter()
            .flat_map(|provider| {
                // Omp's own sign-ins are no account of the registry's.
                let runs_as = match self.runs_as(repository, provider) {
                    RunsAs::Fixed(account) => vec![account],
                    RunsAs::Switched(accounts) => accounts,
                    RunsAs::Unknown => Vec::new(),
                };
                runs_as.into_iter().chain(self.of_provider(provider))
            })
            .map(|account| account.id())
            .collect();
        if accounts.is_empty() {
            return;
        }
        match control.account_models(accounts.into_iter().collect()) {
            Ok(Some(listed)) => {
                // These lists also stand in for those of accounts that have
                // none, and a start is checked against that.
                if let Some(renewed) = Self::answered(control) {
                    *self = renewed;
                }
                self.account_catalogs.extend(listed);
            }
            Ok(None) => {}
            Err(error) => tracing::debug!(%error, "account models not read"),
        }
    }

    /// From the daemon's Accounts snapshot, field by field, so that one it
    /// can't read costs only what it says.
    pub(super) fn of(snapshot: &serde_json::Value) -> Self {
        fn field<T: serde::de::DeserializeOwned>(
            snapshot: &serde_json::Value,
            name: &str,
        ) -> Option<T> {
            serde_json::from_value(snapshot.get(name)?.clone()).ok()
        }
        let cache_keys: BTreeMap<AccountId, String> =
            field(snapshot, "cache_keys").unwrap_or_default();
        // Accounts that share a login share what is kept under its key.
        fn keyed<T: Clone>(
            cache_keys: &BTreeMap<AccountId, String>,
            kept: Option<BTreeMap<String, T>>,
        ) -> BTreeMap<AccountId, T> {
            let kept = kept.unwrap_or_default();
            cache_keys
                .iter()
                .filter_map(|(id, key)| Some((id.clone(), kept.get(key)?.clone())))
                .collect()
        }
        Self {
            computer: Computer::read(snapshot),
            registry: field::<Registry>(snapshot, "registry")
                // One a newer cagents wrote says more than this one reads.
                .filter(|registry| !registry.is_newer())
                // Without the homes its accounts live in, a project's
                // account would read as the system's.
                .zip(field::<Option<Homes>>(snapshot, "homes")),
            system_homes: field(snapshot, "system_homes").unwrap_or_default(),
            catalogs: field(snapshot, "catalogs").unwrap_or_default(),
            account_catalogs: keyed(&cache_keys, field(snapshot, "account_catalogs")),
            entries: keyed(&cache_keys, field(snapshot, "entries")),
        }
    }

    /// The accounts of `provider` this computer has, in the order the
    /// desktop lists them. None while the daemon can't say.
    pub(super) fn of_provider(&self, provider: Provider) -> Vec<Account> {
        let Some((registry, homes)) = &self.registry else {
            return Vec::new();
        };
        registry
            .accounts(homes.as_ref())
            .into_iter()
            .filter(|account| account.provider == provider)
            .map(|account| self.located(account))
            .collect()
    }

    /// Who a new agent of `provider` in `repository` runs as when the phone
    /// names no account: as the desktop's new conversation chooses
    /// ([`Registry::fixed_account`]).
    fn runs_as(&self, repository: &std::path::Path, provider: Provider) -> RunsAs {
        let Some((registry, homes)) = &self.registry else {
            return RunsAs::Unknown;
        };
        let homes = homes.as_ref();
        if let Some(account) = registry.fixed_account(repository, provider, homes) {
            return RunsAs::Fixed(self.located(account));
        }
        // The launch keeps the preferred account until it runs out, and then
        // takes another of the provider's accounts.
        let preferred = registry.project_default_account(repository, provider, homes);
        let preferred_id = preferred.id();
        let others = registry
            .accounts(homes)
            .into_iter()
            .filter(|account| account.provider == provider && account.id() != preferred_id);
        RunsAs::Switched(
            std::iter::once(preferred)
                .chain(others)
                .map(|account| self.located(account))
                .collect(),
        )
    }

    /// Who a new agent of `provider` in `repository` runs as where the phone
    /// chose the account `id`, or none.
    fn chosen(
        &self,
        repository: &std::path::Path,
        provider: Provider,
        id: Option<&str>,
    ) -> Result<RunsAs, api::Error> {
        let Some(id) = id else {
            return Ok(self.runs_as(repository, provider));
        };
        self.of_provider(provider)
            .into_iter()
            .find(|account| account.id().as_str() == id)
            .map(RunsAs::Fixed)
            .ok_or_else(|| {
                bad_request(&format!(
                    "{} no longer has that account on this computer; choose another.",
                    provider.label()
                ))
            })
    }

    /// The account the daemon picks for `runs_as` while it can take work:
    /// the person's default for `provider`, where they have one.
    fn preferred(&self, provider: Provider, runs_as: &RunsAs) -> Option<AccountId> {
        let (registry, _) = self.registry.as_ref()?;
        match runs_as {
            RunsAs::Switched(accounts) if !registry.automatic(provider) => {
                accounts.first().map(Account::id)
            }
            _ => None,
        }
    }

    /// The models a new agent of `provider` running as `runs_as` can choose
    /// from: those of the account it starts on first, and those only another
    /// account lists where the daemon would start it there for them.
    fn catalog(&self, provider: Provider, runs_as: &RunsAs) -> Option<Cow<'_, CatalogObservation>> {
        let own = CatalogObservation::for_account(
            runs_as
                .first()
                .and_then(|account| self.account_catalogs.get(&account.id())),
            self.catalogs.get(&provider),
        )?;
        let mut offered = Cow::Borrowed(own);
        let RunsAs::Switched(accounts) = runs_as else {
            return Some(offered);
        };
        // Work stays on the person's default, whatever that lists. Where an
        // Antigravity model starts goes by its quota, which isn't read here.
        let Some((registry, _)) = self.registry.as_ref().filter(|(registry, _)| {
            provider != Provider::Antigravity && registry.automatic(provider)
        }) else {
            return Some(offered);
        };
        let now = cagents::chat::now_ms().unwrap_or_default();
        let view = AccountView {
            registry,
            entries: &self.entries,
            now,
        };
        let lists: Vec<_> = accounts
            .iter()
            .filter(|account| {
                let standing = view.standing(account);
                !standing.signed_out && !standing.limited
            })
            .map(|account| self.account_catalogs.get(&account.id()))
            .collect();
        // Work goes to another account only while that is known to have usage
        // and to be signed in as the login it was added with.
        let listers = accounts
            .iter()
            .skip(1)
            .filter(|account| {
                self.entries.get(&account.id()).is_some_and(|entry| {
                    routing::available(&entry.snapshot, now)
                        && registry.takes_work_as(account, entry.identity.as_ref())
                })
            })
            .filter_map(|account| self.account_catalogs.get(&account.id()));
        for list in listers {
            for model in &list.models {
                // The daemon passes over an account only where its recent list
                // lacks the model, so one it can't tell of could be picked.
                if list.offers(&model.id, now) != Some(true)
                    || offered.models.iter().any(|known| known.id == model.id)
                    || !lists
                        .iter()
                        .all(|list| list.is_some_and(|list| list.offers(&model.id, now).is_some()))
                {
                    continue;
                }
                let offered = offered.to_mut();
                offered.catalog.models.push(model.clone());
                if let Some(effort) = list.reasoning_defaults.get(&model.id) {
                    offered
                        .catalog
                        .reasoning_defaults
                        .insert(model.id.clone(), effort.clone());
                }
                // Without reports, the levels listed with a model count.
                if let Some(at) = list
                    .reasoning_observed_at
                    .as_ref()
                    .and_then(|reported| reported.get(&model.id))
                    && let Some(reported) = &mut offered.reasoning_observed_at
                {
                    Arc::make_mut(reported).insert(model.id.clone(), *at);
                }
            }
        }
        Some(offered)
    }

    /// `account` with the daemon's own system home, where a window shows it
    /// too, rather than the one this process would find.
    fn located(&self, mut account: Account) -> Account {
        if account.is_system()
            && let Some(path) = self.system_homes.get(&account.provider)
        {
            account.home = AccountHome::SystemAt { path: path.clone() };
        }
        account
    }
}

/// Codex's mode that reads files without changing them.
const CODEX_READ_ONLY: &str = "readOnly";

/// Who a new agent runs as.
enum RunsAs {
    /// This account, settled before it launches, which the start names.
    Fixed(Account),
    /// Whichever of these the daemon picks when it launches.
    Switched(Vec<Account>),
    /// The daemon couldn't say, so the start leaves it to the daemon.
    Unknown,
}

impl RunsAs {
    /// The account the start names.
    fn account(&self) -> Option<AccountId> {
        match self {
            Self::Fixed(account) => Some(account.id()),
            Self::Switched(_) | Self::Unknown => None,
        }
    }

    /// The account it runs as, or starts on while that can take work.
    fn first(&self) -> Option<&Account> {
        match self {
            Self::Fixed(account) => Some(account),
            Self::Switched(accounts) => accounts.first(),
            Self::Unknown => None,
        }
    }

    /// The model `provider`'s own settings start it on in `directory` when
    /// the start names none, for the account it is expected to run as.
    fn configured_model(&self, provider: Provider, directory: &std::path::Path) -> Option<String> {
        let mut recipe = new_agents::policy_recipe(provider, directory);
        self.first()?.bind_home(&mut recipe).ok()?;
        cagents_project_trust::draft_model_configured(&recipe, provider)
    }

    /// Whether a Codex agent in `directory` that is given no permission mode
    /// is known to start read-only, whichever of the accounts it runs as. The
    /// phone sends the mode back as one chosen, so it isn't said of a project
    /// `settings` turn off, which may hold the agent to more.
    fn starts_codex_read_only(&self, directory: &std::path::Path, settings: &AppSettings) -> bool {
        let accounts = self.accounts();
        !accounts.is_empty()
            && cagents_project_trust::answers_readable()
            && accounts.iter().all(|account| {
                let mut recipe = new_agents::policy_recipe(Provider::Codex, directory);
                account.bind_home(&mut recipe).is_ok()
                    && cagents_project_trust::draft_permission::draft_with(
                        &recipe,
                        Provider::Codex,
                        settings,
                    )
                    .as_deref()
                        == Some(CODEX_READ_ONLY)
            })
    }

    /// The accounts it may run as, none where that isn't known.
    fn accounts(&self) -> &[Account] {
        match self {
            Self::Fixed(account) => std::slice::from_ref(account),
            Self::Switched(accounts) => accounts,
            Self::Unknown => &[],
        }
    }

    /// The launches of `provider` in `directory` whose policy applies: one
    /// for each account it may run as. One whose home can't be bound reads
    /// as this process's launch would, as it does when no account is known.
    fn recipes(&self, provider: Provider, directory: &std::path::Path) -> Vec<LaunchRecipe> {
        let mut recipes: Vec<_> = self
            .accounts()
            .iter()
            .map(|account| {
                let mut recipe = new_agents::policy_recipe(provider, directory);
                if account.bind_home(&mut recipe).is_err() {
                    recipe = new_agents::policy_recipe(provider, directory);
                }
                recipe
            })
            .collect();
        if recipes.is_empty() {
            recipes.push(new_agents::policy_recipe(provider, directory));
        }
        recipes
    }
}

/// The providers a new agent can start on, in the order the desktop lists
/// them: those with a native chat that the person hasn't turned off and
/// whose CLI isn't known to be missing.
fn offered(settings: &AppSettings, accounts: &Accounts) -> Vec<Provider> {
    cagents::account::Account::REPORTED
        .into_iter()
        .filter(|provider| {
            provider.has_native_chat()
                && settings.uses_provider(*provider)
                && accounts.computer.lacks(*provider).is_none()
        })
        .collect()
}

/// The one of [`offered`] the phone names `id`.
fn offered_provider(
    settings: &AppSettings,
    accounts: &Accounts,
    id: &str,
) -> Result<Provider, api::Error> {
    offered(settings, accounts)
        .into_iter()
        .find(|offered| translate::provider_id(*offered) == id)
        .ok_or_else(|| bad_request("That agent can't start on this computer."))
}

/// The harness a new agent starts on, as the computer's settings choose it
/// for an agent no conversation starts ([`Defaults::harness`]): one of those
/// [`offered`].
fn default_harness(settings: &AppSettings, accounts: &Accounts) -> Harness {
    let computer = Computer {
        // These settings are this computer's, read for this request.
        turned_off: Provider::ALL
            .into_iter()
            .filter(|provider| !settings.uses_provider(*provider))
            .collect(),
        ..accounts.computer.clone()
    };
    Defaults::of(settings).harness(None, |provider| computer.standing(provider))
}

/// The permission modes a new conversation of `provider` in `directory` can
/// start in, for any account it may run as.
fn permission_modes(
    provider: Provider,
    directory: &std::path::Path,
    runs_as: &RunsAs,
) -> Vec<String> {
    new_agents::startable_modes(provider, &runs_as.recipes(provider, directory))
}

/// The one of `modes` that the person's default for new chats starts
/// `provider` in, where they set one.
fn set_default_mode(
    settings: &AppSettings,
    provider: Provider,
    modes: &[String],
) -> Option<String> {
    let defaults = Defaults::elsewhere(settings);
    defaults
        .sets_permission_mode(provider)
        .then(|| defaults.permission_mode(provider, modes).mode)
        .flatten()
        .map(str::to_owned)
}

/// The model and reasoning effort a new agent of `provider` starts with:
/// the ones the computer's settings choose, while what the provider last
/// listed still offers them.
fn remembered_model(
    settings: &AppSettings,
    catalog: Option<&CatalogObservation>,
    provider: Provider,
) -> (Option<String>, Option<String>) {
    let defaults = Defaults::of(settings);
    let new_agents::Model {
        model, reasoning, ..
    } = defaults.model(provider, catalog);
    // Only what `session.start` would take back, which is checked against
    // the model's listed levels whatever the provider.
    let reasoning = reasoning.filter(|effort| {
        valid_reasoning_effort(effort)
            && model.is_none_or(|model| {
                catalog.is_none_or(|catalog| catalog.takes_reasoning(provider, model, effort))
            })
    });
    (
        model.map(str::to_owned),
        model.and(reasoning).map(str::to_owned),
    )
}

/// What an agent of `provider` running as `runs_as` in `directory` can start
/// with, and what the desktop would start it with, short of a permission mode
/// that holds only there ([`Defaults::elsewhere`]).
fn offer(
    settings: &AppSettings,
    accounts: &Accounts,
    provider: Provider,
    directory: &std::path::Path,
    runs_as: &RunsAs,
) -> api::StartOffer {
    let defaults = Defaults::elsewhere(settings);
    let modes = permission_modes(provider, directory, runs_as);
    let permission = defaults.permission_mode(provider, &modes);
    let catalog = accounts.catalog(provider, runs_as);
    let catalog = catalog.as_deref();
    let gone = |replaced: Replaced| replaced.sentence();
    // Codex's own default is said by its name where it is known, so nobody
    // starts an agent that can't edit files without having seen that.
    let default_permission_mode = permission.mode.or_else(|| {
        (provider == Provider::Codex
            && !permission.must_choose()
            && modes.iter().any(|mode| mode == CODEX_READ_ONLY)
            && runs_as.starts_codex_read_only(directory, settings))
        .then_some(CODEX_READ_ONLY)
    });
    let permission_mode_replaced = permission.dropped.map(|chosen| {
        gone(Replaced::Permission {
            provider,
            chosen: chosen.to_owned(),
            used: permission.mode.map(str::to_owned),
        })
    });
    let model_replaced = defaults.model(provider, catalog).dropped.map(|chosen| {
        gone(Replaced::Model {
            provider,
            chosen: chosen.to_owned(),
            used: catalog
                .and_then(new_agents::default_model_label)
                .map(str::to_owned),
        })
    });
    let (model, reasoning) = remembered_model(settings, catalog, provider);
    let listed = catalog.map_or(&[][..], |catalog| &catalog.models);
    let lists = |id: &&str| listed.iter().any(|model| model.id == **id);
    let default_model = match runs_as.configured_model(provider, directory) {
        // One the list doesn't have is left unsaid, rather than naming the
        // provider's default in its place.
        Some(configured) => draft_model::listed(listed, &configured).map(|model| model.id.as_str()),
        None => catalog
            .and_then(|catalog| catalog.default_model.as_deref())
            .filter(lists)
            // Claude lists its default as a model of its own.
            .or_else(|| Some("default").filter(lists)),
    };
    let in_use: Vec<_> = model.as_deref().into_iter().chain(default_model).collect();
    api::StartOffer {
        default_permission_mode: default_permission_mode.map(str::to_owned),
        permission_mode_replaced,
        must_choose_permission_mode: permission.must_choose(),
        model_replaced,
        permission_modes: modes
            .into_iter()
            .map(|mode| api::PermissionMode {
                label: permission_mode::label(provider, &mode).into(),
                description: permission_mode::description(provider, &mode).into(),
                id: mode,
            })
            .collect(),
        models: listed
            .iter()
            .filter(|model| !model.repeats(listed, &in_use))
            .map(|model| api::ModelChoice {
                id: model.id.clone(),
                label: model.label.clone(),
                reasoning: model.reasoning.clone(),
                default_reasoning: catalog
                    .and_then(|catalog| catalog.reasoning_defaults.get(&model.id))
                    .filter(|effort| model.reasoning.contains(effort))
                    .cloned(),
            })
            .collect(),
        default_model: default_model.map(str::to_owned),
        model,
        reasoning,
    }
}

/// The accounts of `provider` the phone chooses among, where there is a
/// choice: what each is called and has left, and what an agent on it can
/// start with where that differs from `usual`.
fn choosable_accounts(
    settings: &AppSettings,
    accounts: &Accounts,
    provider: Provider,
    directory: &std::path::Path,
    runs_as: &RunsAs,
    usual: &api::StartOffer,
) -> Vec<api::StartAccount> {
    let mut choosable = accounts.of_provider(provider);
    // The desktop leaves out an account whose folder is gone. The one the
    // project is set to, or the person's default, stays, as a start would
    // still go to it.
    let settled = runs_as
        .account()
        .or_else(|| accounts.preferred(provider, runs_as));
    choosable.retain(|account| {
        settled.as_ref() == Some(&account.id())
            || account.resolved_home().is_some_and(|home| home.is_dir())
    });
    let Some((registry, _)) = accounts.registry.as_ref().filter(|_| choosable.len() > 1) else {
        return Vec::new();
    };
    let view = AccountView {
        registry,
        entries: &accounts.entries,
        now: cagents::chat::now_ms().unwrap_or_default(),
    };
    // Numbered by the registry's order, then listed by name.
    let mut offered: Vec<_> = view
        .names(&choosable)
        .into_iter()
        .zip(choosable)
        .map(|(label, account)| {
            let standing = view.standing(&account);
            api::StartAccount {
                id: account.id().to_string(),
                label,
                plan: view.plan(&account),
                allowance: standing.allowance,
                limited: standing.limited,
                signed_out: standing.signed_out,
                usage_state: standing.usage_state,
                offer: Some(offer(
                    settings,
                    accounts,
                    provider,
                    directory,
                    &RunsAs::Fixed(account),
                ))
                .filter(|own| own != usual),
            }
        })
        .collect();
    offered.sort_by_cached_key(|account| cagents::account::name_order::name_order(&account.label));
    offered
}

/// What can start in `project`, with the permission modes allowed in
/// `directory`, where the phone means to start it.
fn options(
    project: &ModelProject,
    has_main_checkout: bool,
    directory: Option<&std::path::Path>,
    settings: &AppSettings,
    accounts: &Accounts,
) -> api::StartOptions {
    let directory =
        directory.unwrap_or_else(|| workspace_model::primary_checkout(&project.repository));
    let harness = default_harness(settings, accounts);
    api::StartOptions {
        providers: offered(settings, accounts)
            .into_iter()
            .map(|provider| {
                let runs_as = accounts.runs_as(&project.repository, provider);
                let offer = offer(settings, accounts, provider, directory, &runs_as);
                let choosable =
                    choosable_accounts(settings, accounts, provider, directory, &runs_as, &offer);
                api::StartProvider {
                    id: translate::provider_id(provider).into(),
                    label: provider.label().into(),
                    // Every agent runs as a native conversation, which a
                    // terminal agent also shows in a terminal.
                    surfaces: vec![api::Surface::Chat, api::Surface::Terminal],
                    default_account: runs_as
                        .account()
                        .filter(|_| !choosable.is_empty())
                        .map(|account| account.to_string()),
                    preferred_account: accounts
                        .preferred(provider, &runs_as)
                        .filter(|_| !choosable.is_empty())
                        .map(|account| account.to_string()),
                    accounts: choosable,
                    offer,
                }
            })
            .collect(),
        default_provider_replaced: harness.stand_in().map(|replaced| replaced.sentence()),
        default_provider: harness
            .provider
            .map(|provider| translate::provider_id(provider).into()),
        can_create_worktrees: has_repository(project) && has_main_checkout,
        worktrees: worktrees(project)
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
    }
}

/// The commands and skills a new chat of `provider` in `directory` can begin
/// with on `account`, as the desktop's new chat lists them: what the
/// provider last listed there, and the skills on disk.
fn commands(
    control: &mut ControlClient,
    provider: Provider,
    directory: PathBuf,
    account: Option<&Account>,
) -> Result<api::Catalog, api::Error> {
    // Where a provider keeps its own is said by the environment the daemon
    // starts it in, which isn't this process's.
    let environment = match control
        .device_operation(device_service::Operation::Home)
        .map_err(not_done)?
    {
        device_service::Reply::Home {
            mut environment, ..
        } => environment.remove(&provider).unwrap_or_default(),
        _ => Default::default(),
    };
    let mut recipe = LaunchRecipe {
        environment,
        ..new_agents::policy_recipe(provider, &directory)
    };
    if let Some(account) = account {
        account
            .bind_launch(&mut recipe)
            .map_err(|message| error(api::ErrorCode::Unavailable, &message))?;
    }
    let launch = Launch {
        provider,
        recipe,
        session_id: None,
        draft_model: None,
    };
    let offered = match Place::of(&launch) {
        Some(place) => control.draft_commands(place).map_err(not_done)?,
        None => None,
    }
    .unwrap_or_default();
    // Without the skills on disk, there are still the provider's commands.
    let found = match control.device_operation(device_service::Operation::Skills { launch }) {
        Ok(device_service::Reply::Skills(found)) => found,
        Ok(_) => Vec::new(),
        Err(error) => {
            tracing::debug!(%error, "skills not read for a new chat");
            Vec::new()
        }
    };
    let mut commands = translate::commands(&offered.commands);
    commands.retain(|command| !desktops_own(provider, &command.name));
    Ok(api::Catalog {
        commands,
        skills: translate::skills(&offered.skills_with(found)),
        ..api::Catalog::default()
    })
}

/// Whether the desktop's composer keeps the command `name` for something of
/// its own, so that a new chat there doesn't offer `provider`'s.
fn desktops_own(provider: Provider, name: &str) -> bool {
    ["resume", "btw"]
        .iter()
        .any(|own| name.eq_ignore_ascii_case(own))
        || (name.eq_ignore_ascii_case(compose::PERMISSIONS_COMMAND)
            && !permission_mode::draft_modes(provider).is_empty())
}

/// Makes a worktree of `project` on the new `branch`, as a device window
/// does, in the project's managed worktree folder, or finds the one the
/// project already has on it, so that a retry after a lost reply answers
/// with the same worktree.
fn create_worktree(
    control: &mut ControlClient,
    project: &ModelProject,
    branch: &str,
) -> Result<String, api::Error> {
    if !has_repository(project) {
        return Err(bad_request(
            "This project isn't a Git repository, so it can't have worktrees.",
        ));
    }
    let root = main_checkout(project)
        .ok_or_else(|| bad_request("This project has no main checkout to make a worktree from."))?;
    let on_branch = |project: &ModelProject| {
        worktrees(project).into_iter().find_map(|(name, checkout)| {
            (workspace_model::checkout_branch(&project.repository, &checkout).as_deref()
                == Some(branch)
                && files_written(&checkout))
            .then_some(name)
        })
    };
    if on_branch(project).is_some() {
        // The request that made it may still be running its hook or copying
        // the project's setup files. The daemon lists the worktrees once that
        // is over.
        control
            .device_operation(device_service::Operation::Git {
                root: root.clone(),
                operation: device_service::GitOperation::Worktrees,
            })
            .map_err(|error| unsure(error, "The worktree may not be ready yet"))?;
        if let Some(name) = on_branch(project) {
            return Ok(name);
        }
    }
    let folder = branch_folder(branch)?;
    let created = control.device_operation(device_service::Operation::Git {
        root,
        operation: device_service::GitOperation::CreateWorktree {
            name: folder,
            branch: branch.to_owned(),
        },
    });
    match (created, on_branch(project)) {
        // A repeat that Git refused because the first, whose answer was
        // lost, made it meanwhile.
        (_, Some(name)) => Ok(name),
        // A linked worktree on a branch is named by its branch.
        (Ok(_), None) => Ok(branch.to_owned()),
        (Err(error), None) => Err(unsure(
            error,
            "The computer may or may not have made the worktree",
        )),
    }
}

/// Adds the channel `id` to `project`, as `cagents channel spawn` does,
/// working in the worktree the phone names, or the main checkout. The ID is
/// the phone's, so a retry names the same channel, which the daemon then
/// keeps as it is.
fn create_channel(
    control: &mut ControlClient,
    model: &WorkspaceModel,
    project: &ModelProject,
    id: ChannelId,
    title: String,
    worktree_name: Option<&str>,
) -> Result<ChannelId, api::Error> {
    if let Some(existing) = model.channel(id) {
        // A repeat of a create that went through, even if its worktree has
        // since been removed.
        let same_checkout = match (&existing.checkout, worktree_name) {
            (None, None) => true,
            (Some(checkout), Some(name)) => {
                translate::worktree_name(&project.repository, checkout) == name
            }
            _ => false,
        };
        return if existing.repository == project.repository && !existing.internal && same_checkout {
            Ok(id)
        } else {
            Err(not_allowed("That channel ID is already in use."))
        };
    }
    let checkout = worktree_name
        .map(|name| worktree(project, name))
        .transpose()?;
    let edited = control
        .edit_workspace_model(ModelEdit::CreateChannel {
            id,
            repository: project.repository.clone(),
            title,
            // As the desktop's New channel: a channel given a name keeps it,
            // and the daemon gives it an empty view so it stays while empty;
            // one without waits for its first conversation to name it.
            title_source: ChannelTitleSource::Manual,
            checkout,
        })
        .map_err(|error| unsure(error, "The computer may or may not have added the channel"))?;
    match edited.channel(id) {
        Some(_) => Ok(id),
        // The daemon keeps a deleted channel's ID from being used again.
        None => Err(not_found("That channel was deleted.")),
    }
}

/// The open project the listed channel `id` belongs to, and the directory
/// an agent there works in: the channel's worktree, or the project's main
/// checkout.
fn channel_home(
    model: &WorkspaceModel,
    id: ChannelId,
) -> Result<(&ModelProject, PathBuf), api::Error> {
    let channel = model
        .channel(id)
        // An automation's own channel isn't listed to the phone.
        .filter(|channel| !channel.internal)
        .ok_or_else(|| not_found("That channel no longer exists."))?;
    let project = model
        .projects
        .iter()
        .find(|project| {
            project.repository == channel.repository
                && !model.closed_projects.contains(&project.repository)
        })
        .ok_or_else(|| not_found("That channel's project isn't open on this computer."))?;
    let directory = match &channel.checkout {
        None => None,
        Some(checkout) => {
            match workspace_model::canonical_checkout(&project.repository, checkout) {
                Ok(checkout) => checkout,
                Err(_) => {
                    return Err(not_found(
                        "That channel's worktree is no longer on this computer.",
                    ));
                }
            }
        }
    };
    let directory = directory
        .or_else(|| main_checkout(project))
        .ok_or_else(|| not_found("That channel's project has no main checkout to work in."))?;
    Ok((project, directory))
}

/// What the phone chose for a new agent, each absent to leave it to the
/// provider.
#[derive(Debug)]
pub struct Choices {
    pub permission_mode: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    /// By its ID.
    pub account: Option<String>,
}

/// The agent the phone asks for, as `cagents agent spawn` asks for one,
/// started by the person, placed in `channel` and working in `directory`,
/// with what the phone chose, on the account it named or else the one the
/// desktop would choose.
#[allow(clippy::too_many_arguments)]
fn submission(
    settings: &AppSettings,
    accounts: &Accounts,
    project: &ModelProject,
    directory: PathBuf,
    channel: ChannelId,
    surface: cagents::agent_execution::Surface,
    provider: &str,
    choices: Choices,
    prompt: String,
    idempotency_key: String,
) -> Result<Submit, api::Error> {
    let provider = offered_provider(settings, accounts, provider)?;
    let runs_as = accounts.chosen(&project.repository, provider, choices.account.as_deref())?;
    let modes = permission_modes(provider, &directory, &runs_as);
    let permission_mode = match choices.permission_mode {
        // A phone that showed the default names it, so this one showed the
        // provider's own. The daemon would start in the default all the same,
        // or refuse where nothing stands in for it.
        None => match set_default_mode(settings, provider, &modes) {
            Some(mode) => {
                return Err(not_allowed(&format!(
                    "New chats on this computer now start {} in {}, which wasn't shown here. \
                     Choose its permissions to start.",
                    provider.label(),
                    permission_mode::label(provider, &mode)
                )));
            }
            None => None,
        },
        // The phone names a mode as the desktop's draft does; the launch
        // spec takes the provider's own spelling of it.
        Some(mode) if modes.contains(&mode) => {
            Some(permission_mode::spec_mode(provider, &mode).to_owned())
        }
        Some(mode) if permission_mode::draft_modes(provider).contains(&mode) => {
            return Err(not_allowed(&format!(
                "Policy on this computer doesn't allow {} to start in {}.",
                provider.label(),
                permission_mode::label(provider, &mode)
            )));
        }
        Some(_) => {
            return Err(bad_request(&format!(
                "{} has no such permissions.",
                provider.label()
            )));
        }
    };
    let catalog = accounts.catalog(provider, &runs_as);
    let catalog = catalog.as_deref();
    // A model the provider lists, or, while the computer doesn't know its
    // list, the one the desktop would start on: as its picker offers.
    if let Some(model) = &choices.model
        && !catalog
            .filter(|catalog| !catalog.models.is_empty())
            .map_or_else(
                || remembered_model(settings, catalog, provider).0.as_ref() == Some(model),
                |catalog| catalog.models.iter().any(|listed| &listed.id == model),
            )
    {
        return Err(bad_request(&format!(
            "{} doesn't offer that model any more; choose another.",
            provider.label()
        )));
    }
    // An effort the model lists, or, with no list or model to check it
    // against, the one the desktop would start on. A start that names no
    // model runs the settings' one, or else the provider's default.
    if let Some(effort) = &choices.reasoning {
        let checked = catalog.and_then(|catalog| {
            let configured = runs_as.configured_model(provider, &directory);
            choices
                .model
                .as_deref()
                .or_else(|| {
                    draft_model::listed(&catalog.models, configured.as_deref()?)
                        .map(|model| model.id.as_str())
                })
                .or(catalog.default_model.as_deref())
                // Claude lists its default as a model of its own.
                .or_else(|| {
                    let lists = catalog.models.iter().any(|model| model.id == "default");
                    lists.then_some("default")
                })
                .map(|model| catalog.takes_reasoning(provider, model, effort))
        });
        let taken = checked.unwrap_or_else(|| {
            remembered_model(settings, catalog, provider).1.as_ref() == Some(effort)
        });
        if !taken {
            return Err(bad_request(&format!(
                "That model of {} doesn't take that reasoning effort.",
                provider.label()
            )));
        }
    }
    let submit = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider,
            account: runs_as.account(),
            target: Target {
                repository: project.repository.clone(),
                directory,
                placement: Some(Placement::Channel(channel)),
            },
            surface,
            model: choices.model,
            permission_mode,
            reasoning_effort: choices.reasoning,
        }),
        prompt,
        idempotency_key,
    };
    submit
        .validate_client()
        .map_err(|message| bad_request(&message))?;
    Ok(submit)
}

/// What the phone's `key` started already, when its answer was lost.
pub(super) fn earlier(
    control: &mut ControlClient,
    key: &str,
) -> Result<Option<Submitted>, api::Error> {
    match control
        .agent(Authority::default(), Operation::Submitted(key.to_owned()))
        .map_err(not_done)?
    {
        Reply::Submitted(earlier) => Ok(earlier.map(|earlier| *earlier)),
        _ => Err(error(
            api::ErrorCode::Unavailable,
            "Couldn't find out whether the agent was started already.",
        )),
    }
}

/// Whether the start `earlier` is the one the phone asks for now. What the
/// phone left to the computer may be chosen otherwise by now.
fn asked_for(
    earlier: &Submit,
    channel: ChannelId,
    surface: cagents::agent_execution::Surface,
    provider: &str,
    choices: &Choices,
    prompt: &str,
) -> bool {
    let Destination::New(spec) = &earlier.destination else {
        return false;
    };
    let permission_mode = choices
        .permission_mode
        .as_deref()
        .map(|mode| permission_mode::spec_mode(spec.provider, mode));
    earlier.prompt == prompt
        && spec.target.placement == Some(Placement::Channel(channel))
        && spec.surface == surface
        && translate::provider_id(spec.provider) == provider
        && spec.permission_mode.as_deref() == permission_mode
        && spec.model == choices.model
        && spec.reasoning_effort == choices.reasoning
        && (choices.account.is_none()
            || spec.account.as_ref().map(AccountId::as_str) == choices.account.as_deref())
}

/// How the daemon refuses a start whose idempotency key an earlier, other
/// start used.
const DIFFERENT_START: &str = "idempotency key already identifies a different agent request";

/// Has the daemon accept a start, which it carries out after it answers.
pub(super) fn accept(control: &mut ControlClient, submit: Submit) -> Result<Accepted, api::Error> {
    match control.agent(Authority::default(), Operation::Submit(submit)) {
        Ok(Reply::Accepted(accepted)) => Ok(accepted),
        // The daemon read the start, so it may have started the agent.
        Ok(_) => Err(error(
            api::ErrorCode::OutcomeUnknown,
            "The computer's cagents background service answered the start with something else, so it may or \
             may not have started the agent. Look for it before starting another.",
        )),
        Err(error) => Err(not_accepted(error)),
    }
}

fn not_accepted(error: ControlError) -> api::Error {
    match error {
        // The key names an earlier start that asked for something else,
        // which may have started its agent: a retry after the phone changed
        // the start, which it must not.
        ControlError::Remote { message, .. } if message.contains(DIFFERENT_START) => {
            different_start()
        }
        // Starting again with the same key answers with the agent it
        // started, if it did.
        error => unsure(error, "The computer may or may not have started the agent"),
    }
}

pub(super) fn different_start() -> api::Error {
    error(
        api::ErrorCode::OutcomeUnknown,
        "An earlier start with this idempotency key asked for something else, and may have \
         started its agent. Look for it before starting another with a new key.",
    )
}

/// Why a change the daemon was asked for failed: [`not_done`] when it
/// refused it or never read it, and otherwise unknown, since the daemon
/// read it and its answer was lost. `what` says what may have happened.
pub(super) fn unsure(error: ControlError, what: &str) -> api::Error {
    match error {
        error @ (ControlError::NotSent(_) | ControlError::Remote { .. }) => not_done(error),
        lost => self::error(
            api::ErrorCode::OutcomeUnknown,
            &format!("{what} ({lost}). Try again to find out."),
        ),
    }
}

/// Why a request the daemon refused, or never read, wasn't done.
pub(super) fn not_done(error: ControlError) -> api::Error {
    match error {
        ControlError::Remote {
            code,
            message,
            retryable,
        } => super::conversation::refused(&cagents::terminal::ipc::ProtocolError {
            code,
            message,
            retryable,
        }),
        error => self::error(
            api::ErrorCode::Unavailable,
            &format!("Couldn't reach the computer's cagents background service: {error}"),
        ),
    }
}

#[cfg(test)]
#[path = "work_tests.rs"]
mod tests;
