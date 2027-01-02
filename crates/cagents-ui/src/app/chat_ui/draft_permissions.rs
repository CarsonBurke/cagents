//! Draft session initialization, account binding, and draft permission resolution.

use super::*;

/// A new conversation for `provider` on `account`.
///
/// An account is chosen by pointing the provider's CLI at its home
/// through the recipe's environment, which the daemon lays over its own and
/// which travels with the conversation: resuming or recovering it later
/// starts the CLI on the same home, never on whatever the default has become
/// since. Even the system home is recorded explicitly, because the daemon
/// may have inherited a different environment from the interface.
///
/// Where nobody chose `account`, for this conversation or for its project, it
/// is `movable`: it may go on under another one while that account is out,
/// until its composer's picker says otherwise.
pub(super) fn fresh_chat_session(
    provider: Provider,
    id: TerminalId,
    working_directory: PathBuf,
    account: &Account,
    movable: bool,
) -> Result<chat::Session, String> {
    let mut session = chat::fresh_draft_session(provider, id, working_directory, account)?;
    if movable {
        account::routing::Hold::Preferred.record(&mut session.launch.recipe);
    }
    Ok(session)
}

/// Replace the home and its credential policy while keeping the launch options.
pub(super) fn bind_chat_account(
    recipe: &mut LaunchRecipe,
    account: &Account,
) -> Result<(), String> {
    if crate::device::is_remote()
        && matches!(account.home, account::AccountHome::System)
        && let Some(variable) = account::home_variable(account.provider)
    {
        // The owning device resolves its system home when it hasn't reported it.
        account.bind_credentials(recipe);
        recipe.environment.remove(variable);
        recipe.unset_environment.remove(variable);
        return Ok(());
    }
    account.bind_launch(recipe)
}

/// What a draft for `provider` shows before anything runs: the models the
/// provider listed last, the one chosen among them, and the controls every
/// conversation of that provider offers.
pub(super) fn draft_snapshot(
    provider: Provider,
    models: Vec<chat::Model>,
    selected_model: Option<String>,
    reasoning: Option<String>,
) -> Snapshot {
    Snapshot {
        capabilities: chat::Capabilities {
            // Codex reports model image support only after its conversation
            // starts. Let a draft stage an image; the first send checks the
            // provider's actual capability and restores the draft on refusal.
            attachments: true,
            model_selection: true,
            reasoning_selection: true,
            permission_modes: draft_permission_modes(provider),
            skill_reach: match provider {
                // As each provider's native chat reports once it starts.
                Provider::Codex | Provider::Antigravity => chat::SkillReach::Anywhere,
                Provider::Claude | Provider::Muse | Provider::OpenCode | Provider::Vibe => {
                    chat::SkillReach::Leading
                }
                Provider::Omp => chat::SkillReach::First,
            },
            ..chat::Capabilities::default()
        },
        models,
        selected_model,
        reasoning,
        ..Snapshot::default()
    }
}

/// A catalog can arrive after the draft opened. Keep a remembered choice
/// while availability is unknown, and use the provider default if a list
/// arrives without that model. The phone's start offers the same.
pub(super) fn supported_draft_preference<'a>(
    provider: Provider,
    catalog: Option<&CatalogObservation>,
    model: &'a str,
    reasoning: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    crate::account::observations::supported_preference(provider, catalog, model, reasoning)
}

/// The permission modes a draft for `provider` offers before its
/// conversation lists its own, as the phone's start offers them.
pub(super) fn draft_permission_modes(provider: Provider) -> Vec<String> {
    chat::permission_mode::draft_modes(provider)
}

/// A remembered preference belongs to the draft until the reader chooses a
/// mode or the first Send checkpoints its launch. The recipe carries it
/// across saved drafts and shared windows, without exporting it on launch.
pub(super) const REMEMBERED_DRAFT_PERMISSION: &str = "CAGENTS_REMEMBERED_DRAFT_PERMISSION";

