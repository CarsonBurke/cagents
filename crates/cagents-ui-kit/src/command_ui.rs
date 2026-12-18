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
    automation_ui::{AccountChoice, Section},
    commands::{
        Accepts, Accounts, Change, Command, CreatedBy, Definition, Proposal, ProposalState,
        ProposalSummary, Request, Response, RoutingDecision, RoutingReason, RunSummary, Session,
        Summary, Variant,
    },
    design::space,
    launch_form::{ModelChoice, ModelSelection, Models, PROVIDERS},
    ui_controls::Calendar,
};
use cosmic::{
    Element,
    iced::{Alignment, Length, widget::text_editor},
    widget,
};
use std::collections::BTreeSet;
use uuid::Uuid;

/// From this width the list sits beside the open command.
const SIDE_BY_SIDE_WIDTH: f32 = 700.0;
const LIST_WIDTH: f32 = 260.0;
/// Narrower than this, the header's primary command is drawn as an icon.
const COMPACT_HEADER_WIDTH: f32 = 440.0;
/// The runs a command's page lists.
const HISTORY: u32 = 10;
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
    /// Shows another of the pane's views, which the application draws.
    Show(Section),
    /// Returns to the list, closing what is open beside it.
    Browse,
    Reload,
    Select(Uuid),
    SelectProposal(Uuid),
    New,
    Edit,
    CancelEdit,
    KeepDraft,
    DiscardDraft,
    Save,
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
    ToggleAdvanced,
    Automatic(bool),
    PinAccount(AccountId, bool),
    Background(bool),
    ToggleInstructions,
    Run,
    Remove,
    ConfirmRemove,
    CancelRemove,
    Approve,
    Decline,
    Received {
        sequence: u64,
        result: std::sync::Arc<Result<Response, String>>,
    },
}

impl Action {
    /// A reply, which changes no choice the reader made.
    pub fn background(&self) -> bool {
        matches!(self, Self::Received { .. })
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
    /// Shows another of the pane's views, which the application draws.
    Show(Section),
    /// Reads the command list again after a failed read.
    Reload,
    Focus(widget::Id),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Show,
    History,
    Proposal,
    Save,
    Remove,
    Resolve(bool),
}

impl Pending {
    /// A change the reader asked for, which holds the controls until it
    /// settles.
    fn changes(self) -> bool {
        matches!(self, Self::Save | Self::Remove | Self::Resolve(_))
    }
}

#[derive(Debug, Default)]
enum Open {
    #[default]
    Nothing,
    Reading(Uuid),
    Command(Box<Command>),
    ReadingProposal(Uuid),
    Proposal(Box<Proposal>),
}

#[derive(Debug, Default)]
enum History {
    #[default]
    Unread,
    Read(Vec<RunSummary>),
    Failed(String),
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
    advanced: bool,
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
            advanced: false,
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
            draft.advanced = draft
                .variants
                .iter()
                .any(|variant| !variant.permission.is_empty());
            (draft.automatic, draft.pinned) = match &definition.accounts {
                Accounts::Auto => (true, Vec::new()),
                Accounts::Pinned(accounts) => (false, accounts.clone()),
            };
            draft.background = definition.session == Session::Background;
        }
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

