//! The Commands view of the Automations pane: the saved commands, each with
//! how it runs and its recent runs, an editor for them, and the commands
//! agents asked to save, waiting for the user's approval.
//!
//! The list itself is the window's cached copy of the daemon's, pushed in by
//! the application whenever the daemon says it changed. What this view reads
//! for itself, a command's definition and history and a proposal, it asks for
//! through [`Effect::Request`], tagged with a sequence so that a late reply to
//! an earlier choice is ignored.
use crate::{
    account::AccountId,
    agent::Provider,
    automation_ui::{AccountChoice, permission_allows, permission_label},
    commands::{
        Accepts, Accounts, Change, Command, CreatedBy, Definition, Followers, ProposalSummary,
        Request, Response, RoutingDecision, RunError, RunSummary, Session, Summary, Variant,
    },
    design::space,
    launch_form::{
        ModelChoice, ModelSelection, ModelSource, Models, PROVIDERS, permission_choices,
        provider_of,
    },
    model::AgentId,
    ui_controls::Calendar,
};
use cosmic::{
    Element,
    iced::{Alignment, Length, widget::text_editor},
    widget,
};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
};
use uuid::Uuid;

mod shown;
mod unsent;
pub use shown::{Returning, Shown};

/// From this width a row of the list has a column for what its command runs
/// on.
const TARGET_MIN_WIDTH: f32 = 560.0;
/// The columns at the end of a row of the list.
const TARGET_WIDTH: f32 = 112.0;
const LAST_RUN_WIDTH: f32 = 88.0;
/// The narrowest a page's name may become beside its buttons before they move
/// beneath it.
const NAME_MIN_WIDTH: f32 = 160.0;
/// The runs a command's page lists.
const HISTORY: u32 = 10;
/// The longest command name the daemon accepts, in bytes.
const MAX_NAME_BYTES: usize = 160;
/// The most of the pane that what is told above its body takes; the rest of
/// it scrolls.
const TOLD_SHARE: f32 = 0.4;
const ACCEPTS: [&str; 3] = [
    accepts_label(Accepts::Nothing),
    accepts_label(Accepts::PullRequest),
    accepts_label(Accepts::Issue),
];

/// How far the window's copy of the command list has been read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Catalog {
    #[default]
    Reading,
    Read,
    Failed(String),
}

#[derive(Debug, Clone, Copy)]
pub enum Field {
    Name,
    Description,
    InputLabel,
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Returns to the list, closing what is open in its place.
    Browse,
    /// How far down the list is scrolled, to return to.
    Scrolled(f32),
    Reload,
    ReloadHistory,
    Select(Uuid),
    SelectProposal(Uuid),
    New,
    Edit,
    Duplicate,
    /// Opens a command's editor, reading the command first.
    EditSaved(Uuid),
    CancelEdit,
    KeepDraft,
    DiscardDraft,
    Save,
    /// Saves an edit in place of what was saved elsewhere since it was opened.
    SaveOver,
    Field(Field, String),
    Accepts(usize),
    AsksForInput(bool),
    Prompt(text_editor::Action),
    AddVariant,
    RemoveVariant(usize),
    RaiseVariant(usize),
    VariantProvider(usize, usize),
    VariantModel(usize, ModelChoice),
    VariantModelId(usize, String),
    VariantEffort(usize, Option<String>),
    VariantPermission(usize, String),
    Automatic(bool),
    PinAccount(AccountId, bool),
    Background(bool),
    ToggleInstructions,
    Run,
    /// Opens the agent of a past run.
    OpenRun(AgentId),
    Remove,
    ConfirmRemove,
    CancelRemove,
    Received {
        sequence: u64,
        result: std::sync::Arc<Result<Response, String>>,
    },
}

impl Action {
    /// A reply or a scroll, which changes no choice the reader made.
    pub fn background(&self) -> bool {
        matches!(self, Self::Received { .. } | Self::Scrolled(_))
    }
}