/// Sets the new draft `session` to start in `mode`, what new chats of its
/// provider start in, so the composer shows what will run. A mode its
/// provider doesn't offer gives way to the nearest stricter one it does.
/// With none, the draft keeps `mode` unresolved and can't be sent until the
/// person chooses.
///
/// For Claude and Codex, managed-policy and provider-config checks run off the
/// UI thread via [`Cagents::read_draft_permission`] and
/// [`Cagents::check_local_draft_start`] rather than blocking draft creation.
pub(super) fn start_in_permission_mode(session: &mut chat::Session, mode: Option<&str>) {
    let provider = session.launch.provider;
    let offered = draft_permission_modes(provider);
    let Some(mode) = mode.filter(|_| !offered.is_empty()) else {
        return;
    };
    let starts_in = if offered.iter().any(|offered| offered == mode) {
        Some(mode)
    } else {
        crate::agent_execution::permission::nearest_stricter(provider, mode, &offered)
    };
    if let Some(mode) = starts_in
        && !matches!(provider, Provider::Claude | Provider::Codex)
    {
        let mut recipe = session.launch.recipe.clone();
        set_draft_permission_mode(&mut recipe, provider, mode);
        if matches!(
            recipe_permission_mode(&recipe, provider),
            PermissionPreview::Known(Some(read)) if read == mode
        ) {
            session.launch.recipe = recipe;
            return;
        }
    }
    session.launch.recipe.environment.insert(
        REMEMBERED_DRAFT_PERMISSION.into(),
        starts_in.unwrap_or(mode).into(),
    );
    clear_draft_permission_override(&mut session.launch.recipe, provider);
}

/// Whether the mode `remembered` for a draft of `provider` is one it doesn't
/// offer, and nothing it does is known to be as strict, so the person has to
/// choose (see [`start_in_permission_mode`]).
pub(super) fn must_choose_draft_permission(provider: Provider, remembered: &str) -> bool {
    !draft_permission_modes(provider)
        .iter()
        .any(|offered| offered == remembered)
}

pub(super) fn clear_draft_permission_override(recipe: &mut LaunchRecipe, provider: Provider) {
    match provider {
        Provider::Claude => chat::clear_claude_permission_mode(recipe),
        Provider::Codex => crate::agent::codex::clear_permission_mode(&mut recipe.arguments),
        Provider::Antigravity
        | Provider::Muse
        | Provider::Omp
        | Provider::OpenCode
        | Provider::Vibe => {}
    }
}

impl Runtime {
    /// Whether this draft can't start until the person chooses its
    /// permissions: nothing it may start in is as strict as the mode new
    /// chats were to start in. One still being checked isn't there yet.
    pub(super) fn must_choose_permission_mode(&self) -> bool {
        let provider = self.session.launch.provider;
        let preview = &self.draft_permission;
        self.is_draft()
            && self.chosen_permission_mode().is_none()
            && self
                .session
                .launch
                .recipe
                .environment
                .get(REMEMBERED_DRAFT_PERMISSION)
                .is_some_and(|mode| {
                    must_choose_draft_permission(provider, mode)
                        || preview.pending.is_none()
                            && preview.device_allows_preference == Some(false)
                })
    }

    /// Whether this chat runs, or will start, in permissions of the
    /// provider's own that no mode names. For Codex only once its settings
    /// were read, or it reported, and neither told one: until then an unset
    /// draft may still turn out to be read-only, and a last-used mode that
    /// couldn't be checked isn't replaced by Codex's own. Nor for any chat whose
    /// settings nothing has told.
    pub(super) fn keeps_own_permissions(&self) -> bool {
        let launch = &self.session.launch;
        if self.chosen_permission_mode().is_some() || self.settings_unheard() {
            return false;
        }
        launch.provider != Provider::Codex
            || if self.is_draft() {
                let preview = &self.draft_permission;
                preview.matches(launch.provider, &launch.recipe)
                    && preview.pending.is_none()
                    && preview.checking_start.is_none()
                    && !self.inherits_remembered_draft_permission()
            } else {
                self.snapshot.ready
            }
    }
}

#[cfg(test)]
std::thread_local! {
    pub(super) static UI_DRAFT_PERMISSION_CONFIG_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn record_draft_permission_config_read() {
    UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.set(reads.get() + 1));
}

