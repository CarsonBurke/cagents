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

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use cagents_mobile_api as api;

use cagents::{
    agent::Provider,
    agent_execution::{
        Authority, Destination, Operation, Placement, Reply, Spec, Submit, Target,
        valid_reasoning_effort,
    },
    chat::{managed_permission::forbids_mode, permission_mode},
    control::{ControlClient, ControlError},
    device_service,
    model::{ChannelId, ChannelTitleSource, LaunchRecipe, ProjectKind},
    settings::AppSettings,
    workspace_model::{self, ModelEdit, ModelProject, WorkspaceModel},
};

use super::translate;

/// The longest channel title the phone may give, in characters.
pub const MAX_TITLE_CHARS: usize = 200;
/// The longest branch name the phone may give, in bytes. Its folder name,
/// which the desktop derives from it, is held to 80 characters besides.
pub const MAX_BRANCH_BYTES: usize = 200;

/// Reads the person's settings for what a new conversation starts with.
pub type LoadSettings = Arc<dyn Fn() -> AppSettings + Send + Sync>;

/// This computer's settings, or the defaults when they can't be read, as a
/// window that couldn't read them would start with.
pub fn installation_settings() -> LoadSettings {
    Arc::new(|| {
        cagents::instance::settings_path()
            .and_then(|path| cagents::settings::load(path).ok())
            .unwrap_or_default()
    })
}

/// A start-work request whose parameters have been checked on their own.
#[derive(Debug)]
pub enum Request {
    Options {
        project: String,
        worktree: Option<String>,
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
        permission_mode: Option<String>,
        prompt: String,
        idempotency_key: String,
    },
}

impl Request {
    /// The request `call` makes, or why its parameters don't fit; `None` for
    /// a call that isn't one of these.
    pub fn of(call: api::Call) -> Option<Result<Self, api::Error>> {
        Some(match call {
            api::Call::WorkOptions { project, worktree } => Ok(Self::Options { project, worktree }),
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
                prompt,
                idempotency_key,
            } => (|| {
                if uuid::Uuid::parse_str(&idempotency_key).is_err() {
                    return Err(bad_request(
                        "Start the agent with a UUID as its idempotency key.",
                    ));
                }
                if prompt.trim().is_empty() {
                    return Err(bad_request("Write the agent's first message."));
                }
                Ok(Self::StartSession {
                    channel: channel_id(&channel)?,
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
                    permission_mode,
                    prompt,
                    idempotency_key,
                })
            })(),
            _ => return None,
        })
    }

    /// Carries the request out over `control`, as the person, and says what
    /// the phone is told: the fields of its `ok`, or why not.
    pub fn run(
        self,
        control: &mut ControlClient,
        settings: &AppSettings,
    ) -> Result<Done, api::Error> {
        match self {
            Self::Options { project, worktree } => {
                let model = read_model(control)?;
                let project = open_project(&model, &project)?;
                let main = main_checkout(project);
                let directory = match worktree {
                    Some(name) => Some(self::worktree(project, &name)?),
                    None => main.clone(),
                };
                let installed = installed(control);
                Ok(Done::Options(options(
                    project,
                    main.is_some(),
                    directory.as_deref(),
                    settings,
                    &installed,
                )))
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
                permission_mode,
                prompt,
                idempotency_key,
            } => {
                let model = read_model(control)?;
                let (project, directory) = channel_home(&model, channel)?;
                let installed = installed(control);
                let submit = submission(
                    settings,
                    &installed,
                    project,
                    directory,
                    channel,
                    surface,
                    &provider,
                    permission_mode,
                    prompt,
                    idempotency_key,
                )?;
                start(control, submit)
            }
        }
    }
}

/// What a request did, for its `ok`.
#[derive(Debug, PartialEq)]
pub enum Done {
    Options(api::StartOptions),
    Worktree(String),
    Channel(ChannelId),
    Started {
        agent: String,
        session: Option<String>,
    },
}

impl Done {
    pub fn reply(self, id: u64) -> api::ServerLine {
        let mut start = None;
        let mut worktree = None;
        let mut channel = None;
        let mut agent = None;
        let mut session = None;
        match self {
            Self::Options(options) => start = Some(Box::new(options)),
            Self::Worktree(name) => worktree = Some(name),
            Self::Channel(id) => channel = Some(id.to_string()),
            Self::Started {
                agent: started,
                session: began,
            } => {
                agent = Some(started);
                session = began;
            }
        }
        api::ServerLine::Ok {
            id,
            page: None,
            commands: None,
            session,
            start,
            worktree,
            channel,
            agent,
        }
    }
}

fn bad_request(message: &str) -> api::Error {
    error(api::ErrorCode::BadRequest, message)
}

fn not_found(message: &str) -> api::Error {
    error(api::ErrorCode::NotFound, message)
}

fn not_allowed(message: &str) -> api::Error {
    error(api::ErrorCode::NotAllowed, message)
}