pub enum Effect {
    Request {
        sequence: u64,
        request: Box<Request>,
    },
    /// Runs the command, as read, through the palette, which asks for what
    /// it needs.
    Run(Box<Command>),
    OpenAgent(AgentId),
    /// Reads the command list again after a failed read.
    Reload,
    /// Opens the shared proposal approval dialog for a pending command request.
    ReviewProposal {
        id: Uuid,
        revision: u64,
    },
    Focus(widget::Id),
    /// Shows the list where it was left, with the keyboard on `focus`.
    Return {
        focus: widget::Id,
        offset: f32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Show {
        /// Whether the command's editor opens on what was read.
        edit: bool,
    },
    History,
    Save,
    Remove,
}

impl Pending {
    /// A change the reader asked for, which holds the controls until it
    /// settles.
    fn changes(self) -> bool {
        matches!(self, Self::Save | Self::Remove)
    }
}

#[derive(Debug, Default)]
enum Open {
    #[default]
    Nothing,
    Reading(Uuid),
    Command(Box<Command>),
}

#[derive(Debug, Default)]
enum History {
    #[default]
    Unread,
    Read(Vec<RunSummary>),
    Failed(String),
}

impl History {
    /// Whether it lists a run of one of `agents` as under way.
    fn follows(&self, mut agents: impl Iterator<Item = AgentId>) -> bool {
        let Self::Read(runs) = self else {
            return false;
        };
        agents.any(|agent: AgentId| {
            runs.iter()
                .any(|run| run.agent == agent && !run.state.is_terminal())
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
struct VariantDraft {
    provider: usize,
    launch: ModelSelection,
    permission: String,
}

impl VariantDraft {
    fn new(provider: usize) -> Self {
        Self {
            provider,
            launch: ModelSelection::default(),
            permission: String::new(),
        }
    }

    fn provider(&self) -> Provider {
        PROVIDERS[self.provider]
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Values {
    name: String,
    description: String,
    accepts: usize,
    asks: bool,
    input_label: String,
    prompt: String,
    variants: Vec<VariantDraft>,
    automatic: bool,
    pinned: Vec<AccountId>,
    background: bool,
}

pub struct Draft {
    /// The command and revision an edit changes; none for a new one.
    base: Option<(Uuid, u64)>,
    /// Whether this draft started from Duplicate rather than New command.
    duplicated: bool,
    /// The newer revision found saved elsewhere. Until the reader chooses to
    /// replace it, nothing is saved.
    changed: Option<u64>,
    /// The request ID a save of exactly `attempted` reuses, so a save retried
    /// after an uncertain reply cannot create the command twice. A changed
    /// definition is a different request, with a new ID.
    request: Uuid,
    attempted: Option<Definition>,
    name: String,
    description: String,
    accepts: usize,
    asks: bool,
    input_label: String,
    prompt: text_editor::Content<cosmic::Renderer>,
    variants: Vec<VariantDraft>,
    automatic: bool,
    pinned: Vec<AccountId>,
    background: bool,
    /// Whose models were asked for; see [`State::models_to_read`].
    models_asked: Vec<ModelSource>,
    baseline: Values,
}

impl Draft {
    fn new(existing: Option<&Command>, turned_off: &BTreeSet<Provider>) -> Self {
        let first = PROVIDERS
            .iter()
            .position(|provider| !turned_off.contains(provider))
            .unwrap_or_default();
        let mut draft = Self {
            base: None,
            duplicated: false,
            changed: None,
            request: Uuid::new_v4(),
            attempted: None,
            name: String::new(),
            description: String::new(),
            accepts: 0,
            asks: false,
            input_label: String::new(),
            prompt: text_editor::Content::new(),
            variants: vec![VariantDraft::new(first)],
            automatic: true,
            pinned: Vec::new(),
            background: false,
            models_asked: Vec::new(),
            baseline: Values {
                name: String::new(),
                description: String::new(),
                accepts: 0,
                asks: false,
                input_label: String::new(),
                prompt: String::new(),
                variants: Vec::new(),
                automatic: true,
                pinned: Vec::new(),
                background: false,
            },
        };
        if let Some(command) = existing {
            let definition = &command.definition;
            draft.base = Some((command.id, command.revision));
            draft.name = definition.name.clone();
            draft.description = definition.description.clone();
            draft.accepts = match definition.accepts {
                Accepts::Nothing => 0,
                Accepts::PullRequest => 1,
                Accepts::Issue => 2,
            };
            draft.asks = definition.input_label.is_some();
            draft.input_label = definition.input_label.clone().unwrap_or_default();
            draft.prompt = text_editor::Content::with_text(&definition.prompt);
            draft.variants = definition
                .variants
                .iter()
                .filter_map(|variant| {
                    Some(VariantDraft {
                        provider: PROVIDERS.iter().position(|p| *p == variant.provider)?,
                        launch: ModelSelection::saved(
                            variant.model.as_deref(),
                            variant.reasoning_effort.as_deref(),
                        ),
                        permission: variant.permission_mode.clone().unwrap_or_default(),
                    })
                })
                .collect();
            (draft.automatic, draft.pinned) = match &definition.accounts {
                Accounts::Auto => (true, Vec::new()),
                Accounts::Pinned(accounts) => (false, accounts.clone()),
            };
            draft.background = definition.session == Session::Background;
        }
        draft.baseline = draft.values();
        draft
    }

    fn duplicate(existing: &Command, rows: &[Summary], turned_off: &BTreeSet<Provider>) -> Self {
        let mut draft = Self::new(Some(existing), turned_off);
        draft.base = None;
        draft.duplicated = true;
        draft.name = copy_name(&existing.definition.name, |name| {
            rows.iter().any(|row| row.name == name)
        });
        draft.baseline = draft.values();
        draft
    }

    fn values(&self) -> Values {
        Values {
            name: self.name.clone(),
            description: self.description.clone(),
            accepts: self.accepts,
            asks: self.asks,
            input_label: self.input_label.clone(),
            prompt: self.prompt.text(),
            variants: self.variants.clone(),
            automatic: self.automatic,
            pinned: self.pinned.clone(),
            background: self.background,
        }
    }

    pub fn dirty(&self) -> bool {
        self.values() != self.baseline
    }

    fn accepts(&self) -> Accepts {
        match self.accepts {
            1 => Accepts::PullRequest,
            2 => Accepts::Issue,
            _ => Accepts::Nothing,
        }
    }

    /// The accounts chosen for runs on `provider`: none under Auto.
    fn accounts(&self, provider: Provider) -> Vec<&AccountId> {
        self.pinned
            .iter()
            .filter(|account| !self.automatic && provider_of(account) == Some(provider))
            .collect()
    }

    /// Checks the model and effort of `variant` against the list of each
    /// account it may run on, or its provider's where none of those is known.
    fn check(
        &self,
        variant: &VariantDraft,
        models: &Models,
        named: &[AccountChoice],
    ) -> Result<(), String> {
        let provider = variant.provider();
        let accounts = self.accounts(provider);
        let moved = self.moved_account(provider);
        let mut known = accounts
            .iter()
            .filter_map(|account| Some((*account, models.accounts.get(*account)?)))
            .peekable();
        if known.peek().is_none() {
            return variant.launch.check(models.of(provider, None), moved, None);
        }
        known.try_for_each(|(account, models)| {
            let on = (accounts.len() > 1).then(|| account_label(named, account));
            variant.launch.check(models, moved, on.as_deref())
        })
    }

    /// Whether an agent of `provider` may run on other accounts than when the
    /// form was opened. One left without any runs on none.
    fn moved_account(&self, provider: Provider) -> bool {
        let allowed = |automatic: bool, pinned: &[AccountId]| {
            (!automatic).then(|| {
                pinned
                    .iter()
                    .filter(|account| provider_of(account) == Some(provider))
                    .cloned()
                    .collect::<BTreeSet<_>>()
            })
        };
        let now = allowed(self.automatic, &self.pinned);
        now.as_ref().is_none_or(|accounts| !accounts.is_empty())
            && now != allowed(self.baseline.automatic, &self.baseline.pinned)
    }

    /// The definition as entered, checked as far as this window can; the
    /// daemon checks it all again when saving.
    fn definition(&self, models: &Models, named: &[AccountChoice]) -> Result<Definition, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Name the command".into());
        }
        if self.variants.is_empty() {
            return Err("Add an agent to run the command with".into());
        }
        let mut variants = Vec::with_capacity(self.variants.len());
        for variant in &self.variants {
            let provider = variant.provider();
            self.check(variant, models, named)?;
            variants.push(Variant {
                provider,
                model: variant.launch.model(),
                reasoning_effort: variant.launch.effort.clone(),
                permission_mode: optional(&variant.permission),
            });
        }
        let input_label = if self.asks {
            Some(
                optional(&self.input_label)
                    .ok_or("Say what the command asks for, such as \"Focus\"")?,
            )
        } else {
            None
        };
        let accounts = if self.automatic {
            Accounts::Auto
        } else if self.pinned.is_empty() {
            return Err("Choose at least one account, or choose Auto".into());
        } else {
            Accounts::Pinned(self.pinned.clone())
        };
        let definition = Definition {
            name: name.to_owned(),
            description: self.description.trim().to_owned(),
            accepts: self.accepts(),
            prompt: self.prompt.text().trim_end().to_owned(),
            input_label,
            variants,
            accounts,
            session: if self.background {
                Session::Background
            } else {
                Session::Foreground
            },
        };
        definition.validate_template()?;
        Ok(definition)
    }

    /// The permissions `variant` can start with. One saved for its agent that
    /// isn't among them stays offered.
    fn permission_choices(&self, variant: &VariantDraft) -> Vec<String> {
        permission_choices(
            variant.provider(),
            self.baseline
                .variants
                .iter()
                .filter(|saved| saved.provider == variant.provider)
                .map(|saved| &saved.permission)
                .chain([&variant.permission]),
        )
    }

    /// What the agent is given besides the instructions, and the names that
    /// put it elsewhere in them.
    fn placeholders(&self) -> String {
        let (given, mut names) = match self.accepts() {
            Accepts::PullRequest => (
                Some("The pull request's link, title, description and branch"),
                vec!["{{pr.url}}", "{{pr.number}}"],
            ),
            Accepts::Issue => (
                Some("The issue's link, title and description"),
                vec!["{{issue.url}}", "{{issue.number}}"],
            ),
            Accepts::Nothing => (None, Vec::new()),
        };
        names.extend(["{{repo}}", "{{project}}"]);
        let mut hint = match (given, self.asks) {
            (Some(given), false) => format!("{given} are added for the agent."),
            (Some(given), true) => {
                format!("{given} are added for the agent, and so is what you type at run time.")
            }
            (None, true) => "What you type at run time is added at the end.".to_owned(),
            (None, false) => return "To say where it runs, write {{repo}} or {{project}}.".into(),
        };
        if self.asks {
            names.push("{{input}}");
        }
        let (last, rest) = names.split_last().expect("always two");
        hint.push_str(&format!(
            " You can also write {} and {last} where you want them.",
            rest.join(", ")
        ));
        hint
    }
}

#[derive(Default)]
pub struct State {
    /// What was written when the window last went, until its form opens.
    unsent: Vec<crate::commands::UnsentCommand>,
    /// What it showed in the window's last process, until it shows that.
    returning: Option<Returning>,
    rows: Vec<Summary>,
    catalog: Catalog,
    proposals: Vec<ProposalSummary>,
    open: Open,
    history: History,
    /// Something happened to the runs since they were last asked for.
    history_stale: bool,
    /// The agents something happened to while the runs were being read, which
    /// may have been before it.
    changed_meanwhile: HashSet<AgentId>,
    draft: Option<Draft>,
    /// Where the reader asked to go from a changed draft, held while the
    /// pane asks whether to discard it, and taken there on Discard.
    discarding: Option<Box<Action>>,
    removing: bool,
    show_instructions: bool,
    pending: Option<(u64, Pending)>,
    sequence: u64,
    /// How far down the list was scrolled when it was last in view.
    list_offset: f32,
    error: Option<String>,
    notice: Option<String>,
    accounts: Vec<AccountChoice>,
    models: Models,
    turned_off: BTreeSet<Provider>,
}

impl State {
    pub fn set_choices(
        &mut self,
        accounts: Vec<AccountChoice>,
        models: Models,
        turned_off: BTreeSet<Provider>,
    ) {
        self.accounts = accounts;
        self.models = models;
        self.turned_off = turned_off;
    }

    /// What can be chosen in the open form, as it is known now.
    pub fn set_models(&mut self, models: Models) {
        self.models = models;
    }

    /// Whose models the open form offers and hasn't asked for since it
    /// opened. No account means the one its provider's work would start on.
    pub fn models_to_read(&mut self) -> Vec<ModelSource> {
        let Some(draft) = &mut self.draft else {
            return Vec::new();
        };
        let mut unread = Vec::new();
        for variant in &draft.variants {
            let provider = variant.provider();
            let mut sources: Vec<ModelSource> = draft
                .accounts(provider)
                .into_iter()
                .map(|account| (provider, Some(account.clone())))
                .collect();
            if sources.is_empty() {
                sources.push((provider, None));
            }
            for source in sources {
                if !draft.models_asked.contains(&source) {
                    draft.models_asked.push(source.clone());
                    unread.push(source);
                }
            }
        }
        unread
    }

    /// The window's copy of the command list changed. An open command the
    /// list no longer has, or has at another revision, is read again so the
    /// page never shows a definition other than the one that runs.
    pub fn set_catalog(&mut self, rows: &[Summary], catalog: Catalog) -> Option<Effect> {
        self.rows = rows.to_vec();
        self.catalog = catalog;
        if self.catalog != Catalog::Read {
            return None;
        }
        self.unsent.retain(|unsent| {
            unsent
                .base
                .is_none_or(|(id, _)| rows.iter().any(|row| row.id == id))
        });
        let Open::Command(command) = &self.open else {
            return None;
        };
        let row = rows.iter().find(|row| row.id == command.id);
        if let History::Read(runs) = &self.history
            && let Some(row) = row
        {
            // A new run is listed there first. One listed as under way may
            // have ended while the window wasn't being told.
            self.history_stale |= row.last_run_at > runs.first().map(|run| run.accepted_ms)
                || runs.iter().any(|run| !run.state.is_terminal());
        }
        // A change of the reader's own in flight settles what is open; an
        // edit in progress saves against what it read, and is told if that
        // changed.
        if self.busy() || self.draft.is_some() {
            return None;
        }
        match row {
            Some(row) if row.revision == command.revision => self.reread_history(),
            Some(row) => {
                let id = row.id;
                self.request(Pending::Show { edit: false }, Request::Show { id })
            }
            None => {
                if self.draft.is_none() {
                    self.open = Open::Nothing;
                    self.removing = false;
                    self.notice = Some("That command was removed.".into());
                }
                None
            }
        }
    }

    /// The commands agents asked to save, still waiting.
    pub fn set_proposals(&mut self, proposals: &[ProposalSummary]) {
        self.proposals = proposals.to_vec();
    }

    /// The command whose page is open or being read, if one is.
    pub fn open_command(&self) -> Option<Uuid> {
        match &self.open {
            Open::Reading(id) => Some(*id),
            Open::Command(command) => Some(command.id),
            _ => None,
        }
    }

    pub fn has_draft(&self) -> bool {
        self.draft.as_ref().is_some_and(Draft::dirty)
    }

    pub fn pending_proposals(&self) -> usize {
        self.proposals.len()
    }

    fn busy(&self) -> bool {
        self.pending.is_some_and(|(_, pending)| pending.changes())
    }

    fn request(&mut self, pending: Pending, request: Request) -> Option<Effect> {
        // The reply to what this takes the place of will be ignored.
        self.history_stale |= matches!(self.pending, Some((_, Pending::History)));
        self.sequence += 1;
        self.pending = Some((self.sequence, pending));
        Some(Effect::Request {
            sequence: self.sequence,
            request: Box::new(request),
        })
    }

    /// Something happened to `agents`: a run of one that the open command's
    /// page lists as under way is read again.
    pub fn agents_changed(&mut self, agents: impl Iterator<Item = AgentId>) -> Option<Effect> {
        if matches!(self.pending, Some((_, Pending::History))) {
            self.changed_meanwhile.extend(agents);
            return None;
        }
        if !self.history.follows(agents) {
            return None;
        }
        self.history_stale = true;
        self.reread_history()
    }

    /// Asks before `action` leaves a changed draft: the question, focused on
    /// Keep editing, and `action` held for Discard to carry out.
    fn ask_before_leaving(&mut self, action: &Action) -> Option<Option<Effect>> {
        if !self.draft.as_ref().is_some_and(Draft::dirty) {
            return None;
        }
        self.discarding = Some(Box::new(action.clone()));
        Some(Some(Effect::Focus(keep_editing_id())))
    }

    /// Why even a window that comes back can't go yet: a form is being saved,
    /// and would come back as if it weren't. What is written in one and not
    /// saved is kept with the window ([`Self::unsent`]).
    pub fn save_blocker(&self) -> Option<&'static str> {
        (self.draft.is_some() && matches!(self.pending, Some((_, Pending::Save))))
            .then_some("Wait for the command save to finish.")
    }

    /// Whether the window's close waits for this pane: a save in flight, or
    /// a changed draft to save or discard.
    pub fn draft_close_blocker(&self) -> Option<&'static str> {
        self.save_blocker().or_else(|| {
            self.draft
                .as_ref()
                .is_some_and(Draft::dirty)
                .then_some("The command has unsaved changes. Save your changes or discard them.")
        })
    }

    /// Whether the draft can be dropped now: it isn't being saved.
    pub fn can_discard_draft(&self) -> bool {
        self.draft.is_some() && !matches!(self.pending, Some((_, Pending::Save)))
    }

    /// Drops the draft so the window can close.
    pub fn discard_draft_before_close(&mut self) -> bool {
        if !self.can_discard_draft() {
            return false;
        }
        self.draft = None;
        self.discarding = None;
        true
    }

    /// Opens a command's editor, as the palette's Edit does.
    pub fn edit_saved(&mut self, id: Uuid) -> Option<Effect> {
        self.update(Action::EditSaved(id))
    }

    /// Reads a command to show its page, or its editor.
    fn read(&mut self, id: Uuid, edit: bool) -> Option<Effect> {
        self.draft = None;
        self.removing = false;
        self.show_instructions = false;
        self.history = History::Unread;
        self.pending = None;
        self.history_stale = false;
        self.open = Open::Reading(id);
        self.request(Pending::Show { edit }, Request::Show { id })
    }

    /// Reads the open command's runs where its page doesn't have them as they
    /// are, once nothing else is being asked. What it has stays until then.
    fn reread_history(&mut self) -> Option<Effect> {
        let Open::Command(command) = &self.open else {
            return None;
        };
        if self.pending.is_some()
            || self.draft.is_some()
            || !(self.history_stale || matches!(self.history, History::Unread))
        {
            return None;
        }
        let command = command.id;
        self.history_stale = false;
        self.changed_meanwhile.clear();
        self.request(
            Pending::History,
            Request::History {
                command,
                before: None,
                limit: HISTORY,
            },
        )
    }

    /// Opens a new command's editor, as the palette's New command does.
    pub fn start_new(&mut self) -> Option<Effect> {
        self.update(Action::New)
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        if !action.background() {
            self.returning = None;
            self.notice = None;
            if !matches!(action, Action::Field(..) | Action::Prompt(_)) {
                self.error = None;
            }
        }
        if self.busy() && !action.background() {
            return None;
        }
        match action {
            Action::Reload => Some(Effect::Reload),
            Action::ReloadHistory => {
                if !matches!(self.open, Open::Command(_)) {
                    return None;
                }
                self.history = History::Unread;
                self.history_stale = true;
                self.reread_history()
            }
            Action::Browse => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                let left = self.open_command();
                self.draft = None;
                self.open = Open::Nothing;
                self.pending = None;
                Some(self.return_to_list(left.map_or_else(new_id, row_id)))
            }
            Action::Scrolled(offset) => {
                self.list_offset = offset;
                None
            }
            Action::Select(id) => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.read(id, false)
            }
            Action::EditSaved(id) => {
                let editing = self.draft.as_ref().and_then(|draft| draft.base);
                if editing.is_some_and(|(open, _)| open == id) {
                    self.discarding = None;
                    return Some(Effect::Focus(name_id()));
                }
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.read(id, true)
            }
            Action::SelectProposal(id) => {
                let proposal = self.proposals.iter().find(|proposal| proposal.id == id)?;
                Some(Effect::ReviewProposal {
                    id: proposal.id,
                    revision: proposal.revision,
                })
            }
            Action::New => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.open_draft(Draft::new(None, &self.turned_off));
                self.removing = false;
                Some(Effect::Focus(name_id()))
            }
            Action::Edit => {
                let Open::Command(command) = &self.open else {
                    return None;
                };
                self.open_draft(Draft::new(Some(command), &self.turned_off));
                self.removing = false;
                Some(Effect::Focus(name_id()))
            }
            Action::Duplicate => {
                let Open::Command(command) = &self.open else {
                    return None;
                };
                // What was left in a form of a new one isn't this one's.
                self.draft = Some(Draft::duplicate(command, &self.rows, &self.turned_off));
                self.removing = false;
                Some(Effect::Focus(name_id()))
            }
            Action::CancelEdit => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                let draft = self.draft.take();
                self.finish_cancel_edit(draft)
            }
            Action::KeepDraft => {
                self.discarding = None;
                Some(Effect::Focus(name_id()))
            }
            Action::DiscardDraft => {
                let draft = self.draft.take();
                // Then where the reader was going.
                let next = self.discarding.take()?;
                if matches!(*next, Action::CancelEdit) {
                    return self.finish_cancel_edit(draft);
                }
                self.update(*next)
            }
            Action::SaveOver => {
                let draft = self.draft.as_mut()?;
                let revision = draft.changed.take()?;
                draft.base = draft.base.map(|(id, _)| (id, revision));
                // The same definition over another revision is another request.
                draft.request = Uuid::new_v4();
                self.update(Action::Save)
            }
            Action::Save => {
                let draft = self.draft.as_mut()?;
                if draft.changed.is_some() {
                    return None;
                }
                let definition = match draft.definition(&self.models, &self.accounts) {
                    Ok(definition) => definition,
                    Err(error) => {
                        self.error = Some(error);
                        return None;
                    }
                };
                if draft
                    .attempted
                    .as_ref()
                    .is_some_and(|attempted| *attempted != definition)
                {
                    draft.request = Uuid::new_v4();
                }
                draft.attempted = Some(definition.clone());
                let request = match draft.base {
                    Some((id, revision)) => Request::Edit {
                        request: draft.request,
                        id,
                        revision,
                        definition,
                    },
                    None => Request::Create {
                        request: draft.request,
                        definition,
                    },
                };
                self.request(Pending::Save, request)
            }
            Action::Run => {
                let Open::Command(command) = &self.open else {
                    return None;
                };
                Some(Effect::Run(command.clone()))
            }
            Action::OpenRun(agent) => Some(Effect::OpenAgent(agent)),
            Action::Remove => {
                self.removing = matches!(self.open, Open::Command(_));
                self.removing.then(|| Effect::Focus(remove_confirm_id()))
            }
            Action::CancelRemove => {
                self.removing = false;
                Some(Effect::Focus(remove_id()))
            }
            Action::ConfirmRemove => {
                let Open::Command(command) = &self.open else {
                    return None;
                };
                let request = Request::Remove {
                    id: command.id,
                    revision: command.revision,
                };
                self.request(Pending::Remove, request)
            }
            Action::ToggleInstructions => {
                self.show_instructions = !self.show_instructions;
                None
            }
            Action::Received { sequence, result } => self.receive(sequence, &result),
            action => {
                self.edit(action);
                None
            }
        }
    }

    /// An edit to the open draft.
    fn edit(&mut self, action: Action) {
        let Some(draft) = &mut self.draft else {
            return;
        };
        let models = &self.models;
        match action {
            Action::Field(field, value) => {
                *match field {
                    Field::Name => &mut draft.name,
                    Field::Description => &mut draft.description,
                    Field::InputLabel => &mut draft.input_label,
                } = value;
            }
            Action::Accepts(index) if index < ACCEPTS.len() => draft.accepts = index,
            Action::AsksForInput(asks) => draft.asks = asks,
            Action::Prompt(action) => draft.prompt.perform(action),
            Action::AddVariant => {
                let used: BTreeSet<_> = draft.variants.iter().map(|v| v.provider).collect();
                let next = (0..PROVIDERS.len())
                    .find(|index| {
                        !used.contains(index) && !self.turned_off.contains(&PROVIDERS[*index])
                    })
                    .or_else(|| (0..PROVIDERS.len()).find(|index| !used.contains(index)));
                if let Some(next) = next {
                    draft.variants.push(VariantDraft::new(next));
                }
            }
            Action::RemoveVariant(index) if draft.variants.len() > 1 => {
                if index < draft.variants.len() {
                    draft.variants.remove(index);
                }
            }
            Action::RaiseVariant(index) if index > 0 && index < draft.variants.len() => {
                draft.variants.swap(index - 1, index);
            }
            Action::VariantProvider(index, provider) if provider < PROVIDERS.len() => {
                if let Some(variant) = draft.variants.get_mut(index)
                    && variant.provider != provider
                {
                    // Model IDs, efforts and permission modes belong to one
                    // provider.
                    *variant = VariantDraft::new(provider);
                }
            }
            Action::VariantModel(index, choice) => {
                if let Some(provider) = draft.variants.get(index).map(VariantDraft::provider) {
                    let models = models.shared(provider, &draft.accounts(provider));
                    draft.variants[index].launch.choose(choice, &models);
                }
            }
            Action::VariantModelId(index, model) => {
                if let Some(variant) = draft.variants.get_mut(index) {
                    variant.launch.model = model;
                    variant.launch.custom = true;
                }
            }
            Action::VariantEffort(index, effort) => {
                if let Some(variant) = draft.variants.get_mut(index) {
                    variant.launch.effort = effort;
                }
            }
            Action::VariantPermission(index, permission) => {
                if let Some(variant) = draft.variants.get_mut(index) {
                    variant.permission = permission;
                }
            }
            Action::Automatic(automatic) => draft.automatic = automatic,
            Action::PinAccount(account, pinned) => {
                draft.pinned.retain(|candidate| *candidate != account);
                if pinned {
                    draft.pinned.push(account);
                }
            }
            Action::Background(background) => draft.background = background,
            _ => {}
        }
    }

    fn receive(&mut self, sequence: u64, result: &Result<Response, String>) -> Option<Effect> {
        let (expected, pending) = self.pending?;
        if expected != sequence {
            return None;
        }
        self.pending = None;
        let effect = self.settle(pending, result);
        if pending == Pending::History {
            let meanwhile = std::mem::take(&mut self.changed_meanwhile);
            self.history_stale |= self.history.follows(meanwhile.into_iter());
        }
        effect.or_else(|| self.reread_history())
    }

    fn settle(&mut self, pending: Pending, result: &Result<Response, String>) -> Option<Effect> {
        let response = match result {
            Ok(Response::Refused(error)) => {
                let message = error.to_string();
                match pending {
                    Pending::Show { .. } if matches!(self.open, Open::Reading(_)) => {
                        self.open = Open::Nothing;
                        self.error = Some(message);
                    }
                    Pending::History => self.history_failed(message),
                    // Read again, to ask whether to replace what is there.
                    Pending::Save if matches!(error, RunError::CommandChanged { .. }) => {
                        let (id, _) = self.draft.as_ref()?.base?;
                        return self.request(Pending::Show { edit: false }, Request::Show { id });
                    }
                    _ => self.error = Some(message),
                }
                return None;
            }
            Ok(response) => response,
            Err(error) => {
                match pending {
                    Pending::History => self.history_failed(error.clone()),
                    Pending::Show { .. } => {
                        if matches!(self.open, Open::Reading(_)) {
                            self.open = Open::Nothing;
                        }
                        self.error = Some(error.clone());
                    }
                    _ => self.error = Some(error.clone()),
                }
                return None;
            }
        };
        match (pending, response) {
            (Pending::Show { edit }, Response::Command(command)) => {
                let id = command.id;
                let reread = matches!(&self.open, Open::Command(open) if open.id == id);
                self.open = Open::Command(command.clone());
                if edit && self.draft.is_none() {
                    let draft = Draft::new(Some(command), &self.turned_off);
                    self.open_draft(draft);
                    return Some(Effect::Focus(name_id()));
                }
                if let Some(draft) = &mut self.draft
                    && let Some((base, revision)) = draft.base
                    && base == id
                {
                    draft.changed = (revision != command.revision).then_some(command.revision);
                }
                if !reread {
                    self.history = History::Unread;
                }
                None
            }
            (Pending::History, Response::History(runs)) => {
                self.history = History::Read(runs.clone());
                None
            }
            (Pending::Save, Response::Command(command)) => {
                self.notice = Some(
                    if self
                        .draft
                        .as_ref()
                        .is_some_and(|draft| draft.base.is_some())
                    {
                        "Command saved."
                    } else {
                        "Command created. Run it from here or with the palette."
                    }
                    .into(),
                );
                self.draft = None;
                self.history = History::Unread;
                self.open = Open::Command(command.clone());
                None
            }
            // A window an agent runs in proposes rather than saves.
            (Pending::Save, Response::Proposal(_)) => {
                self.draft = None;
                self.notice = Some("Sent to the user for approval.".into());
                None
            }
            (Pending::Remove, Response::Removed) => {
                self.removing = false;
                self.open = Open::Nothing;
                self.notice = Some("Command removed. Its past runs keep their history.".into());
                None
            }
            (pending, _) => {
                let error = "The background service answered with something unexpected.".to_owned();
                match pending {
                    Pending::History => self.history_failed(error),
                    _ => self.error = Some(error),
                }
                None
            }
        }
    }

    /// The runs couldn't be read. Those already listed stay.
    fn history_failed(&mut self, error: String) {
        if !matches!(self.history, History::Read(_)) {
            self.history = History::Failed(error);
        }
    }
}