pub(super) fn resolve_local_draft_permission(
    recipe: &LaunchRecipe,
    provider: Provider,
    requested: &str,
) -> LocalDraftPermissionResolution {
    #[cfg(test)]
    record_draft_permission_config_read();
    #[cfg(debug_assertions)]
    let started = Instant::now();
    let mut clean = recipe.clone();
    clear_draft_permission_override(&mut clean, provider);
    let mode = chat::draft_permission::chosen_or_stricter(&clean, provider, requested);
    let resolution = LocalDraftPermissionResolution {
        apply_remembered: mode.is_some(),
        mode,
    };
    #[cfg(debug_assertions)]
    {
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_millis(5) {
            tracing::debug!(
                ?provider,
                elapsed_ms = elapsed.as_millis(),
                "draft permission policy resolution finished"
            );
        }
    }
    resolution
}

pub(super) fn draft_permission_preserves_authority(
    provider: Provider,
    preview: Option<&str>,
    effective: Option<&str>,
) -> bool {
    effective.is_some()
        && (effective == preview
            || matches!(
                (provider, preview),
                (Provider::Claude, Some("bypassPermissions")) | (Provider::Codex, Some("yolo"))
            ))
}

/// Whether an account whose own configuration starts a Codex draft in
/// `configured` can start it in `shown`. A start can name a read-only sandbox,
/// and leaves the approval policy as it is.
pub(super) fn codex_keeps_shown_mode(shown: &str, configured: Option<&str>) -> bool {
    use crate::agent_execution::permission::codex_launch;
    use chat::permission_mode::{codex_reads_only, spec_mode};
    let approval = |mode| codex_launch(spec_mode(Provider::Codex, mode)).0;
    draft_permission_preserves_authority(Provider::Codex, Some(shown), configured)
        || codex_reads_only(shown)
            && configured.is_some_and(|mode| approval(mode) == approval(shown))
}

/// The mode a Claude or Codex draft launched as `launch` starts in, by the
/// configuration of the machine that runs it. `None` where a device can't say.
/// To `refresh` is to ask a device even while the same is being asked. It
/// blocks.
pub(super) fn launch_permission_mode(launch: chat::Launch, refresh: bool) -> Option<String> {
    if !crate::device::is_remote() {
        return draft_permission_mode(&launch.recipe, launch.provider);
    }
    cagents_conversation_history::remote::draft_permission(launch, refresh).unwrap_or_else(
        |error| {
            tracing::warn!(%error, "the device's draft permissions could not be read");
            None
        },
    )
}

/// The mode an agent of `provider` that nobody sees start has in `directory` on
/// `account`, by the files of the computer that runs it: what policy leaves of
/// the mode `chosen` for new chats, or where there is none, what the agent's own
/// settings say. Nothing where that can't be told, or policy leaves nothing as
/// strict as `chosen`.
pub(in crate::app) fn read_start_mode(
    provider: Provider,
    account: &Account,
    directory: &Path,
    chosen: Option<String>,
) -> cosmic::iced::Task<Option<String>> {
    // A bot that has no folder yet is under no project's settings.
    let directory = if directory.as_os_str().is_empty() {
        Path::new("/")
    } else {
        directory
    };
    let session = fresh_chat_session(
        provider,
        TerminalId::new(),
        directory.to_path_buf(),
        account,
        false,
    );
    let launch = match session {
        Ok(session) => session.launch,
        Err(error) => {
            tracing::warn!(%error, "a bot's permissions could not be read");
            return cosmic::iced::Task::done(None);
        }
    };
    let account = account.id();
    cosmic::iced::Task::future(async move {
        tokio::task::spawn_blocking(move || start_mode(launch, &account, chosen))
            .await
            .unwrap_or_default()
    })
}

/// See [`read_start_mode`]. It blocks.
fn start_mode(launch: chat::Launch, account: &AccountId, chosen: Option<String>) -> Option<String> {
    let provider = launch.provider;
    let device = crate::device::is_remote();
    let Some(chosen) = chosen else {
        return own_start_mode(launch, account, device);
    };
    if device {
        use cagents_conversation_history::remote::remembered_draft_permission;
        return remembered_draft_permission(launch, chosen, true)
            .inspect_err(|error| tracing::warn!(%error, "a device's policy could not be read"))
            .ok()?
            .mode;
    }
    resolve_local_draft_permission(&launch.recipe, provider, &chosen).mode
}