fn error(code: api::ErrorCode, message: &str) -> api::Error {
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

fn channel_title(title: &str) -> Result<String, api::Error> {
    let title = title.trim();
    if title.chars().count() > MAX_TITLE_CHARS || title.chars().any(char::is_control) {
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
        || branch.chars().any(char::is_control)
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

fn read_model(control: &mut ControlClient) -> Result<WorkspaceModel, api::Error> {
    control.read_workspace_model().map_err(not_done)
}

/// The open project the phone names by `id`, the text the `sessions` event
/// gives it as [`api::Project::id`]. The text is only ever compared with the
/// open projects' own: one the person hasn't opened, or has closed, isn't
/// found, whatever path it spells.
fn open_project<'a>(model: &'a WorkspaceModel, id: &str) -> Result<&'a ModelProject, api::Error> {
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
fn worktrees(project: &ModelProject) -> Vec<(String, PathBuf)> {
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

/// The project's main checkout: a folder itself, or the checkout of a Git
/// repository, as `cagents agent spawn` finds it. `None` when the repository
/// has none it can be found from, such as a bare one, or a separate Git
/// directory without a recorded checkout.
fn main_checkout(project: &ModelProject) -> Option<PathBuf> {
    let repository = &project.repository;
    if project.kind == ProjectKind::Folder {
        return Some(repository.clone());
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

/// Which providers' CLIs the daemon finds, as its Accounts reads them. A
/// provider it doesn't answer for, or every one when it can't say, counts
/// as installed, as a window counts one before Accounts has answered.
fn installed(control: &mut ControlClient) -> BTreeMap<Provider, bool> {
    match control.device_operation(device_service::Operation::AccountsRead) {
        Ok(device_service::Reply::Accounts(snapshot)) => snapshot
            .get("installed")
            .cloned()
            .and_then(|installed| serde_json::from_value(installed).ok())
            .unwrap_or_default(),
        _ => BTreeMap::new(),
    }
}

/// The providers a new agent can start on, in the order the desktop lists
/// them: those with a native chat that the person hasn't turned off and
/// whose CLI isn't known to be missing.
fn offered(settings: &AppSettings, installed: &BTreeMap<Provider, bool>) -> Vec<Provider> {
    cagents::account::Account::REPORTED
        .into_iter()
        .filter(|provider| {
            provider.has_native_chat()
                && settings.uses_provider(*provider)
                && installed.get(provider) != Some(&false)
        })
        .collect()
}

/// The provider a new conversation starts on, as the desktop chooses it
/// when no open conversation names one: Codex, else the first offered.
fn default_provider(offered: &[Provider]) -> Option<Provider> {
    std::iter::once(Provider::Codex)
        .chain(offered.iter().copied())
        .find(|provider| offered.contains(provider))
}

/// The launch the provider's policy is read for: the provider in
/// `directory`, with the person's own configuration.
fn recipe(provider: Provider, directory: &std::path::Path) -> LaunchRecipe {
    LaunchRecipe {
        program: provider.executable().into(),
        arguments: Vec::new(),
        working_directory: directory.to_path_buf(),
        environment: Default::default(),
        unset_environment: Default::default(),
    }
}

/// The permission modes a new conversation of `provider` in `directory` can
/// start in: the desktop draft's, without those policy forbids.
fn permission_modes(provider: Provider, directory: &std::path::Path) -> Vec<String> {
    let recipe = recipe(provider, directory);
    permission_mode::draft_modes(provider)
        .into_iter()
        .filter(|mode| !forbids_mode(&recipe, provider, mode))
        .collect()
}

/// The mode the desktop would start a new conversation of `provider` in:
/// the one last chosen, while it is still among `modes`.
fn default_permission_mode(
    settings: &AppSettings,
    provider: Provider,
    modes: &[String],
) -> Option<String> {
    settings
        .chat_permission_mode(provider)
        .filter(|mode| modes.iter().any(|offered| offered == mode))
        .map(str::to_owned)
}

/// What can start in `project`, with the permission modes allowed in
/// `directory`, where the phone means to start it.
fn options(
    project: &ModelProject,
    has_main_checkout: bool,
    directory: Option<&std::path::Path>,
    settings: &AppSettings,
    installed: &BTreeMap<Provider, bool>,
) -> api::StartOptions {
    let offered = offered(settings, installed);
    let directory =
        directory.unwrap_or_else(|| workspace_model::primary_checkout(&project.repository));
    api::StartOptions {
        providers: offered
            .iter()
            .map(|provider| {
                let modes = permission_modes(*provider, directory);
                api::StartProvider {
                    id: translate::provider_id(*provider).into(),
                    label: provider.label().into(),
                    // Every agent runs as a native conversation, which a
                    // terminal agent also shows in a terminal.
                    surfaces: vec![api::Surface::Chat, api::Surface::Terminal],
                    default_permission_mode: default_permission_mode(settings, *provider, &modes),
                    permission_modes: modes
                        .iter()
                        .map(|mode| api::PermissionMode {
                            id: mode.clone(),
                            label: permission_mode::label(*provider, mode).into(),
                            description: permission_mode::description(*provider, mode).into(),
                        })
                        .collect(),
                }
            })
            .collect(),
        default_provider: default_provider(&offered)
            .map(|provider| translate::provider_id(provider).into()),
        can_create_worktrees: project.kind == ProjectKind::Git && has_main_checkout,
        worktrees: worktrees(project)
            .into_iter()
            .map(|(name, _)| name)
            .collect(),
    }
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
    if project.kind != ProjectKind::Git {
        return Err(bad_request(
            "This project isn't a Git repository, so it can't have worktrees.",
        ));
    }
    let root = main_checkout(project)
        .ok_or_else(|| bad_request("This project has no main checkout to make a worktree from."))?;
    let on_branch = |project: &ModelProject| {
        worktrees(project).into_iter().find_map(|(name, checkout)| {
            (workspace_model::checkout_branch(&project.repository, &checkout).as_deref()
                == Some(branch))
            .then_some(name)
        })
    };
    if let Some(name) = on_branch(project) {
        return Ok(name);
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

/// The agent the phone asks for, as `cagents agent spawn` asks for one,
/// started by the person, placed in `channel` and working in `directory`.
#[allow(clippy::too_many_arguments)]
fn submission(
    settings: &AppSettings,
    installed: &BTreeMap<Provider, bool>,
    project: &ModelProject,
    directory: PathBuf,
    channel: ChannelId,
    surface: cagents::agent_execution::Surface,
    provider: &str,
    permission_mode: Option<String>,
    prompt: String,
    idempotency_key: String,
) -> Result<Submit, api::Error> {
    let provider = offered(settings, installed)
        .into_iter()
        .find(|offered| translate::provider_id(*offered) == provider)
        .ok_or_else(|| bad_request("That provider can't start an agent on this computer."))?;
    let modes = permission_modes(provider, &directory);
    let permission_mode = match permission_mode {
        Some(mode) if modes.contains(&mode) => Some(mode),
        Some(mode) if permission_mode::draft_modes(provider).contains(&mode) => {
            return Err(not_allowed(&format!(
                "Policy on this computer doesn't allow {} to start in {}.",
                provider.label(),
                permission_mode::label(provider, &mode)
            )));
        }
        Some(_) => {
            return Err(bad_request(&format!(
                "{} has no such permission mode.",
                provider.label()
            )));
        }
        None => default_permission_mode(settings, provider, &modes),
    };
    let (model, reasoning_effort) =
        settings
            .chat_model_preference(provider)
            .map_or((None, None), |(model, reasoning)| {
                (
                    Some(model.to_owned()),
                    reasoning
                        .filter(|effort| valid_reasoning_effort(effort))
                        .map(str::to_owned),
                )
            });
    let submit = Submit {
        name: None,
        destination: Destination::New(Spec {
            provider,
            account: None,
            target: Target {
                repository: project.repository.clone(),
                directory,
                placement: Some(Placement::Channel(channel)),
            },
            surface,
            model,
            permission_mode,
            reasoning_effort,
        }),
        prompt,
        idempotency_key,
    };
    submit
        .validate_client()
        .map_err(|message| bad_request(&message))?;
    Ok(submit)
}

fn start(control: &mut ControlClient, submit: Submit) -> Result<Done, api::Error> {
    match control.agent(Authority::default(), Operation::Submit(submit)) {
        Ok(Reply::Accepted(accepted)) => Ok(Done::Started {
            agent: accepted.agent.id.to_string(),
            session: accepted
                .agent
                .session
                .as_ref()
                .map(|session| session.id().to_string()),
        }),
        Ok(_) => Err(error(
            api::ErrorCode::Internal,
            "The computer's cagents daemon answered the start with something else.",
        )),
        // Starting again with the same key answers with the agent it
        // started, if it did.
        Err(error) => Err(unsure(
            error,
            "The computer may or may not have started the agent",
        )),
    }
}

/// Why a change the daemon was asked for failed: [`not_done`] when it
/// refused it or never read it, and otherwise unknown, since the daemon
/// read it and its answer was lost. `what` says what may have happened.
fn unsure(error: ControlError, what: &str) -> api::Error {
    match error {
        error @ (ControlError::NotSent(_) | ControlError::Remote { .. }) => not_done(error),
        lost => self::error(
            api::ErrorCode::OutcomeUnknown,
            &format!("{what} ({lost}). Try again to find out."),
        ),
    }
}

/// Why a request the daemon refused, or never read, wasn't done.
fn not_done(error: ControlError) -> api::Error {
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
            &format!("Couldn't reach the computer's cagents daemon: {error}"),
        ),
    }
}

#[cfg(test)]
#[path = "work_tests.rs"]
mod tests;