#[cfg(test)]
fn summary(command: &Command) -> Summary {
    Summary {
        id: command.id,
        revision: command.revision,
        name: command.definition.name.clone(),
        description: command.definition.description.clone(),
        accepts: command.definition.accepts,
        input_label: command.definition.input_label.clone(),
        providers: command
            .definition
            .variants
            .iter()
            .map(|variant| variant.provider)
            .collect(),
        created_by: command.created_by.clone(),
        updated_at: 0,
        last_run_at: None,
    }
}

fn optional(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// `name` as the first copy of it that isn't `taken` is called: "Review copy",
/// then "Review copy 2". A copy is copied under the name it was copied from.
fn copy_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = match name.rsplit_once(" copy") {
        Some((base, "")) => base,
        Some((base, number))
            if number
                .strip_prefix(' ')
                .is_some_and(|number| number.parse::<u32>().is_ok()) =>
        {
            base
        }
        _ => name,
    };
    (1_u32..)
        .map(|number| {
            let suffix = match number {
                1 => " copy".to_owned(),
                _ => format!(" copy {number}"),
            };
            let room = base.floor_char_boundary(MAX_NAME_BYTES - suffix.len());
            format!("{}{suffix}", base[..room].trim_end())
        })
        .find(|name| !taken(name))
        .expect("fewer commands than numbers")
}