/// What the agent's own settings start it in, where that can be told.
fn own_start_mode(launch: chat::Launch, account: &AccountId, device: bool) -> Option<String> {
    let provider = launch.provider;
    if device && provider == Provider::Antigravity {
        use crate::device_service::{Operation, request};
        let reply = request(Operation::AccountsRead).ok()?;
        return Some(device_antigravity_draft_mode(account, reply).into());
    }
    // A chat's preview takes Claude Code to ask where something else chooses,
    // and is corrected once the chat has started. Nothing corrects this.
    if provider == Provider::Claude
        && !device
        && chat::claude_mode_is_chosen_elsewhere(&launch.recipe)
    {
        return None;
    }
    launch_permission_mode(launch, true)
        // A device doesn't say which of the two it was.
        .filter(|mode| !(device && provider == Provider::Claude && mode == "manual"))
}

/// The recipe last considered for a preview, including a resolved absence.
#[derive(Default)]
pub(super) struct DraftPermissionPreview {
    pub(super) recipe: Option<(Provider, LaunchRecipe)>,
    pub(super) pending: Option<u64>,
    /// Whether the pending read is a refresh. Any other may be sharing the
    /// answer to one that began before the draft asked.
    pub(super) refreshing: bool,
    pub(super) mode: Option<String>,
    /// Whether the device checked the inherited choice and will accept it.
    pub(super) device_allows_preference: Option<bool>,
    pub(super) checking_start: Option<uuid::Uuid>,
}

#[derive(Clone, Debug)]
pub enum DraftPermissionReading {
    Preview(Option<String>),
    Device(cagents_conversation_history::wire::DraftPermissionResolution),
}

impl From<Option<String>> for DraftPermissionReading {
    fn from(mode: Option<String>) -> Self {
        Self::Preview(mode)
    }
}

impl DraftPermissionPreview {
    /// Supersede an older read before changing the mode displayed by the draft.
    pub(super) fn select(
        &mut self,
        provider: Provider,
        recipe: &LaunchRecipe,
        mode: Option<String>,
    ) {
        self.recipe = Some((provider, recipe.clone()));
        self.pending = None;
        self.mode = mode;
        self.device_allows_preference = None;
        self.checking_start = None;
    }

    pub(super) fn matches(&self, provider: Provider, recipe: &LaunchRecipe) -> bool {
        self.recipe
            .as_ref()
            .is_some_and(|(old_provider, old_recipe)| {
                *old_provider == provider && old_recipe == recipe
            })
    }
}

/// Where this window's conversations run, as a sentence names it: its
/// device, or this computer.
pub(super) fn conversation_place() -> String {
    crate::device::selected()
        .map_or_else(|| "this computer".to_owned(), |device| device.name.clone())
}

pub(super) fn unresolved_draft_permission(provider: Provider) -> Option<String> {
    (provider == Provider::Antigravity).then(|| ANTIGRAVITY_ASK.into())
}

pub(super) fn draft_permission_mode(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        // What Antigravity's own settings start a conversation in; anything
        // they leave unsaid or unreadable asks.
        PermissionPreview::ReadConfig if provider == Provider::Antigravity => {
            #[cfg(test)]
            record_draft_permission_config_read();
            Some(
                if !crate::device::is_remote() && chat::antigravity_configured_bypass(recipe) {
                    chat::ANTIGRAVITY_BYPASS.into()
                } else {
                    ANTIGRAVITY_ASK.into()
                },
            )
        }
        PermissionPreview::ReadConfig => {
            #[cfg(test)]
            record_draft_permission_config_read();
            cagents_project_trust::draft_permission::configured(recipe, provider)
        }
    }
}