    /// The definition as entered, checked as far as this window can; the
    /// daemon checks it all again when saving.
    fn definition(&self, models: &Models) -> Result<Definition, String> {
        let name = self.name.trim();
        if name.is_empty() {
            return Err("Name the command".into());
        }
        if self.variants.is_empty() {
            return Err("Add a provider to run the command with".into());
        }
        let mut variants = Vec::with_capacity(self.variants.len());
        for variant in &self.variants {
            let provider = variant.provider();
            variant.launch.check(provider, models)?;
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
            return Err("Choose at least one account, or let it choose automatically".into());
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

    /// The placeholders the instructions can use with what the command takes.
    fn placeholders(&self) -> String {
        let mut names = Vec::new();
        match self.accepts() {
            Accepts::PullRequest => names.extend(["{{pr.url}}", "{{pr.number}}"]),
            Accepts::Issue => names.extend(["{{issue.url}}", "{{issue.number}}"]),
            Accepts::Nothing => {}
        }
        names.extend(["{{repo}}", "{{project}}"]);
        if self.asks {
            names.push("{{input}}");
        }
        let (last, rest) = names.split_last().expect("always two");
        let mut hint = format!("You can use {} and {last}.", rest.join(", "));
        if self.asks {
            hint.push_str(" Put {{input}} where what you type at run time goes.");
        }
        if self.accepts() != Accepts::Nothing {
            hint.push_str(
                " The pull request or issue's title, description and branch are added for the agent.",
            );
        }
        hint
    }
}

#[derive(Default)]
pub struct State {
    rows: Vec<Summary>,
    catalog: Catalog,
    proposals: Vec<ProposalSummary>,
    open: Open,
    history: History,
    draft: Option<Draft>,
    /// Where the reader asked to go from a changed draft, held while the
    /// pane asks whether to discard it, and taken there on Discard.
    discarding: Option<Box<Action>>,
    removing: bool,
    show_instructions: bool,
    pending: Option<(u64, Pending)>,
    sequence: u64,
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

    /// The window's copy of the command list changed. An open command the
    /// list no longer has, or has at another revision, is read again so the
    /// page never shows a definition other than the one that runs.
    pub fn set_catalog(&mut self, rows: &[Summary], catalog: Catalog) -> Option<Effect> {
        self.rows = rows.to_vec();
        self.catalog = catalog;
        if self.catalog != Catalog::Read {
            return None;
        }
        let Open::Command(command) = &self.open else {
            return None;
        };
        // A change of the reader's own in flight settles what is open; an
        // edit in progress saves against what it read, and is told if that
        // changed.
        if self.busy() || self.draft.is_some() {
            return None;
        }
        match rows.iter().find(|row| row.id == command.id) {
            Some(row) if row.revision == command.revision => None,
            Some(row) => {
                let id = row.id;
                self.request(Pending::Show, Request::Show { id })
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
        if let Open::Proposal(open) = &self.open
            && !proposals.iter().any(|proposal| proposal.id == open.id)
            && self.pending.is_none_or(|(_, pending)| !pending.changes())
        {
            self.open = Open::Nothing;
            self.notice = Some("That request was answered elsewhere.".into());
        }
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
        self.sequence += 1;
        self.pending = Some((self.sequence, pending));
        Some(Effect::Request {
            sequence: self.sequence,
            request: Box::new(request),
        })
    }

    /// A run of `command` started: its page, if open, lists it.
    pub fn ran(&mut self, command: Uuid) -> Option<Effect> {
        let Open::Command(open) = &self.open else {
            return None;
        };
        if open.id != command || self.pending.is_some() {
            return None;
        }
        self.request(
            Pending::History,
            Request::History {
                command,
                before: None,
                limit: HISTORY,
            },
        )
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

    /// Whether the window's close waits for this pane: a save in flight, or
    /// a changed draft to save or discard.
    pub fn draft_close_blocker(&self) -> Option<&'static str> {
        if self.draft.is_some() && matches!(self.pending, Some((_, Pending::Save))) {
            Some("Wait for the command save to finish.")
        } else if self.draft.as_ref().is_some_and(Draft::dirty) {
            Some("The command has unsaved changes. Save your changes or discard them.")
        } else {
            None
        }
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

    /// Opens a command's page, as the palette's Edit does.
    pub fn select(&mut self, id: Uuid) -> Option<Effect> {
        self.update(Action::Select(id))
    }

    /// Opens a new command's editor, as the palette's New command does.
    pub fn start_new(&mut self) -> Option<Effect> {
        self.update(Action::New)
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        if !action.background() {
            self.notice = None;
            if !matches!(action, Action::Field(..) | Action::Prompt(_)) {
                self.error = None;
            }
        }
        if self.busy() && !action.background() && !matches!(action, Action::Show(_)) {
            return None;
        }
        match action {
            Action::Show(section) => Some(Effect::Show(section)),
            Action::Reload => Some(Effect::Reload),
            Action::Browse => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.draft = None;
                self.open = Open::Nothing;
                self.pending = None;
                None
            }
            Action::Select(id) => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.draft = None;
                self.removing = false;
                self.show_instructions = false;
                self.history = History::Unread;
                self.open = Open::Reading(id);
                self.request(Pending::Show, Request::Show { id })
            }
            Action::SelectProposal(id) => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.draft = None;
                self.removing = false;
                self.open = Open::ReadingProposal(id);
                self.request(Pending::Proposal, Request::Proposal { id })
            }
            Action::New => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.draft = Some(Draft::new(None, &self.turned_off));
                self.removing = false;
                Some(Effect::Focus(name_id()))
            }
            Action::Edit => {
                let Open::Command(command) = &self.open else {
                    return None;
                };
                self.draft = Some(Draft::new(Some(command), &self.turned_off));
                self.removing = false;
                Some(Effect::Focus(name_id()))
            }
            Action::CancelEdit => {
                if let Some(ask) = self.ask_before_leaving(&action) {
                    return ask;
                }
                self.draft = None;
                None
            }
            Action::KeepDraft => {
                self.discarding = None;
                Some(Effect::Focus(name_id()))
            }
            Action::DiscardDraft => {
                self.draft = None;
                // Then where the reader was going.
                let next = self.discarding.take()?;
                self.update(*next)
            }
            Action::Save => {
                let draft = self.draft.as_mut()?;
                let definition = match draft.definition(&self.models) {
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
            Action::Remove => {
                self.removing = matches!(self.open, Open::Command(_));
                self.removing.then(|| Effect::Focus(remove_cancel_id()))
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
            Action::Approve | Action::Decline => {
                let Open::Proposal(proposal) = &self.open else {
                    return None;
                };
                let approved = matches!(action, Action::Approve);
                let request = Request::ResolveProposal {
                    id: proposal.id,
                    revision: proposal.revision,
                    approved,
                };
                self.request(Pending::Resolve(approved), request)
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
                if let Some(variant) = draft.variants.get_mut(index) {
                    let provider = variant.provider();
                    variant.launch.choose(choice, provider, models);
                }
            }
            Action::VariantModelId(index, model) => {
                if let Some(variant) = draft.variants.get_mut(index) {
                    variant.launch.model = model;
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
            Action::ToggleAdvanced => draft.advanced = !draft.advanced,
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
        let response = match result {
            Ok(Response::Refused(error)) => {
                let message = error.to_string();
                match pending {
                    Pending::Show if matches!(self.open, Open::Reading(_)) => {
                        self.open = Open::Nothing;
                        self.error = Some(message);
                    }
                    Pending::Proposal => {
                        self.open = Open::Nothing;
                        self.error = Some(message);
                    }
                    Pending::History => self.history = History::Failed(message),
                    _ => self.error = Some(message),
                }
                return None;
            }
            Ok(response) => response,
            Err(error) => {
                match pending {
                    Pending::History => self.history = History::Failed(error.clone()),
                    Pending::Show | Pending::Proposal => {
                        if matches!(self.open, Open::Reading(_) | Open::ReadingProposal(_)) {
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
            (Pending::Show, Response::Command(command)) => {
                let id = command.id;
                let reread = matches!(&self.open, Open::Command(open) if open.id == id);
                self.open = Open::Command(command.clone());
                if reread && matches!(self.history, History::Read(_)) {
                    return None;
                }
                self.request(
                    Pending::History,
                    Request::History {
                        command: id,
                        before: None,
                        limit: HISTORY,
                    },
                )
            }
            (Pending::History, Response::History(runs)) => {
                self.history = History::Read(runs.clone());
                None
            }
            (Pending::Proposal, Response::Proposal(proposal)) => {
                self.open = Open::Proposal(proposal.clone());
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
                let id = command.id;
                self.open = Open::Command(command.clone());
                self.request(
                    Pending::History,
                    Request::History {
                        command: id,
                        before: None,
                        limit: HISTORY,
                    },
                )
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
            (Pending::Resolve(approved), Response::Proposal(proposal)) => {
                self.proposals
                    .retain(|candidate| candidate.id != proposal.id);
                match &proposal.state {
                    ProposalState::Approved { command, .. } if approved => {
                        self.notice = Some("Approved and saved.".into());
                        self.open = Open::Reading(*command);
                        self.history = History::Unread;
                        self.request(Pending::Show, Request::Show { id: *command })
                    }
                    _ => {
                        self.open = Open::Nothing;
                        self.notice = Some("Request declined.".into());
                        None
                    }
                }
            }
            _ => {
                self.error = Some("The daemon answered with something unexpected.".into());
                None
            }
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

pub fn name_id() -> widget::Id {
    widget::Id::new("commands.draft.name")
}
fn remove_id() -> widget::Id {
    widget::Id::new("commands.remove")
}
fn keep_editing_id() -> widget::Id {
    widget::Id::new("commands.discard.keep")
}
fn remove_cancel_id() -> widget::Id {
    widget::Id::new("commands.remove.cancel")
}

/// What a command runs on, as its page and the palette name it.
pub const fn accepts_label(accepts: Accepts) -> &'static str {
    match accepts {
        Accepts::Nothing => "The selected project",
        Accepts::PullRequest => "A pull request",
        Accepts::Issue => "An issue",
    }
}

/// How the run's account was chosen, in a reader's words.
pub fn routing_reason(reason: &RoutingReason) -> String {
    match reason {
        RoutingReason::SelectedAccount => "the default account for this project".into(),
        RoutingReason::PaceSurplus {
            remaining_basis_points,
            window_remaining_basis_points,
            ..
        } => format!(
            "most usage to spare: {}% left with {}% of its window to go",
            remaining_basis_points / 100,
            window_remaining_basis_points / 100
        ),
        RoutingReason::MissingUsage { .. } => "no usage reported yet to compare".into(),
        RoutingReason::UserOverride => "chosen for this run".into(),
        RoutingReason::Capacity {
            remaining_basis_points,
            committed_basis_points,
            risk_basis_points,
            risk_window,
            safe,
            ..
        } => {
            let percent = |basis_points: &u16| (basis_points + 50) / 100;
            let mut reason = if *safe {
                format!(
                    "most allowance likely to go unused: {}% left",
                    percent(remaining_basis_points)
                )
            } else {
                format!(
                    "every account may run out; this one stalls the least work: {}% left",
                    percent(remaining_basis_points)
                )
            };
            if *committed_basis_points >= 50 {
                reason.push_str(&format!(
                    ", about {}% expected for work in progress",
                    percent(committed_basis_points)
                ));
            }
            if !*safe {
                reason.push_str(&format!(
                    ", {}% likely to run out before {} resets",
                    percent(risk_basis_points),
                    risk_window.allowance()
                ));
            }
            reason
        }
    }
}

/// Where a run went and why, as `Claude · Work — most usage to spare …`.
pub fn routing_line(decision: &RoutingDecision, account: &str) -> String {
    let mut line = format!("{} · {account}", decision.provider.label());
    if let Some(model) = &decision.model {
        line.push_str(" · ");
        line.push_str(model);
    }
    format!("{line} — {}", routing_reason(&decision.reason))
}

/// An account as the reader named it. One this window does not list is named
/// by its provider alone: its ID is the installation's, not the reader's.
pub fn account_label(accounts: &[AccountChoice], id: &AccountId) -> String {
    if let Some(account) = accounts.iter().find(|account| account.id == *id) {
        return account.label.clone();
    }
    let (provider, key) = id.as_str().split_once('/').unwrap_or_default();
    let provider = Provider::ALL
        .iter()
        .find(|candidate| candidate.executable() == provider);
    match (provider, key) {
        (Some(provider), "system") => format!("{} signed-in account", provider.label()),
        (Some(provider), _) => format!("another {} account", provider.label()),
        (None, _) => "another account".into(),
    }
}

fn run_state(state: crate::agent_execution::State) -> &'static str {
    use crate::agent_execution::State;
    match state {
        State::Accepted => "Starting",
        State::Running => "Running",
        State::Waiting => "Waiting for input",
        State::Succeeded => "Finished",
        State::Failed => "Failed",
        State::Cancelled => "Cancelled",
        // Its effects may have happened: it was not simply cut short.
        State::Interrupted => "Outcome unknown",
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

fn row_button<'a>(
    title: String,
    detail: String,
    selected: bool,
    action: Action,
    enabled: bool,
) -> Element<'a, Action> {
    let mut content = vec![crate::design::body(title.clone()).into()];
    if !detail.is_empty() {
        content.push(
            crate::design::caption(detail)
                .wrapping(cosmic::iced::widget::text::Wrapping::None)
                .into(),
        );
    }
    widget::button::custom(widget::column::with_children(content).spacing(space::XXS))
        .name(title)
        .padding([space::S, space::M])
        .class(crate::sidebar::sidebar_button_style(selected))
        .width(Length::Fill)
        .on_press_maybe(enabled.then_some(action))
        .into()
}

impl State {
    pub fn view(&self) -> Element<'_, Action> {
        widget::responsive(|size| self.view_layout(size)).into()
    }

    /// The pane's view switcher, with Commands selected. Leaving for another
    /// view stays available while a request is in flight.
    fn view_tabs(&self) -> Vec<crate::ui_controls::ViewTab<'static, Action>> {
        crate::automation_ui::section_tabs(
            Section::Commands,
            self.proposals.len(),
            self.is_open().then_some(Action::Browse),
            false,
            Action::Show,
        )
    }

    fn is_open(&self) -> bool {
        self.draft.is_some() || !matches!(self.open, Open::Nothing)
    }

    fn header(&self, width: f32) -> Element<'_, Action> {
        let compact = width < COMPACT_HEADER_WIDTH;
        let busy = self.busy();
        let new = (!busy && self.draft.is_none()).then_some(Action::New);
        let button: Element<'_, Action> = if compact {
            crate::ui_controls::icon_button(crate::ui_controls::Icon::Plus, "New command")
                .on_press_maybe(new)
                .into()
        } else {
            crate::ui_controls::button::primary("New command")
                .on_press_maybe(new)
                .into()
        };
        // Tabs that need the room keep it: the controls move beneath.
        let mut toolbar = crate::ui_controls::pane_toolbar(crate::ui_controls::nested_view_tabs(
            self.view_tabs(),
            compact,
        ))
        .spacing(space::S)
        .line_spacing(space::XS)
        .line_height(crate::design::PRIMARY_CONTROL_SIZE);
        if busy {
            toolbar = toolbar.push(crate::ui_controls::activity_spinner(
                14.0,
                crate::design::muted_color,
            ));
        }
        widget::container(toolbar.push(button))
            .padding([space::S, space::L])
            .width(Length::Fill)
            .into()
    }

    fn view_layout(&self, size: cosmic::iced::Size) -> Element<'_, Action> {
        let side_by_side = size.width >= SIDE_BY_SIDE_WIDTH;
        let body: Element<'_, Action> = if self.draft.is_some() {
            // The editor takes the whole pane: it has two columns of its own.
            self.detail(size.width)
        } else if side_by_side {
            widget::row::with_children(vec![
                widget::container(self.list())
                    .width(Length::Fixed(LIST_WIDTH))
                    .height(Length::Fill)
                    .into(),
                crate::design::vertical_rule(),
                widget::container(self.detail(size.width - LIST_WIDTH))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            ])
            .into()
        } else if self.is_open() {
            self.detail(size.width)
        } else {
            self.list()
        };
        let mut column = widget::column::with_capacity(5)
            .push(self.header(size.width))
            .push(crate::design::horizontal_rule());
        if let Some(bar) = self.discard_bar() {
            column = column.push(bar).push(crate::design::horizontal_rule());
        }
        column
            .push(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn list(&self) -> Element<'_, Action> {
        let busy = self.busy();
        let mut column = widget::column::with_capacity(self.rows.len() + 6).spacing(space::XXS);
        if !self.proposals.is_empty() {
            column = column.push(
                widget::container(crate::design::caption("Waiting for approval")).padding([
                    space::S,
                    space::M,
                    space::XXS,
                    space::M,
                ]),
            );
            for proposal in &self.proposals {
                let selected = matches!(&self.open, Open::Proposal(open) if open.id == proposal.id)
                    || matches!(&self.open, Open::ReadingProposal(id) if *id == proposal.id);
                let detail = match proposal.change {
                    Change::Create => "An agent asked to save this command".to_owned(),
                    Change::Edit { command, .. } => {
                        match self.rows.iter().find(|row| row.id == command) {
                            Some(row) => format!("An agent asked to change {}", row.name),
                            None => "An agent asked to change a command".to_owned(),
                        }
                    }
                };
                column = column.push(row_button(
                    proposal.name.clone(),
                    detail,
                    selected,
                    Action::SelectProposal(proposal.id),
                    !busy,
                ));
            }
            column = column.push(
                widget::container(crate::design::caption("Commands")).padding([
                    space::S,
                    space::M,
                    space::XXS,
                    space::M,
                ]),
            );
        }
        if self.rows.is_empty() {
            let empty: Element<'_, Action> = match &self.catalog {
                Catalog::Reading => crate::design::caption("Loading commands…").into(),
                Catalog::Failed(error) => widget::column::with_children(vec![
                    error_text(format!("Commands couldn't be loaded. {error}")),
                    crate::ui_controls::button::secondary("Try again")
                        .on_press(Action::Reload)
                        .into(),
                ])
                .spacing(space::S)
                .into(),
                Catalog::Read => widget::column::with_children(vec![
                    crate::design::body("No commands yet").into(),
                    crate::design::caption(
                        "Save instructions you give agents often, then run them from the palette with a pull request, an issue or a few words of input.",
                    )
                    .into(),
                ])
                .spacing(space::XS)
                .into(),
            };
            column = column.push(widget::container(empty).padding(space::M));
        }
        let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
        for row in &self.rows {
            let selected = matches!(&self.open, Open::Command(open) if open.id == row.id)
                || matches!(&self.open, Open::Reading(id) if *id == row.id);
            let mut detail = if row.description.is_empty() {
                accepts_label(row.accepts).to_owned()
            } else {
                row.description.clone()
            };
            if let Some(at) = row.last_run_at {
                detail = format!("{detail} · ran {}", crate::work_ui::ago(now, at));
            }
            column = column.push(row_button(
                row.name.clone(),
                detail,
                selected,
                Action::Select(row.id),
                !busy,
            ));
        }
        widget::scrollable(widget::container(column).padding(space::S))
            .height(Length::Fill)
            .into()
    }

    fn detail(&self, width: f32) -> Element<'_, Action> {
        let mut column = widget::column::with_capacity(4).spacing(space::L);
        if let Some(notice) = &self.notice {
            column = column.push(
                crate::design::body(notice)
                    .class(cosmic::theme::Text::Custom(crate::design::success_text)),
            );
        }
        if let Some(error) = &self.error {
            column = column.push(error_text(error));
        }
        let content: Element<'_, Action> = if let Some(draft) = &self.draft {
            self.draft_view(draft, width)
        } else {
            match &self.open {
                Open::Nothing if width < SIDE_BY_SIDE_WIDTH => return self.list(),
                Open::Nothing => crate::design::caption(if self.rows.is_empty() {
                    "Commands you create appear here."
                } else {
                    "Choose a command to see how it runs."
                })
                .into(),
                Open::Reading(_) | Open::ReadingProposal(_) => {
                    crate::design::caption("Loading…").into()
                }
                Open::Command(command) => self.command_view(command, width),
                Open::Proposal(proposal) => self.proposal_view(proposal),
            }
        };
        let mut page = column.push(content);
        if width < SIDE_BY_SIDE_WIDTH && self.draft.is_none() {
            page = widget::column::with_children(vec![
                crate::ui_controls::button::quiet("Commands")
                    .icon(crate::ui_controls::Icon::ChevronLeft)
                    .name("Back to commands")
                    .on_press(Action::Browse)
                    .into(),
                page.into(),
            ])
            .spacing(space::S);
        }
        widget::scrollable(
            widget::container(page)
                .padding(space::L)
                .max_width(1040)
                .width(Length::Fill),
        )
        .height(Length::Fill)
        .into()
    }

    fn definition_facts<'a>(&'a self, definition: &'a Definition) -> Element<'a, Action> {
        let mut providers =
            widget::column::with_capacity(definition.variants.len()).spacing(space::XXS);
        for (index, variant) in definition.variants.iter().enumerate() {
            let mut line = format!("{}. {}", index + 1, variant.provider.label());
            if let Some(model) = &variant.model {
                line.push_str(" · ");
                line.push_str(model);
            }
            if let Some(effort) = &variant.reasoning_effort {
                line.push_str(" · ");
                line.push_str(effort);
                line.push_str(" effort");
            }
            if let Some(mode) = &variant.permission_mode {
                line.push_str(" · ");
                line.push_str(mode);
            }
            providers = providers.push(crate::design::body(line));
        }
        let accounts: Element<'_, Action> = match &definition.accounts {
            Accounts::Auto => widget::column::with_children(vec![
                crate::design::body("Automatic").into(),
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
                "Providers, in order of preference"
            } else {
                "Provider"
            },
            providers.into(),
        ));
        facts.push(fact("Accounts", accounts));
        facts.push(fact(
            "Session",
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

    fn command_view<'a>(&'a self, command: &'a Command, width: f32) -> Element<'a, Action> {
        let busy = self.busy();
        let definition = &command.definition;
        let mut column = widget::column::with_capacity(8).spacing(space::L);
        let mut heading = vec![crate::design::title(&definition.name).into()];
        if !definition.description.is_empty() {
            heading.push(crate::design::body(&definition.description).into());
        }
        if let CreatedBy::Agent { name, .. } = &command.created_by {
            heading.push(
                crate::design::caption(format!("Created by {name}, with your approval")).into(),
            );
        }
        column = column.push(widget::column::with_children(heading).spacing(space::XS));
        if self.removing {
            column = column.push(
                widget::container(
                    widget::column::with_children(vec![
                        crate::design::body(format!(
                            "Remove {}? Runs already started keep going, and their history stays.",
                            definition.name
                        ))
                        .into(),
                        widget::row::with_children(vec![
                            crate::ui_controls::button::secondary("Cancel")
                                .id(remove_cancel_id())
                                .on_press_maybe((!busy).then_some(Action::CancelRemove))
                                .into(),
                            crate::ui_controls::button::destructive("Remove command")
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
        } else {
            column = column.push(
                widget::row::with_children(vec![
                    crate::ui_controls::button::primary("Run")
                        .on_press_maybe((!busy).then_some(Action::Run))
                        .into(),
                    crate::ui_controls::button::secondary("Edit")
                        .on_press_maybe((!busy).then_some(Action::Edit))
                        .into(),
                    crate::ui_controls::button::secondary("Remove")
                        .id(remove_id())
                        .on_press_maybe((!busy).then_some(Action::Remove))
                        .into(),
                ])
                .spacing(space::S)
                .wrap(),
            );
        }
        let facts = self.definition_facts(definition);
        let history = self.history_view();
        column = if width >= 820.0 {
            column.push(
                widget::row::with_children(vec![
                    widget::container(facts)
                        .width(Length::FillPortion(1))
                        .into(),
                    widget::container(history)
                        .width(Length::FillPortion(1))
                        .into(),
                ])
                .spacing(space::L),
            )
        } else {
            column.push(facts).push(history)
        };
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
            History::Failed(error) => error_text(format!("Runs couldn't be loaded. {error}")),
            History::Read(runs) if runs.is_empty() => crate::design::caption("Not run yet.").into(),
            History::Read(runs) => widget::column::with_children(
                runs.iter()
                    .map(|run| {
                        let at = crate::ui_controls::recorded_ms(run.accepted_ms);
                        let when =
                            at.map_or_else(|| "Unknown time".into(), |at| calendar.recent(at).text);
                        let mut line = format!("{when} · {}", run_state(run.state));
                        if let Some(subject) = &run.subject {
                            line = format!("{line} · {}", subject_label(subject));
                        }
                        let routed = run.routing.as_ref().map(|routing| {
                            format!(
                                "{} · {}",
                                routing.provider.label(),
                                account_label(&self.accounts, &routing.account)
                            )
                        });
                        let mut entry = vec![crate::design::body(line).into()];
                        if let Some(routed) = routed {
                            entry.push(crate::design::caption(routed).into());
                        }
                        let entry = widget::column::with_children(entry).spacing(space::XXS);
                        // The exact time of a run is a hover away.
                        match at {
                            Some(at) => crate::interaction::tooltip(entry, calendar.full(at)),
                            None => entry.into(),
                        }
                    })
                    .collect::<Vec<_>>(),
            )
            .spacing(space::S)
            .into(),
        };
        fact("Recent runs", rows)
    }

    fn proposal_view<'a>(&'a self, proposal: &'a Proposal) -> Element<'a, Action> {
        let busy = self.busy();
        let definition = &proposal.definition;
        let asked = match proposal.change {
            Change::Create => "An agent asked to save this command.".to_owned(),
            Change::Edit { command, .. } => match self.rows.iter().find(|row| row.id == command) {
                Some(row) => format!("An agent asked to change {} to this.", row.name),
                None => "An agent asked to change a command that is gone.".to_owned(),
            },
        };
        let mut column = widget::column::with_capacity(8).spacing(space::L);
        let mut heading = vec![
            crate::design::title(&definition.name).into(),
            crate::design::body(asked).into(),
        ];
        if !definition.description.is_empty() {
            heading.push(crate::design::caption(&definition.description).into());
        }
        if proposal.requested.variants != definition.variants {
            heading.push(
                crate::design::caption(
                    "Its permissions are limited to what the agent that asked may do.",
                )
                .class(cosmic::theme::Text::Custom(crate::design::warning_text))
                .into(),
            );
        }
        column = column
            .push(widget::column::with_children(heading).spacing(space::XS))
            .push(
                widget::row::with_children(vec![
                    crate::ui_controls::button::primary("Approve and save")
                        .on_press_maybe((!busy).then_some(Action::Approve))
                        .into(),
                    crate::ui_controls::button::secondary("Decline")
                        .on_press_maybe((!busy).then_some(Action::Decline))
                        .into(),
                ])
                .spacing(space::S)
                .wrap(),
            )
            .push(self.definition_facts(definition))
            .push(fact("Instructions", instructions(&definition.prompt)));
        column.into()
    }

    fn draft_view<'a>(&'a self, draft: &'a Draft, width: f32) -> Element<'a, Action> {
        use crate::launch_form::section;
        let busy = self.busy();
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
        command = command
            .push(crate::design::caption("Instructions"))
            .push(
                crate::ui_controls::field::editor("Command instructions", &draft.prompt)
                    .on_action(Action::Prompt)
                    .height(200),
            )
            .push(crate::design::caption(draft.placeholders()));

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
            let mut controls = vec![
                widget::container(crate::ui_controls::field::select(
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
                ))
                .width(Length::Fill)
                .into(),
            ];
            if index > 0 {
                controls.push(
                    crate::ui_controls::icon_button(
                        crate::ui_controls::Icon::ChevronUp,
                        "Prefer this provider",
                    )
                    .on_press(Action::RaiseVariant(index))
                    .into(),
                );
            }
            if count > 1 {
                controls.push(
                    crate::ui_controls::icon_button(
                        crate::ui_controls::Icon::Close,
                        "Remove this provider",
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
                    provider,
                    &self.models,
                    move |choice| Action::VariantModel(index, choice),
                    move |value| Action::VariantModelId(index, value),
                ),
                variant
                    .launch
                    .effort_picker(provider, &self.models, move |effort| {
                        Action::VariantEffort(index, effort)
                    }),
            ])
            .spacing(space::S);
            if draft.advanced {
                block = block.push(
                    widget::column::with_children(vec![
                        crate::design::caption("Permission mode (blank uses the provider default)")
                            .into(),
                        crate::ui_controls::field::text("Permission mode", &variant.permission)
                            .on_input(move |value| Action::VariantPermission(index, value))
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
            crate::ui_controls::button::secondary("Add a provider")
                .on_press_maybe((used.len() < PROVIDERS.len()).then_some(Action::AddVariant))
                .into(),
            crate::ui_controls::button::disclosure(
                "Show permissions",
                "Hide permissions",
                draft.advanced,
            )
            .on_press(Action::ToggleAdvanced)
            .into(),
        ];
        if count > 1 {
            more.insert(
                0,
                crate::design::caption(
                    "The first provider with an account that can run it is used.",
                )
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
            .push(crate::ui_controls::field::select(
                vec!["Automatic", "Only the accounts I choose"],
                Some(usize::from(!draft.automatic)),
                |choice| Action::Automatic(choice == 0),
            ));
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
                        .label(format!("{} · {}", account.provider.label(), account.label))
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
                    "No accounts for these providers. Sign in from Accounts.",
                ));
            }
        }
        let session = widget::column::with_children(vec![
            crate::ui_controls::field::select(
                vec!["Open as a pane in its project", "Run in the background"],
                Some(usize::from(draft.background)),
                |choice| Action::Background(choice == 1),
            )
            .into(),
            crate::design::caption(if draft.background {
                "You're notified when it finishes; open it from the notification."
            } else {
                "Runs in the background instead while no cagents window is open."
            })
            .into(),
        ])
        .spacing(space::S);
        let command = section("Command", "What the agent should do", command.into());
        let providers = section("Providers and accounts", "Where it runs", providers.into());
        let session = section("Session", "How you follow the run", session.into());
        let layout: Element<'a, Action> = if width >= 820.0 {
            widget::row::with_children(vec![
                widget::container(command)
                    .width(Length::FillPortion(3))
                    .into(),
                widget::column::with_children(vec![providers, session])
                    .spacing(space::L)
                    .width(Length::FillPortion(2))
                    .into(),
            ])
            .spacing(space::L)
            .into()
        } else {
            widget::column::with_children(vec![command, providers, session])
                .spacing(space::L)
                .into()
        };
        let mut column = widget::column::with_children(vec![
            crate::design::heading(if draft.base.is_some() {
                "Edit command"
            } else {
                "New command"
            })
            .into(),
            layout,
        ])
        .spacing(space::L)
        .width(Length::Fill);
        let asking = self.discarding.is_some();
        column = column.push(
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Cancel")
                    .on_press_maybe((!busy && !asking).then_some(Action::CancelEdit))
                    .into(),
                crate::ui_controls::button::primary("Save command")
                    .on_press_maybe((!busy && !asking).then_some(Action::Save))
                    .into(),
            ])
            .spacing(space::S),
        );
        column.into()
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
            .into(),
        )
    }
}

fn instructions(prompt: &str) -> Element<'_, Action> {
    widget::container(crate::design::body(prompt).font(cosmic::iced::Font::MONOSPACE))
        .padding(space::M)
        .width(Length::Fill)
        .class(crate::design::surface(
            Some(crate::design::raised),
            [crate::design::RADIUS_M; 4],
            false,
        ))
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