pub fn name_id() -> widget::Id {
    widget::Id::new("commands.draft.name")
}
fn new_id() -> widget::Id {
    widget::Id::new("commands.new")
}
fn back_id() -> widget::Id {
    widget::Id::new("commands.back")
}
/// The list's scrolling region.
pub fn list_id() -> widget::Id {
    widget::Id::new("commands.list")
}
fn row_id(command: Uuid) -> widget::Id {
    widget::Id::new(format!("commands.row.{command}"))
}
fn edit_id() -> widget::Id {
    widget::Id::new("commands.edit")
}
fn duplicate_id() -> widget::Id {
    widget::Id::new("commands.duplicate")
}
fn remove_id() -> widget::Id {
    widget::Id::new("commands.remove")
}
fn keep_editing_id() -> widget::Id {
    widget::Id::new("commands.discard.keep")
}
fn remove_confirm_id() -> widget::Id {
    widget::Id::new("commands.remove.confirm")
}

/// What a command runs on, as its page and the palette name it.
pub const fn accepts_label(accepts: Accepts) -> &'static str {
    match accepts {
        Accepts::Nothing => "The selected project",
        Accepts::PullRequest => "A pull request",
        Accepts::Issue => "An issue",
    }
}

/// Where a run went and why, as `Claude · Work — most usage to spare …`.
pub fn routing_line(decision: &RoutingDecision, account: &str, models: &Models) -> String {
    let mut line = format!("{} · {account}", decision.provider.label());
    if let Some(model) = &decision.model {
        line.push_str(" · ");
        line.push_str(&models.label(decision.provider, model));
    }
    if let Some(effort) = &decision.effort {
        line.push_str(" · ");
        line.push_str(&crate::launch_form::effort_label(effort));
        line.push_str(" effort");
    }
    format!("{line} — {}", decision.reason.describe())
}