pub(super) fn device_antigravity_draft_mode(
    account: &AccountId,
    reply: crate::device_service::Reply,
) -> &'static str {
    use crate::device_service::{AccountSnapshot, Reply};
    if let Reply::Accounts(value) = reply
        && serde_json::from_value::<AccountSnapshot>(value)
            .is_ok_and(|snapshot| snapshot.antigravity_bypass_accounts.contains(account))
    {
        return chat::ANTIGRAVITY_BYPASS;
    }
    ANTIGRAVITY_ASK
}

pub(super) fn set_draft_permission_mode(recipe: &mut LaunchRecipe, provider: Provider, mode: &str) {
    if provider == Provider::Claude {
        chat::apply_claude_permission_mode(recipe, mode);
        return;
    }
    if chat::apply_native_permission_mode(recipe, provider, mode) {
        return;
    }
    if provider != Provider::Codex || !matches!(mode, "yolo" | "readOnly" | "workspaceWrite") {
        return;
    }
    match mode {
        "readOnly" => set_codex_policy(recipe, "on-request", "read-only"),
        "workspaceWrite" => set_codex_policy(recipe, "on-request", "workspace-write"),
        _ => {
            crate::agent::codex::clear_permission_mode(&mut recipe.arguments);
            // Never by its other name, which no version resumes a thread with.
            recipe
                .arguments
                .push(crate::agent::codex::BYPASS_SWITCH.into());
        }
    }
}

fn set_codex_policy(recipe: &mut LaunchRecipe, approval: &str, sandbox: &str) {
    crate::agent::codex::clear_permission_mode(&mut recipe.arguments);
    recipe.arguments.extend([
        "--ask-for-approval".into(),
        approval.into(),
        "--sandbox".into(),
        sandbox.into(),
    ]);
}

/// Names the read-only sandbox of `shown`, the mode a Codex draft shows, in a
/// launch that leaves it to Codex's configuration, which may allow more by the
/// time Codex reads it. The approval policy stays unnamed, as nobody chose one
/// and the configuration's or the project's may be stricter by then. Returns
/// the arguments the launch had, or `None` where it stays as it was.
pub(super) fn name_shown_read_only(
    recipe: &mut LaunchRecipe,
    provider: Provider,
    shown: Option<&str>,
) -> Option<Vec<String>> {
    use chat::draft_permission::{CodexRecipePolicy, codex_recipe_policy};
    shown.filter(|mode| chat::permission_mode::codex_reads_only(mode))?;
    if provider != Provider::Codex
        || !matches!(
            codex_recipe_policy(recipe),
            CodexRecipePolicy::Config { sandbox: None, .. }
        )
    {
        return None;
    }
    let unnamed = recipe.arguments.clone();
    recipe
        .arguments
        .extend(["--sandbox".into(), "read-only".into()]);
    Some(unnamed)
}

/// What a draft says when it was sent with no permission mode as strict as
/// the one new chats start in.
pub(super) const CHOOSE_PERMISSION_MODE: &str = "Choose this chat's permissions to start it. The ones new chats start with aren't available here, and nothing available is known to be as strict.";

/// The words a chat refuses to go back to its terminal with while its
/// provider has yet to confirm a permission mode chosen in it.
pub(super) const PERMISSION_BLOCKER: &str =
    "Wait for the permission change to finish, then switch again.";
/// The same where the change waits for the turn that runs.
pub(super) const PERMISSION_TURN_BLOCKER: &str =
    "Wait for this turn to end, so the new permissions apply, then switch again.";
pub(super) const PERMISSION_SUBAGENT_BLOCKER: &str =
    "Wait for the subagent to finish, then switch again.";
pub(super) const PERMISSION_GRANT_BLOCKER: &str =
    "Wait for the work with extra access to finish, then switch again.";
pub(super) const PERMISSION_BOTH_BLOCKER: &str =
    "Wait for this turn and the subagent to finish, then switch again.";

/// The words a chat whose first message is still waiting to be sent refuses
/// to be left with.
pub(super) const QUEUED_BLOCKER: &str = "Wait until the first message is sent.";

/// How long a queued first message waits, once its provider is ready, for
/// the conversation to list the model it was meant to be sent to, before
/// going to the provider's default instead.
pub(super) const MODEL_PATIENCE: Duration = Duration::from_secs(10);