/// An account as the reader named it. One this window does not list is named
/// by its provider alone: its ID is the installation's, not the reader's.
pub fn account_label<'a>(
    accounts: impl IntoIterator<Item = &'a AccountChoice>,
    id: &AccountId,
) -> String {
    if let Some(account) = accounts.into_iter().find(|account| account.id == *id) {
        return account.label.clone();
    }
    let (_, key) = id.as_str().split_once('/').unwrap_or_default();
    match (provider_of(id), key) {
        (Some(provider), "system") => {
            format!("{}'s own login", crate::account::probe::cli_name(provider))
        }
        (Some(provider), _) => format!("another {} account", provider.label()),
        (None, _) => "another account".into(),
    }
}

fn run_state(run: &RunSummary) -> &'static str {
    use crate::{agent_execution::State, commands::RunWait};
    match (run.state, run.waits) {
        (State::Accepted, Some(RunWait::Slot)) => "Waiting for an agent slot",
        (State::Accepted, Some(RunWait::Agent)) => "Waiting for agent",
        (State::Accepted, Some(RunWait::Other)) => "Waiting",
        (State::Accepted, None) => "Starting",
        (State::Running, _) => "Running",
        (State::Waiting, _) => "Waiting for input",
        (State::Succeeded, _) => "Finished",
        (State::Failed, _) => "Failed",
        (State::Cancelled, _) => "Cancelled",
        // Its effects may have happened: it was not simply cut short.
        (State::Interrupted, _) => "Outcome unknown",
    }
}

fn subject_label(subject: &crate::commands::Subject) -> String {
    let kind = match subject.kind {
        crate::commands::SubjectKind::PullRequest => "PR",
        crate::commands::SubjectKind::Issue => "Issue",
    };
    match &subject.repository {
        Some(repository) => format!(
            "{kind} {}/{}#{}",
            repository.owner, repository.name, subject.number
        ),
        None => format!("{kind} #{}", subject.number),
    }
}

/// What tells a run from the command's others: what it was given, or where it
/// ran.
fn run_label(run: &RunSummary) -> String {
    if let Some(subject) = &run.subject {
        return subject_label(subject);
    }
    let typed = run.input.as_deref().unwrap_or_default();
    if let Some(line) = typed.lines().map(str::trim).find(|line| !line.is_empty()) {
        return line.to_owned();
    }
    crate::workspace_model::repository_display_name(&run.project, None)
}

fn error_text<'a>(text: impl Into<std::borrow::Cow<'a, str>> + 'a) -> Element<'a, Action> {
    crate::design::body(text)
        .class(cosmic::theme::Text::Custom(crate::design::destructive_text))
        .into()
}

fn fact<'a>(label: &'static str, value: Element<'a, Action>) -> Element<'a, Action> {
    widget::column::with_children(vec![crate::design::caption(label).into(), value])
        .spacing(space::XXS)
        .into()
}

/// `content` in the frame every page has, a bot's among them.
fn page<'a>(
    content: impl Into<Element<'a, Action>>,
    width: f32,
    top: f32,
    bottom: f32,
) -> Element<'a, Action> {
    crate::ui_controls::page_column(content, width, crate::ui_controls::PAGE_WIDTH, top, bottom)
        .into()
}

/// What a command runs on, as a column of the list says it.
const fn target_label(accepts: Accepts) -> &'static str {
    match accepts {
        Accepts::Nothing => "Selected project",
        Accepts::PullRequest => "Pull request",
        Accepts::Issue => "Issue",
    }
}

/// `rows` that are pressed whole, on one card, parted by rules.
fn pressed_card<'a>(rows: impl Iterator<Item = Element<'a, Action>>) -> Element<'a, Action> {
    let mut parted: Vec<Element<'a, Action>> = Vec::new();
    for row in rows {
        if !parted.is_empty() {
            parted.push(crate::design::horizontal_rule());
        }
        parted.push(row);
    }
    crate::settings_widgets::list_card(widget::column::with_children(parted).spacing(space::XXS))
}

impl State {
    /// The pane. `automations` names those that run the open command, once
    /// they are known.
    pub fn view(&self, automations: Option<&[String]>) -> Element<'_, Action> {
        let users = Followers::of(automations);
        crate::ui_controls::responsive(move |size| self.view_layout(size, &users)).into()
    }

    fn is_open(&self) -> bool {
        self.draft.is_some() || !matches!(self.open, Open::Nothing)
    }

    fn return_to_list(&self, focus: widget::Id) -> Effect {
        Effect::Return {
            focus,
            offset: self.list_offset,
        }
    }

    fn finish_cancel_edit(&mut self, draft: Option<Draft>) -> Option<Effect> {
        let draft = draft?;
        let Open::Command(command) = &self.open else {
            return Some(self.return_to_list(new_id()));
        };
        let (id, revision) = (command.id, command.revision);
        let current = |row: &Summary| row.id == id && row.revision == revision;
        if self.catalog == Catalog::Read && !self.rows.iter().any(current) {
            // It changed elsewhere while its editor was open.
            return self.read(id, false);
        }
        let opener = if draft.base.is_some() {
            edit_id()
        } else if draft.duplicated {
            duplicate_id()
        } else {
            back_id()
        };
        // Its editor can open before its page is ever shown.
        self.reread_history().or(Some(Effect::Focus(opener)))
    }

    /// What the pane shows, and what can be done with it.
    fn header(&self, width: f32) -> Element<'_, Action> {
        use crate::ui_controls::{Icon, button, icon_button};
        let busy = self.busy();
        let mut controls: Vec<Element<'_, Action>> = Vec::with_capacity(5);
        if busy {
            controls.push(crate::ui_controls::activity_spinner(
                14.0,
                crate::design::muted_color,
            ));
        }
        let title = |name: Cow<'static, str>| crate::design::display(name).width(Length::Fill);
        let name: Element<'_, Action> = if let Some(draft) = &self.draft {
            let asking = self.discarding.is_some();
            controls.push(
                button::secondary("Cancel")
                    .on_press_maybe((!busy && !asking).then_some(Action::CancelEdit))
                    .into(),
            );
            controls.push(
                button::primary("Save command")
                    .on_press_maybe(
                        (!busy && !asking && draft.changed.is_none()).then_some(Action::Save),
                    )
                    .into(),
            );
            title(if draft.base.is_some() {
                "Edit command".into()
            } else {
                "New command".into()
            })
            .into()
        } else if self.is_open() {
            let name = match &self.open {
                Open::Command(command) => Some(command.definition.name.as_str()),
                Open::Reading(id) => self
                    .rows
                    .iter()
                    .find(|row| row.id == *id)
                    .map(|row| row.name.as_str()),
                Open::Nothing => None,
            };
            // The question about removing it has its own buttons.
            if matches!(self.open, Open::Command(_)) && !self.removing {
                controls.push(
                    icon_button(Icon::Edit, "Edit")
                        .id(edit_id())
                        .on_press_maybe((!busy).then_some(Action::Edit))
                        .into(),
                );
                controls.push(
                    icon_button(Icon::Copy, "Duplicate")
                        .id(duplicate_id())
                        .on_press_maybe((!busy).then_some(Action::Duplicate))
                        .into(),
                );
                controls.push(
                    icon_button(Icon::Delete, "Remove")
                        .id(remove_id())
                        .on_press_maybe((!busy).then_some(Action::Remove))
                        .into(),
                );
                controls.push(
                    button::primary("Run")
                        .on_press_maybe((!busy).then_some(Action::Run))
                        .into(),
                );
            }
            widget::row::with_children(vec![
                icon_button(Icon::ChevronLeft, "Back to commands")
                    .id(back_id())
                    .on_press_maybe((!busy).then_some(Action::Browse))
                    .into(),
                // An agent may have written it.
                title(
                    crate::hidden_text::shown_line(name.unwrap_or_default())
                        .into_owned()
                        .into(),
                )
                .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center)
            .into()
        } else {
            controls.push(
                icon_button(Icon::Plus, "New command")
                    .id(new_id())
                    .on_press_maybe((!busy).then_some(Action::New))
                    .into(),
            );
            title("Commands".into()).into()
        };
        let heading = crate::ui_controls::labeled_controls(name, controls)
            .min_label(NAME_MIN_WIDTH)
            .label_gap(space::M)
            .spacing(space::S);
        page(heading, width, crate::ui_controls::page_top(width), 0.0)
    }

    fn view_layout(&self, size: cosmic::iced::Size, users: &Followers) -> Element<'_, Action> {
        let width = size.width;
        let listing = self.draft.is_none() && !self.is_open();
        let body = if let Some(draft) = &self.draft {
            self.draft_view(draft, users)
        } else {
            match &self.open {
                Open::Nothing => self.list(width),
                Open::Reading(_) => crate::design::caption("Loading…").into(),
                Open::Command(command) => self.command_view(command, users),
            }
        };
        let mut body = widget::scrollable(page(body, width, space::L, space::XL))
            .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
                crate::design::scrollbar(),
            ))
            .class(cosmic::style::iced::Scrollable::Minimal)
            .width(Length::Fill)
            .height(Length::Fill);
        // Each page scrolls by itself, so one opens at its top however far
        // another was scrolled.
        body = if listing {
            body.id(list_id())
                .on_scroll(|viewport| Action::Scrolled(viewport.absolute_offset().y))
        } else if self.draft.is_some() {
            body.id(widget::Id::new("commands.form"))
        } else {
            body.id(widget::Id::new("commands.page"))
        };
        let body = self.nothing().unwrap_or_else(|| {
            crate::interaction::overflow_fade_y(
                crate::interaction::reveal_focus(body),
                crate::design::base,
            )
        });
        // Why something was refused is told where scrolling can't hide it.
        let told = self.told().map(|told| {
            widget::container(
                widget::scrollable(page(told, width, space::S, 0.0)).width(Length::Fill),
            )
            .max_height(size.height * TOLD_SHARE)
            .width(Length::Fill)
        });
        // One place, kept while it is empty: a field typed into beneath it
        // stays the same field as these come and go.
        let above = widget::column::with_capacity(2)
            .push_maybe(
                self.discard_bar()
                    .or_else(|| self.changed_bar())
                    .map(|bar| page(bar, width, space::S, 0.0)),
            )
            .push_maybe(told);
        let view = widget::column::with_capacity(3)
            .push(self.header(width))
            .push(above)
            .push(body)
            .width(Length::Fill)
            .height(Length::Fill);
        // A row pressed from the keyboard goes with the list it was in.
        crate::interaction::region_focus_fallback(
            view,
            crate::interaction::Watch::Leaving,
            if listing { new_id() } else { back_id() },
        )
    }

    fn list(&self, width: f32) -> Element<'_, Action> {
        let busy = self.busy();
        let mut column = widget::column::with_capacity(2)
            .spacing(crate::design::rhythm::SECTION_TO_SECTION)
            .width(Length::Fill);
        if !self.proposals.is_empty() {
            column = column.push(crate::settings_widgets::titled(
                "Waiting for approval",
                pressed_card(self.proposals.iter().map(|proposal| {
                    let detail = match proposal.change {
                        Change::Create => "An agent asked to save this command".to_owned(),
                        Change::Edit { command, .. } => {
                            match self.rows.iter().find(|row| row.id == command) {
                                Some(row) => format!("An agent asked to change {}", row.name),
                                None => "An agent asked to change a command".to_owned(),
                            }
                        }
                    };
                    crate::ui_controls::list_row(None, proposal.name.clone())
                        .caption(detail)
                        .on_press_maybe((!busy).then_some(Action::SelectProposal(proposal.id)))
                        .into()
                })),
            ));
        }
        if self.rows.is_empty() {
            return column.push(self.empty_list()).into();
        }
        let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
        let targets = width >= TARGET_MIN_WIDTH;
        column
            .push(pressed_card(self.rows.iter().map(|row| {
                let target = target_label(row.accepts);
                let ran = row.last_run_at.map(|at| crate::live_read::ago(now, at));
                let mut facts = target.to_owned();
                if let Some(ran) = &ran {
                    facts.push_str(" · ran ");
                    facts.push_str(ran);
                }
                let mut entry = crate::ui_controls::list_row(None, row.name.clone());
                if !row.description.is_empty() {
                    entry = entry.caption(row.description.as_str());
                    facts = format!("{} · {facts}", row.description);
                } else if !targets {
                    entry = entry.caption(target);
                }
                let column = |text: Cow<'static, str>, width| {
                    widget::container(
                        crate::design::caption(text)
                            .wrapping(cosmic::iced::widget::text::Wrapping::None),
                    )
                    .width(Length::Fixed(width))
                };
                if targets {
                    entry = entry
                        .trailing(column(target.into(), TARGET_WIDTH))
                        .trailing(
                            column(ran.unwrap_or_default().into(), LAST_RUN_WIDTH)
                                .align_x(Alignment::End),
                        );
                } else if let Some(ran) = ran {
                    entry = entry.trailing(crate::design::caption(ran));
                }
                entry
                    .id(row_id(row.id))
                    .description(facts)
                    .on_press_maybe((!busy).then_some(Action::Select(row.id)))
                    .into()
            })))
            .into()
    }

    /// What fills the pane while it has no command to list or show.
    fn nothing(&self) -> Option<Element<'_, Action>> {
        use crate::ui_controls::{Icon, button, placeholder};

        if self.is_open() || !self.rows.is_empty() || !self.proposals.is_empty() {
            return None;
        }
        Some(match &self.catalog {
            Catalog::Reading => placeholder("Loading commands…").into(),
            Catalog::Failed(error) => placeholder("Couldn't load commands")
                .icon(Icon::Warning.handle())
                .detail(crate::design::failure_cause(error))
                .action(button::secondary("Try again").on_press(Action::Reload))
                .into(),
            Catalog::Read => placeholder("No commands yet")
                .icon(Icon::Command.handle())
                .detail(
                    "Save instructions you give agents often, then run them from the palette with a pull request, an issue or a few words of input.",
                )
                .into(),
        })
    }

    /// What stands in for the commands beneath the changes waiting for
    /// approval, while there are none.
    fn empty_list(&self) -> Element<'_, Action> {
        match &self.catalog {
            Catalog::Reading => crate::design::caption("Loading commands…").into(),
            Catalog::Failed(error) => widget::column::with_children(vec![
                error_text(format!(
                    "Commands couldn't be loaded. {}",
                    crate::design::failure_cause(error)
                )),
                crate::ui_controls::button::secondary("Try again")
                    .on_press(Action::Reload)
                    .into(),
            ])
            .spacing(space::S)
            .into(),
            Catalog::Read => crate::design::caption("No commands yet").into(),
        }
    }

    /// What came of the last request: that it worked, or why it didn't.
    fn told(&self) -> Option<Element<'_, Action>> {
        if self.notice.is_none() && self.error.is_none() {
            return None;
        }
        let mut column = widget::column::with_capacity(2).spacing(space::L);
        if let Some(notice) = &self.notice {
            column = column.push(
                crate::design::body(notice)
                    .class(cosmic::theme::Text::Custom(crate::design::success_text)),
            );
        }
        if let Some(error) = &self.error {
            column = column.push(crate::design::failure(error));
        }
        Some(column.into())
    }

    fn definition_facts<'a>(&'a self, definition: &'a Definition) -> Element<'a, Action> {
        let mut providers =
            widget::column::with_capacity(definition.variants.len()).spacing(space::XXS);
        for (index, variant) in definition.variants.iter().enumerate() {
            let mut line = format!("{}. {}", index + 1, variant.provider.label());
            if let Some(model) = &variant.model {
                line.push_str(" · ");
                line.push_str(&self.models.label(variant.provider, model));
            }
            if let Some(effort) = &variant.reasoning_effort {
                line.push_str(" · ");
                line.push_str(&crate::launch_form::effort_label(effort));
                line.push_str(" effort");
            }
            let permissions = format!(
                "Permissions: {}",
                permission_label(variant.provider, variant.permission_mode.as_deref())
            );
            providers = providers
                .push(crate::design::body(line))
                .push(crate::design::caption(permissions));
        }
        let accounts: Element<'_, Action> = match &definition.accounts {
            Accounts::Auto => widget::column::with_children(vec![
                crate::design::body(crate::automation_ui::AUTO).into(),
                crate::design::caption(
                    "Each run uses whichever allowed account has the most usage to spare.",
                )
                .into(),
            ])
            .spacing(space::XXS)
            .into(),
            Accounts::Pinned(pinned) => crate::design::body(
                pinned
                    .iter()
                    .map(|id| account_label(&self.accounts, id))
                    .collect::<Vec<_>>()
                    .join(", "),
            )
            .into(),
        };
        let mut facts = vec![fact(
            "Runs on",
            crate::design::body(accepts_label(definition.accepts)).into(),
        )];
        if let Some(label) = &definition.input_label {
            facts.push(fact("Asks for", crate::design::body(label).into()));
        }
        facts.push(fact(
            if definition.variants.len() > 1 {
                "Agents, in order of preference"
            } else {
                "Agent"
            },
            providers.into(),
        ));
        facts.push(fact("Accounts", accounts));
        facts.push(fact(
            "How it runs",
            crate::design::body(match definition.session {
                Session::Foreground => "Opens as a pane in its project",
                Session::Background => "Runs in the background and notifies when done",
            })
            .into(),
        ));
        widget::column::with_children(facts)
            .spacing(space::M)
            .into()
    }

    fn command_view<'a>(&'a self, command: &'a Command, users: &Followers) -> Element<'a, Action> {
        let busy = self.busy();
        let definition = &command.definition;
        let mut column = widget::column::with_capacity(8).spacing(space::L);
        let mut heading: Vec<Element<'a, Action>> = Vec::with_capacity(2);
        if !definition.description.is_empty() {
            heading.push(crate::design::body(&definition.description).into());
        }
        if let CreatedBy::Agent { name, .. } = &command.created_by {
            heading.push(
                crate::design::caption(format!("Created by {name}, with your approval")).into(),
            );
        }
        if !heading.is_empty() {
            column = column.push(widget::column::with_children(heading).spacing(space::XS));
        }
        if self.removing {
            column = column.push(
                widget::container(
                    widget::column::with_children(vec![
                        crate::design::body(format!(
                            "Remove {}? Runs already started keep going, and their history stays.{}",
                            definition.name,
                            users.stop().map(|stop| format!(" {stop}")).unwrap_or_default()
                        ))
                        .into(),
                        widget::row::with_children(vec![
                            crate::ui_controls::button::secondary("Cancel")
                                .on_press_maybe((!busy).then_some(Action::CancelRemove))
                                .into(),
                            crate::ui_controls::button::destructive("Remove command")
                                .id(remove_confirm_id())
                                .on_press_maybe((!busy).then_some(Action::ConfirmRemove))
                                .into(),
                        ])
                        .spacing(space::S)
                        .into(),
                    ])
                    .spacing(space::S),
                )
                .padding(space::M)
                .class(crate::design::surface(
                    Some(crate::design::raised),
                    [crate::design::RADIUS_M; 4],
                    false,
                )),
            );
        }
        let facts = widget::column::with_capacity(2)
            .push(self.definition_facts(definition))
            .push_maybe(match users {
                Followers::Named { names, .. } => Some(fact(
                    "Used by bots",
                    crate::design::body(names.clone()).into(),
                )),
                Followers::Unknown | Followers::Nobody => None,
            })
            .spacing(space::M);
        column = column.push(facts).push(self.history_view());
        let toggle = crate::ui_controls::button::disclosure(
            "Show instructions",
            "Hide instructions",
            self.show_instructions,
        )
        .on_press(Action::ToggleInstructions);
        column = column.push(toggle);
        if self.show_instructions {
            column = column.push(instructions(&definition.prompt));
        }
        column.into()
    }

    fn history_view(&self) -> Element<'_, Action> {
        let calendar = Calendar::now();
        let rows: Element<'_, Action> = match &self.history {
            History::Unread => crate::design::caption("Loading runs…").into(),
            History::Failed(error) => widget::column::with_children(vec![
                error_text(format!(
                    "Runs couldn't be loaded. {}",
                    crate::design::failure_cause(error)
                )),
                crate::ui_controls::button::secondary("Try again")
                    .on_press_maybe((!self.busy()).then_some(Action::ReloadHistory))
                    .into(),
            ])
            .spacing(space::S)
            .into(),
            History::Read(runs) if runs.is_empty() => crate::design::caption("Not run yet.").into(),
            History::Read(runs) => widget::column::with_children(
                runs.iter()
                    .map(|run| {
                        let at = crate::ui_controls::recorded_ms(run.accepted_ms);
                        let when =
                            at.map_or_else(|| "Unknown time".into(), |at| calendar.recent(at).text);
                        let ran_on = run_label(run);
                        let mut facts = run_state(run).to_owned();
                        if let Some(routing) = &run.routing {
                            facts = format!(
                                "{facts} · {} · {}",
                                routing.provider.label(),
                                account_label(&self.accounts, &routing.account)
                            );
                        }
                        let slot_note = if run.state == crate::agent_execution::State::Accepted
                            && run.waits == Some(crate::commands::RunWait::Slot)
                        {
                            run.slots.and_then(|slots| slots.interrupted_note())
                        } else {
                            None
                        };
                        let description = match &slot_note {
                            Some(note) => format!("{facts} · {when} · {note}"),
                            None => format!("{facts} · {when}"),
                        };
                        let entry = crate::ui_controls::list_row(None, ran_on.clone())
                            .caption(facts.clone())
                            .trailing(crate::design::caption(when.clone()))
                            .name(format!("Open agent, {ran_on}"))
                            .description(description)
                            .on_press(Action::OpenRun(run.agent));
                        // The exact time of a run (and why slots are full, if
                        // interrupted runs hold them) is a hover away.
                        let tip = match (at.map(|at| calendar.full(at)), slot_note) {
                            (Some(full), Some(note)) => Some(format!("{full}\n{note}")),
                            (Some(full), None) => Some(full),
                            (None, Some(note)) => Some(note),
                            (None, None) => None,
                        };
                        let entry: Element<'_, Action> = match tip {
                            Some(tip) => crate::interaction::tooltip(entry, tip),
                            None => entry.into(),
                        };
                        let Some(note) = &run.unlisted else {
                            return entry;
                        };
                        widget::column::with_children(vec![
                            entry,
                            widget::container(crate::design::caption(note.as_str()))
                                .class(crate::design::transparent())
                                .padding([0.0, crate::design::list::INSET])
                                .into(),
                        ])
                        .into()
                    })
                    .collect::<Vec<_>>(),
            )
            .spacing(space::XXS)
            .into(),
        };
        fact("Recent runs", rows)
    }

    fn draft_view<'a>(&'a self, draft: &'a Draft, users: &Followers) -> Element<'a, Action> {
        use crate::launch_form::section;
        let mut command = widget::column::with_children(vec![
            input("Name", &draft.name, Field::Name, Some(name_id())),
            input(
                "Description (optional)",
                &draft.description,
                Field::Description,
                None,
            ),
            crate::design::caption("Runs on").into(),
            crate::ui_controls::field::select(
                ACCEPTS.to_vec(),
                Some(draft.accepts),
                Action::Accepts,
            )
            .name("Runs on")
            .into(),
            crate::ui_controls::field::checkbox(draft.asks)
                .label("Asks for a few words when run")
                .on_toggle(Action::AsksForInput)
                .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if draft.asks {
            command = command.push(input(
                "What it asks for, such as \"Focus\"",
                &draft.input_label,
                Field::InputLabel,
                None,
            ));
        }
        let hidden = crate::hidden_text::reveal(&draft.prompt.text()).is_some();
        command = command
            .push(crate::design::caption("Instructions"))
            .push(
                crate::ui_controls::field::editor("Command instructions", &draft.prompt)
                    .on_action(Action::Prompt)
                    .height(200),
            )
            .push(crate::design::caption(draft.placeholders()))
            .push_maybe(hidden.then(|| {
                crate::design::caption(
                    "These instructions contain characters that don't show. The command's page writes them out once it is saved.",
                )
                .class(cosmic::theme::Text::Custom(crate::design::warning_text))
            }))
            .push_maybe(
                draft
                    .base
                    .and_then(|_| users.follow())
                    .map(crate::design::caption),
            );

        let offered = |current: usize| {
            (0..PROVIDERS.len())
                .filter(|index| *index == current || !self.turned_off.contains(&PROVIDERS[*index]))
                .collect::<Vec<_>>()
        };
        let mut providers = widget::column::with_capacity(draft.variants.len() + 4)
            .spacing(space::M)
            .width(Length::Fill);
        let count = draft.variants.len();
        for (index, variant) in draft.variants.iter().enumerate() {
            let choices = offered(variant.provider);
            let provider = variant.provider();
            let models = self.models.shared(provider, &draft.accounts(provider));
            let mut controls = vec![
                widget::container(
                    crate::ui_controls::field::select(
                        choices
                            .iter()
                            .map(|choice| PROVIDERS[*choice].label())
                            .collect::<Vec<_>>(),
                        choices
                            .iter()
                            .position(|choice| *choice == variant.provider),
                        {
                            let choices = choices.clone();
                            move |choice| Action::VariantProvider(index, choices[choice])
                        },
                    )
                    .name("Agent"),
                )
                .width(Length::Fill)
                .into(),
            ];
            if index > 0 {
                controls.push(
                    crate::ui_controls::icon_button(
                        crate::ui_controls::Icon::ChevronUp,
                        "Prefer this agent",
                    )
                    .on_press(Action::RaiseVariant(index))
                    .into(),
                );
            }
            if count > 1 {
                controls.push(
                    crate::ui_controls::icon_button(
                        crate::ui_controls::Icon::Close,
                        "Remove this agent",
                    )
                    .on_press(Action::RemoveVariant(index))
                    .into(),
                );
            }
            let mut block = widget::column::with_children(vec![
                widget::row::with_children(controls)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .into(),
                variant.launch.model_picker(
                    &models,
                    move |id| self.models.label(provider, id),
                    move |choice| Action::VariantModel(index, choice),
                    move |value| Action::VariantModelId(index, value),
                ),
            ])
            .push_maybe(
                variant
                    .launch
                    .effort_picker(&models, move |effort| Action::VariantEffort(index, effort)),
            )
            .spacing(space::S);
            let permissions = draft.permission_choices(variant);
            // An agent without permissions to choose has only its default.
            if permissions.len() > 1 {
                let chosen = permissions
                    .iter()
                    .position(|mode| *mode == variant.permission);
                let labels = permissions
                    .iter()
                    .map(|mode| permission_label(provider, optional(mode).as_deref()).to_owned())
                    .collect::<Vec<_>>();
                block = block.push(
                    widget::column::with_children(vec![
                        crate::design::caption("Permissions").into(),
                        crate::ui_controls::field::select(labels, chosen, move |choice| {
                            Action::VariantPermission(index, permissions[choice].clone())
                        })
                        .name("Permissions")
                        .into(),
                        crate::design::caption(format!(
                            "{}.",
                            permission_allows(provider, optional(&variant.permission).as_deref())
                        ))
                        .into(),
                    ])
                    .spacing(space::XS),
                );
            }
            providers = providers.push(block);
            if index + 1 < count {
                providers = providers.push(crate::design::horizontal_rule());
            }
        }
        let used: BTreeSet<_> = draft.variants.iter().map(|v| v.provider).collect();
        let mut more = vec![
            crate::ui_controls::button::secondary("Add an agent")
                .on_press_maybe((used.len() < PROVIDERS.len()).then_some(Action::AddVariant))
                .into(),
        ];
        if count > 1 {
            more.insert(
                0,
                crate::design::caption("The first agent with an account that can run it is used.")
                    .width(Length::Fill)
                    .into(),
            );
        }
        providers = providers.push(
            widget::row::with_children(more)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .wrap(),
        );
        providers = providers
            .push(crate::design::horizontal_rule())
            .push(crate::design::caption("Accounts"))
            .push(
                crate::ui_controls::field::select(
                    vec![crate::automation_ui::AUTO, "Only the accounts I choose"],
                    Some(usize::from(!draft.automatic)),
                    |choice| Action::Automatic(choice == 0),
                )
                .name("Accounts"),
            );
        if draft.automatic {
            providers = providers.push(crate::design::caption(
                "Each run uses whichever allowed account has the most usage to spare.",
            ));
        } else {
            let providers_used: BTreeSet<Provider> =
                draft.variants.iter().map(VariantDraft::provider).collect();
            let mut any = false;
            for account in &self.accounts {
                let pinned = draft.pinned.contains(&account.id);
                if !pinned && !providers_used.contains(&account.provider) {
                    continue;
                }
                any = true;
                let id = account.id.clone();
                providers = providers.push(
                    crate::ui_controls::field::checkbox(pinned)
                        .label(match account.provider {
                            // Its one account is named after it already.
                            Provider::Omp => account.label.clone(),
                            provider => format!("{} · {}", provider.label(), account.label),
                        })
                        .on_toggle(move |on| Action::PinAccount(id.clone(), on)),
                );
            }
            for id in &draft.pinned {
                if self.accounts.iter().any(|account| account.id == *id) {
                    continue;
                }
                any = true;
                let id = id.clone();
                providers = providers.push(
                    crate::ui_controls::field::checkbox(true)
                        .label(format!("{} (not signed in here)", account_label(&[], &id)))
                        .on_toggle(move |on| Action::PinAccount(id.clone(), on)),
                );
            }
            if !any {
                providers = providers.push(crate::design::caption(
                    "No accounts for these agents. Sign in from Accounts.",
                ));
            }
        }
        let session = widget::column::with_children(vec![
            crate::ui_controls::field::select(
                vec!["Open as a pane in its project", "Run in the background"],
                Some(usize::from(draft.background)),
                |choice| Action::Background(choice == 1),
            )
            .name("How it runs")
            .into(),
            crate::design::caption(if draft.background {
                "You're notified when it finishes; open it from the notification."
            } else {
                "Runs in the background instead while no cagents window is open."
            })
            .into(),
        ])
        .spacing(space::S);
        let command = section("What the agent should do", "", command.into());
        let providers = section("Agents and accounts", "", providers.into());
        let session = section("How it runs", "", session.into());
        widget::column::with_children(vec![command, providers, session])
            .spacing(space::L)
            .width(Length::Fill)
            .into()
    }

    /// What an edit asks once its command was saved elsewhere, pinned as
    /// [`Self::discard_bar`] is. Its button is not where Save command is, so a
    /// second press there replaces nothing unasked.
    fn changed_bar(&self) -> Option<Element<'_, Action>> {
        self.draft.as_ref()?.changed?;
        Some(
            widget::container(
                widget::row::with_children(vec![
                    crate::design::body(
                        "This command was changed elsewhere since you opened it. Cancel to see those changes, or replace them with yours.",
                    )
                    .width(Length::Fill)
                    .into(),
                    crate::ui_controls::button::destructive("Replace with mine")
                        .on_press_maybe((!self.busy()).then_some(Action::SaveOver))
                        .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            )
            .padding([space::S, space::M])
            .width(Length::Fill)
            .class(crate::design::surface(
                Some(crate::design::raised),
                [crate::design::RADIUS_M; 4],
                false,
            ))
            .into(),
        )
    }

    /// The question a changed draft asks before it is left, pinned above the
    /// editor so it shows wherever the editor is scrolled.
    fn discard_bar(&self) -> Option<Element<'_, Action>> {
        self.discarding.as_ref()?;
        Some(
            widget::container(
                widget::row::with_children(vec![
                    crate::design::body("Discard your changes to this command?")
                        .width(Length::Fill)
                        .into(),
                    crate::ui_controls::button::secondary("Keep editing")
                        .id(keep_editing_id())
                        .on_press(Action::KeepDraft)
                        .into(),
                    crate::ui_controls::button::destructive("Discard")
                        .on_press(Action::DiscardDraft)
                        .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            )
            .padding([space::S, space::M])
            .width(Length::Fill)
            .class(crate::design::surface(
                Some(crate::design::raised),
                [crate::design::RADIUS_M; 4],
                false,
            ))
            .into(),
        )
    }
}

fn instructions(prompt: &str) -> Element<'_, Action> {
    // An agent may have written them.
    let shown = crate::hidden_text::reveal(prompt);
    let note = shown.is_some().then(|| {
        crate::design::caption(crate::hidden_text::NOTE)
            .class(cosmic::theme::Text::Custom(crate::design::warning_text))
    });
    let prompt = shown.map_or(Cow::Borrowed(prompt), Cow::Owned);
    let prompt = widget::container(crate::design::body(prompt).font(cosmic::iced::Font::MONOSPACE))
        .padding(space::M)
        .width(Length::Fill)
        .class(crate::design::surface(
            Some(crate::design::raised),
            [crate::design::RADIUS_M; 4],
            false,
        ));
    widget::column::with_capacity(2)
        .push_maybe(note)
        .push(prompt)
        .spacing(space::S)
        .into()
}

fn input<'a>(
    label: &'static str,
    value: &'a str,
    field: Field,
    id: Option<widget::Id>,
) -> Element<'a, Action> {
    let mut input = crate::ui_controls::field::text(label, value)
        .on_input(move |value| Action::Field(field, value));
    if let Some(id) = id {
        input = input.id(id);
    }
    widget::column::with_children(vec![crate::design::caption(label).into(), input.into()])
        .spacing(space::XS)
        .into()
}

#[cfg(test)]
mod tests;
