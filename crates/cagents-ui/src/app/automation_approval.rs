//! A hosted proposal never authorizes itself. The window presents the saved
//! configuration and answers with its exact immutable request revision.
use super::automation_ui::transport;
use super::request_failure::{self, Activity};
use super::*;
use crate::automation_ui::images::{Pictures, numbered, picture_id, picture_row};
use crate::automations::{Request, Response};
use crate::control::ControlError;
use crate::proposals::{Proposal, ProposalState};

/// Where the pictures of a request's images are; see [`picture_id`].
const REVIEWED: &str = "request";

#[derive(Default)]
pub(super) struct State {
    proposal: Option<Proposal>,
    /// The pending requests (automations of listed projects and saved
    /// commands) as last read, oldest first.
    available: Vec<Proposal>,
    /// The pane each offered request shows in: the one holding the
    /// conversation that asked for it. A request whose conversation no pane
    /// here holds has none.
    request_cards: HashMap<uuid::Uuid, CardId>,
    /// The asking conversations, as last read.
    askers: HashMap<crate::agent_execution::Lineage, Asker>,
    /// The definition each request to change a saved command would replace,
    /// by request.
    replaced: HashMap<uuid::Uuid, crate::commands::Definition>,
    prompt: PromptReview,
    /// What agents call their models, as known when the review opened.
    models: crate::automation_ui::Models,
    /// The sessions open panes held when requests were last matched to
    /// them after a read; see [`sessions_fingerprint`].
    sessions_read: Option<u64>,
    reading: bool,
    /// The daemon connection every read of pending requests reuses, rather
    /// than having the daemon accept and authenticate one per read.
    reader: Arc<std::sync::Mutex<Option<transport::Connection>>>,
    /// How many times the daemon has said the pending requests of a project
    /// this window lists or of saved commands changed, or that it may have
    /// missed saying so.
    changes: u64,
    /// How many times saved-command proposals changed since this window
    /// started watching. Non-zero tells the reader to include saved commands
    /// even when no project is listed yet.
    command_changes: u64,
    /// The projects the read in flight is for, and `changes` when it began.
    reading_for: Option<(Vec<PathBuf>, u64)>,
    /// The projects the offered requests were last read for, and `changes`
    /// then. A read is owed until it matches the projects listed and
    /// `changes`.
    read_for: Option<(Vec<PathBuf>, u64)>,
    /// The projects whose reads have failed, and how many times in a row,
    /// which spaces the next attempts out; see [`State::retry_interval`].
    failed_reads: Option<(Vec<PathBuf>, u32)>,
    deciding: bool,
    generation: u64,
    focus: usize,
    error: Option<String>,
    restore_keyboard_nav: Option<bool>,
}

impl State {
    /// The read of pending requests in flight, if any, for the projection
    /// check: the full projection starts one a window owes.
    #[cfg(any(test, feature = "development"))]
    pub(super) fn projection_view(&self) -> String {
        format!(
            "reading {} for {:?} (generation {})",
            self.reading, self.reading_for, self.generation
        )
    }

    /// Whether a read of pending requests is in flight.
    #[cfg(test)]
    pub(super) fn reading(&self) -> bool {
        self.reading
    }
}

/// How soon a focused window that owes a read tries it again, while an open
/// review, the workspace switcher or a read already in flight holds it off
/// and nothing else that could end that happens.
const READ_INTERVAL: Duration = Duration::from_secs(2);
/// The longest a focused window waits between attempts while the daemon
/// cannot be reached.
const RETRY_INTERVAL: Duration = Duration::from_secs(16);

impl State {
    /// Whether this window has completed at least one unified proposal read
    /// (which always includes saved-command proposals).
    pub(super) fn has_read_commands(&self) -> bool {
        self.read_for.is_some()
    }

    /// Reads of `repositories` in a row that failed.
    fn failed_reads(&self, repositories: &[PathBuf]) -> u32 {
        match &self.failed_reads {
            Some((failed, count)) if failed == repositories => *count,
            _ => 0,
        }
    }

    /// [`READ_INTERVAL`], doubling with each read of `repositories` that
    /// could not reach the daemon up to [`RETRY_INTERVAL`].
    fn retry_interval(&self, repositories: &[PathBuf]) -> Duration {
        READ_INTERVAL
            .saturating_mul(1 << self.failed_reads(repositories).min(8))
            .min(RETRY_INTERVAL)
    }

    /// The offered requests the pane `card` shows, oldest first.
    fn requests_in(&self, card: CardId) -> impl Iterator<Item = &Proposal> {
        self.available
            .iter()
            .filter(move |proposal| self.request_cards.get(&proposal.id()) == Some(&card))
    }
}

/// How tall a terminal pane's requests may grow while there are several: one
/// whose text wraps, and the edge of the next.
const TERMINAL_REQUESTS_CEILING: f32 = 240.0;

/// The most pending requests of one project a window reads. An agent asks
/// for scheduled work rarely, and each is reviewed on its own.
const PER_PROJECT: usize = 8;

#[derive(Debug, Clone)]
pub enum Action {
    Tick,
    Open {
        id: uuid::Uuid,
        revision: u64,
    },
    Read {
        generation: u64,
        result: Arc<Result<Pending, String>>,
    },
    Dismiss {
        id: uuid::Uuid,
        revision: u64,
        generation: u64,
    },
    Decide {
        id: uuid::Uuid,
        revision: u64,
        generation: u64,
        approved: bool,
    },
    /// Opens one of the images under review over the request.
    OpenImage(usize),
    Finished {
        generation: u64,
        result: Arc<Result<Proposal, String>>,
    },
}

/// Which sessions open panes hold, in an order-independent digest.
fn sessions_fingerprint(cards: &HashMap<TerminalId, Option<CardId>>) -> u64 {
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    cards
        .iter()
        .filter(|(_, card)| card.is_some())
        .fold(0, |digest, (session, _)| digest ^ hasher.hash_one(session))
}

/// A conversation that asked for something only the user can approve.
#[derive(Debug, Clone, Default, PartialEq)]
struct Asker {
    /// The live sessions continuing it, which a relaunch or recovery gives a
    /// new ID.
    sessions: Vec<TerminalId>,
    title: Option<String>,
}

/// What one read of pending requests found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pending {
    proposals: Vec<Proposal>,
    /// The listed projects whose requests the daemon refused to read this
    /// time. Their requests as last read stay offered.
    unread: Vec<PathBuf>,
    /// Whether saved-command requests could not be read this time. Previously
    /// read command requests stay offered.
    commands_unread: bool,
    /// The asking conversations with a live session.
    askers: HashMap<crate::agent_execution::Lineage, Asker>,
    /// The definition each request to change a saved command would replace,
    /// by request, where it is still the revision the agent changed.
    replaced: HashMap<uuid::Uuid, crate::commands::Definition>,
}

impl From<Vec<Proposal>> for Pending {
    fn from(proposals: Vec<Proposal>) -> Self {
        Self {
            proposals,
            ..Self::default()
        }
    }
}

impl From<Vec<crate::automations::Proposal>> for Pending {
    fn from(proposals: Vec<crate::automations::Proposal>) -> Self {
        Self {
            proposals: proposals.into_iter().map(Proposal::from).collect(),
            ..Self::default()
        }
    }
}

/// The pending requests of `repositories` and saved commands a window offers
/// for review. One source's refusal leaves the others readable; when every
/// source refuses, the read fails with the first refusal.
fn pending_proposals(
    client: &mut transport::Connection,
    repositories: &[PathBuf],
) -> Result<Pending, ControlError> {
    let unexpected = |actual| ControlError::UnexpectedResponse {
        expected: "automation approval listing",
        actual,
    };
    let mut pending = Pending::default();
    let mut refusal = None;
    for repository in repositories {
        let listed = client.request(Request::PendingProposals {
            repository: repository.clone(),
            after: None,
            limit: PER_PROJECT,
        });
        let proposals = match listed {
            Ok(Response::Proposals(proposals)) => proposals,
            Ok(_) => return Err(unexpected("another automation response")),
            Err(error @ ControlError::Remote { .. }) => {
                pending.unread.push(repository.clone());
                refusal.get_or_insert(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut repo_proposals = Vec::with_capacity(proposals.len());
        let mut repo_refused = false;
        for visible in proposals {
            match client.request_with_visibility(Request::Proposal { id: visible.id }) {
                Ok(Response::Proposal(proposal)) => {
                    repo_proposals.push(Proposal::Automation(proposal));
                }
                Ok(_) => return Err(unexpected("another automation response")),
                Err(error @ ControlError::Remote { .. }) => {
                    pending.unread.push(repository.clone());
                    refusal.get_or_insert(error);
                    repo_refused = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if !repo_refused {
            pending.proposals.extend(repo_proposals);
        }
    }
    let mut after = None;
    let mut command_ids = Vec::new();
    let mut commands_denied = false;
    loop {
        let listed = client.command(crate::commands::Request::Proposals {
            after,
            limit: crate::commands::MAX_PAGE as u32,
        });
        let page = match listed {
            Ok(crate::commands::Response::Proposals(rows)) => rows,
            // Only the user approves; a window an agent runs in has none.
            Ok(crate::commands::Response::Refused(
                crate::commands::RunError::PermissionDenied(_),
            )) => {
                commands_denied = true;
                command_ids.clear();
                break;
            }
            Ok(crate::commands::Response::Refused(error)) => {
                pending.commands_unread = true;
                refusal.get_or_insert(ControlError::Remote {
                    code: crate::terminal_ipc::ProtocolErrorCode::Internal,
                    message: error.to_string(),
                    retryable: false,
                });
                command_ids.clear();
                break;
            }
            Ok(_) => {
                return Err(ControlError::UnexpectedResponse {
                    expected: "command approval listing",
                    actual: "another command response",
                });
            }
            Err(error @ ControlError::Remote { .. }) => {
                pending.commands_unread = true;
                refusal.get_or_insert(error);
                command_ids.clear();
                break;
            }
            Err(error) => return Err(error),
        };
        let full = page.len() >= crate::commands::MAX_PAGE;
        after = page.last().map(|row| row.id);
        command_ids.extend(page.into_iter().map(|row| row.id));
        if !full || after.is_none() {
            break;
        }
    }
    let mut command_proposals = Vec::with_capacity(command_ids.len());
    for id in command_ids {
        match client.command(crate::commands::Request::Proposal { id }) {
            Ok(crate::commands::Response::Proposal(proposal)) => {
                command_proposals.push(Proposal::Command(proposal));
            }
            // Disappeared between listing and reading detail.
            Ok(crate::commands::Response::Refused(crate::commands::RunError::InvalidRequest(
                _,
            ))) => {}
            Ok(crate::commands::Response::Refused(
                crate::commands::RunError::PermissionDenied(_),
            )) => {
                commands_denied = true;
                command_proposals.clear();
                break;
            }
            Ok(crate::commands::Response::Refused(error)) => {
                pending.commands_unread = true;
                refusal.get_or_insert(ControlError::Remote {
                    code: crate::terminal_ipc::ProtocolErrorCode::Internal,
                    message: error.to_string(),
                    retryable: false,
                });
                command_proposals.clear();
                break;
            }
            Ok(_) => {
                return Err(ControlError::UnexpectedResponse {
                    expected: "command proposal detail",
                    actual: "another command response",
                });
            }
            Err(error @ ControlError::Remote { .. }) => {
                pending.commands_unread = true;
                refusal.get_or_insert(error);
                command_proposals.clear();
                break;
            }
            Err(error) => return Err(error),
        }
    }
    if !pending.commands_unread && !commands_denied {
        for proposal in &command_proposals {
            if let Proposal::Command(proposal) = proposal
                && let Some(definition) = replaced_definition(client, proposal)?
            {
                pending.replaced.insert(proposal.id, definition);
            }
        }
        pending.proposals.extend(command_proposals);
    }
    let all_repos_refused = pending.unread.len() == repositories.len();
    let commands_failed = pending.commands_unread || commands_denied;
    if let Some(error) = refusal
        && all_repos_refused
        && commands_failed
    {
        return Err(error);
    }
    let lineages: HashSet<_> = pending
        .proposals
        .iter()
        .filter_map(Proposal::asker_lineage)
        .collect();
    if !lineages.is_empty() {
        match client.directory() {
            Ok(directory) => {
                for entry in directory.caller.into_iter().chain(directory.sessions) {
                    if lineages.contains(&entry.lineage) {
                        let asker = pending.askers.entry(entry.lineage).or_default();
                        asker.sessions.push(entry.id);
                        asker.title = asker
                            .title
                            .take()
                            .or(entry.title.filter(|title| !title.trim().is_empty()));
                    }
                }
            }
            // The asking conversations are then found by their first IDs.
            Err(ControlError::Remote { .. }) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(pending)
}

/// The saved definition `proposal` would replace, unless it makes a new
/// command or the command has changed or gone since. A refusal leaves the
/// request to be reviewed without it.
fn replaced_definition(
    client: &mut transport::Connection,
    proposal: &crate::commands::Proposal,
) -> Result<Option<crate::commands::Definition>, ControlError> {
    let crate::commands::Change::Edit { command, revision } = proposal.change else {
        return Ok(None);
    };
    match client.command(crate::commands::Request::Show { id: command }) {
        Ok(crate::commands::Response::Command(saved)) => {
            Ok((saved.revision == revision).then_some(saved.definition))
        }
        Ok(crate::commands::Response::Refused(_)) | Err(ControlError::Remote { .. }) => Ok(None),
        Ok(_) => Err(ControlError::UnexpectedResponse {
            expected: "saved command",
            actual: "another command response",
        }),
        Err(error) => Err(error),
    }
}

/// Runs `read` on the connection `slot` holds, connecting first when it holds
/// none. A connection the daemon answered on is kept, refusals included; one
/// that failed is dropped. When a kept connection turns out to have closed,
/// as when the daemon restarted, one new connection reads at once instead; a
/// daemon too slow to answer is not asked again until the next read.
fn with_connection<C, T>(
    slot: &mut Option<C>,
    connect: impl FnOnce() -> Result<C, String>,
    read: impl Fn(&mut C) -> Result<T, ControlError>,
    report: impl Fn(ControlError) -> String,
) -> Result<T, String> {
    if let Some(client) = slot.as_mut() {
        match read(client) {
            Ok(value) => return Ok(value),
            Err(error @ ControlError::Remote { .. }) => return Err(report(error)),
            Err(error) if !closed(&error) => {
                *slot = None;
                return Err(report(error));
            }
            Err(_) => *slot = None,
        }
    }
    let client = slot.insert(connect()?);
    read(client).map_err(|error| {
        if !matches!(error, ControlError::Remote { .. }) {
            *slot = None;
        }
        report(error)
    })
}

/// Whether `error` says the daemon closed the connection: it stopped, or
/// another daemon took over and told it to go first.
fn closed(error: &ControlError) -> bool {
    match error {
        ControlError::NotSent(error) => closed(error),
        ControlError::ConnectionClosed
        | ControlError::ConnectionRejected { .. }
        | ControlError::UnexpectedMessage { .. } => true,
        ControlError::Frame(crate::terminal_ipc::FrameError::Io(error)) => matches!(
            error.kind(),
            std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::UnexpectedEof
        ),
        _ => false,
    }
}

/// Text a review shows, with what doesn't show in it written out. A request
/// is an agent's words, and the person approves all of them.
#[derive(Default)]
struct Shown {
    /// Something was written out, which the review then says.
    revealed: bool,
}

impl Shown {
    fn text<'a>(&mut self, text: impl Into<Cow<'a, str>>) -> Cow<'a, str> {
        let text = text.into();
        let shown = crate::hidden_text::reveal(&text);
        self.or(text, shown)
    }

    fn or<'a>(&mut self, text: Cow<'a, str>, shown: Option<String>) -> Cow<'a, str> {
        self.revealed |= shown.is_some();
        shown.map_or(text, Cow::Owned)
    }

    fn line(&mut self, line: String) -> String {
        let shown = crate::hidden_text::reveal_line(&line);
        self.or(line.into(), shown).into_owned()
    }
}

/// The instructions under review as it shows them, prepared once as it opens:
/// they may be long.
#[derive(Default)]
struct PromptReview {
    /// The instructions with what doesn't show in them written out, where
    /// something was.
    written_out: Option<String>,
    /// What a request to change them changes, by runs of lines.
    changes: Option<Vec<(crate::diff_view::DiffRowKind, String)>>,
    /// Something was written out, here or in the instructions they replace.
    revealed: bool,
    /// The images they name, by the numbers they are shown with.
    images: Vec<crate::chat::ImageReference>,
    pictures: Pictures,
}

impl PromptReview {
    fn new(prompt: &str, former: Option<&str>) -> Self {
        let former = former.filter(|former| *former != prompt);
        let written_out = crate::hidden_text::reveal(prompt);
        Self {
            revealed: written_out.is_some()
                || former.is_some_and(|former| crate::hidden_text::reveal(former).is_some()),
            written_out,
            changes: former.map(|former| prompt_changes(former, prompt)),
            images: Vec::new(),
            pictures: Default::default(),
        }
    }

    /// The instructions of a bot, with its images.
    fn of(definition: &crate::automations::Definition) -> Self {
        let images = definition.images();
        if images.is_empty() {
            return Self::new(&definition.prompt, None);
        }
        let (prompt, images) = numbered(&definition.prompt, images);
        let review = Self::new(&prompt, None);
        Self {
            written_out: Some(review.written_out.unwrap_or(prompt)),
            images,
            ..review
        }
    }

    /// What keeps the person from agreeing to what they say, an image of theirs
    /// not having been seen.
    fn unseen(&self) -> Option<Unseen> {
        let of = |image: &crate::chat::ImageReference| match self.pictures.get(&image.id) {
            Some(Some(_)) => None,
            Some(None) => Some(Unseen::Failed),
            None => Some(Unseen::Loading),
        };
        self.images.iter().filter_map(of).max()
    }

    /// The instructions this was made of, as the review shows them.
    fn shown<'a>(&'a self, prompt: &'a str) -> &'a str {
        self.written_out.as_deref().unwrap_or(prompt)
    }
}

/// Why an image under review hasn't been seen.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Unseen {
    Loading,
    Failed,
}

impl Unseen {
    const FAILED: &str = "An image in its instructions can't be shown here, so it can't be turned on. Decline this, and ask the agent for another image.";

    fn says(self) -> &'static str {
        match self {
            Self::Loading => "The images in its instructions are still loading",
            Self::Failed => "An image in its instructions can't be shown",
        }
    }
}

impl PromptReview {
    fn picture_row(&self) -> Option<Element<'_, Message>> {
        picture_row(
            REVIEWED,
            &self.images,
            &self.pictures,
            0,
            |at| Message::AutomationApproval(Action::OpenImage(at)),
            None,
        )
    }
}

impl State {
    /// The images of the request under review.
    pub(super) fn images(&self) -> &[crate::chat::ImageReference] {
        &self.prompt.images
    }

    pub(super) fn set_pictures(&mut self, pictures: Pictures) {
        self.prompt.pictures = pictures;
    }

    /// The control that has the keyboard: one of the answers, or an image
    /// past them.
    fn focused(&self) -> widget::Id {
        let image = (self.focus.checked_sub(3)).and_then(|at| self.prompt.images.get(at));
        match image {
            Some(image) => picture_id(REVIEWED, image.id),
            None => approval_control_at(self.generation, self.focus),
        }
    }
}

/// `line` as a card or notice of a request shows it. The review says what was
/// written out.
fn shown_line(line: String) -> String {
    Shown::default().line(line)
}

/// What the notice of one request says of the others behind it.
fn more_requests(more: usize) -> Option<String> {
    match more {
        0 => None,
        1 => Some("1 more request is waiting.".to_owned()),
        more => Some(format!("{more} more requests are waiting.")),
    }
}

/// What starts a bot an agent asked for, as its card says it.
fn request_starts(proposal: &crate::automations::Proposal) -> String {
    crate::automation_ui::starts_by(&proposal.definition, &crate::ui_controls::Calendar::now())
}

/// Why an answer didn't go through, all of it: a long one scrolls.
fn failure<'a>(reason: String) -> Element<'a, Message> {
    let reason = design::body(reason)
        .class(cosmic::theme::Text::Custom(design::destructive_text))
        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill);
    widget::container(design::scrolled(reason))
        .max_height(FAILURE_HEIGHT)
        .width(Length::Fill)
        .into()
}

/// How tall a failure gets before it scrolls: some six lines.
const FAILURE_HEIGHT: f32 = 120.0;

/// What starts a bot an agent asked for and who runs it, as its card says it.
fn request_summary(proposal: &crate::automations::Proposal) -> String {
    let agent = &proposal.definition.agent;
    let place = match agent.surface {
        crate::agent_execution::Surface::Terminal => " in a terminal",
        crate::agent_execution::Surface::Chat => "",
    };
    format!(
        "{} · {}{place}",
        request_starts(proposal),
        agent.provider.label()
    )
}

/// What approving a request of a saved command does, by the name the person
/// knows the command by.
fn command_question(
    proposal: &crate::commands::Proposal,
    former: Option<&crate::commands::Definition>,
    existing: &[crate::commands::Summary],
) -> String {
    match (proposal.change, command_name(proposal, former, existing)) {
        (crate::commands::Change::Create, _) => {
            format!("Save the command “{}”?", proposal.definition.name)
        }
        (crate::commands::Change::Edit { .. }, Some(name)) => {
            format!("Change the command “{name}”?")
        }
        // The name asked for may be another than it has.
        (crate::commands::Change::Edit { .. }, None) => "Change a saved command?".to_owned(),
    }
}

/// The name the person knows the command of a request by: the one it has now,
/// by the command list or else by `former`, what the request would replace.
/// None while neither says.
fn command_name<'a>(
    proposal: &'a crate::commands::Proposal,
    former: Option<&'a crate::commands::Definition>,
    existing: &'a [crate::commands::Summary],
) -> Option<&'a str> {
    match proposal.change {
        crate::commands::Change::Create => Some(&proposal.definition.name),
        crate::commands::Change::Edit { command, .. } => existing
            .iter()
            .find(|row| row.id == command)
            .map(|row| &row.name)
            .or(former.map(|former| &former.name))
            .map(String::as_str),
    }
}

fn command_change_summary(
    proposal: &crate::commands::Proposal,
    existing: &[crate::commands::Summary],
    catalog_ready: bool,
) -> String {
    match proposal.change {
        crate::commands::Change::Create => "An agent asked to save this command.".to_owned(),
        crate::commands::Change::Edit { command, .. } => {
            match existing.iter().find(|row| row.id == command) {
                Some(row) => format!("An agent asked to change {} to this.", row.name),
                None if catalog_ready => {
                    "An agent asked to change a command that is gone.".to_owned()
                }
                None => "An agent asked to change a command.".to_owned(),
            }
        }
    }
}

/// What a command an agent asked to save or change runs on and who runs it,
/// as its card says it, or that there is none left to change.
fn command_request_summary(
    proposal: &crate::commands::Proposal,
    existing: &[crate::commands::Summary],
    catalog_ready: bool,
) -> String {
    if let crate::commands::Change::Edit { command, .. } = proposal.change
        && catalog_ready
        && !existing.iter().any(|row| row.id == command)
    {
        return "That command is gone.".to_owned();
    }
    let mut providers = Vec::new();
    for variant in &proposal.definition.variants {
        let label = variant.provider.label();
        if !providers.contains(&label) {
            providers.push(label);
        }
    }
    let providers = if providers.is_empty() {
        "No agent".to_owned()
    } else {
        providers.join(", ")
    };
    let runs_on = match proposal.definition.accepts {
        crate::commands::Accepts::Nothing => "the selected project",
        crate::commands::Accepts::PullRequest => "a pull request",
        crate::commands::Accepts::Issue => "an issue",
    };
    format!("Runs on {runs_on} · {providers}")
}

/// What the reader must know of a change to a saved command that can't be
/// told from the change itself: that it can no longer be saved, or that it
/// is shown without what it replaces, which `compared` says it is not.
fn command_comparison_warning(
    change: crate::commands::Change,
    compared: bool,
    existing: &[crate::commands::Summary],
) -> Option<&'static str> {
    let crate::commands::Change::Edit { command, revision } = change else {
        return None;
    };
    if existing
        .iter()
        .any(|row| row.id == command && row.revision > revision)
    {
        return Some(
            "The command has changed since the agent asked, so this can't be saved over it.",
        );
    }
    (!compared).then_some("What this would change couldn't be read, so differences aren't marked.")
}

/// The runs of lines `after` keeps, adds and removes from `before`, each
/// changed line marked, so that the change is not told by color alone.
fn prompt_changes(before: &str, after: &str) -> Vec<(crate::diff_view::DiffRowKind, String)> {
    use crate::diff_view::DiffRowKind;

    // Compared as they are: written out, a hidden character would equal the
    // same thing typed out.
    let diff = crate::diff_view::compare_text(before, after);
    let mut shown = Shown::default();
    let mut runs: Vec<(DiffRowKind, String)> = Vec::new();
    for row in &diff.inline_rows {
        let marker = match row.kind {
            DiffRowKind::Addition => "+ ",
            DiffRowKind::Deletion => "− ",
            DiffRowKind::Context | DiffRowKind::Modification => "",
        };
        let line = format!("{marker}{}", shown.text(diff.inline_text(row)));
        match runs.last_mut() {
            Some((kind, text)) if *kind == row.kind => {
                text.push('\n');
                text.push_str(&line);
            }
            _ => runs.push((row.kind, line)),
        }
    }
    runs
}

/// The instructions a change saves, among the lines it takes away.
fn prompt_changes_view(runs: &[(crate::diff_view::DiffRowKind, String)]) -> Element<'_, Message> {
    let runs = runs.iter().map(|&(kind, ref text)| {
        widget::container(notice_body(text.as_str()))
            .padding([space::XXS, space::XS])
            .width(Length::Fill)
            .class(cosmic::theme::Container::custom(move |theme| {
                widget::container::Style {
                    background: (kind != crate::diff_view::DiffRowKind::Context).then(|| {
                        iced::Background::Color(
                            crate::diff_view::DiffPalette::new(theme).row_background(kind),
                        )
                    }),
                    ..Default::default()
                }
            }))
            .into()
    });
    widget::column::with_children(runs.collect::<Vec<_>>()).into()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AutomationRequestProps {
    pub(super) id: uuid::Uuid,
    pub(super) revision: u64,
    pub(super) heading: String,
    pub(super) review_name: String,
    /// What it would be, on a line.
    pub(super) summary: String,
    pub(super) can_review: bool,
}

pub(super) fn automation_request_heads_view<'a>(
    requests: &[AutomationRequestProps],
) -> Option<Element<'a, Message>> {
    if requests.is_empty() {
        return None;
    }
    let cards: Vec<Element<'a, Message>> =
        requests.iter().map(automation_request_card_view).collect();
    Some(
        widget::container(crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::column::with_children(cards)
                    .spacing(space::S)
                    .padding(space::S),
            )
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .height(Length::Shrink),
            design::base,
        ))
        // One alone shows whole, button included, where the pane has room.
        .max_height(if requests.len() == 1 {
            f32::INFINITY
        } else {
            TERMINAL_REQUESTS_CEILING
        })
        .into(),
    )
}

fn automation_request_card_view<'a>(props: &AutomationRequestProps) -> Element<'a, Message> {
    let asks = widget::row::with_children(vec![
        // The mark the sidebar shows on this conversation while the
        // request waits, so the two read as the same thing.
        widget::container(crate::sidebar::attention_mark(
            crate::sidebar::AttentionState::Approval,
            design::ROW_ICON_SIZE,
        ))
        .center_y(design::line_body())
        .into(),
        widget::column::with_children(vec![
            design::heading(props.heading.clone())
                .live(iced_accessibility::accesskit::Live::Polite)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
            design::caption(props.summary.clone())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into(),
        ])
        .width(Length::Fill)
        .into(),
    ])
    .spacing(space::S);
    // Not the primary button: nothing is decided by it, and a chat has its
    // own.
    let review =
        crate::ui_controls::button::secondary("Review request")
            .name(props.review_name.clone())
            .on_press_maybe(props.can_review.then_some(Message::AutomationApproval(
                Action::Open {
                    id: props.id,
                    revision: props.revision,
                },
            )));
    widget::container(
        crate::ui_controls::labeled_controls(asks, [review.into()])
            .min_label(REQUEST_TEXT_LEAST)
            .label_gap(space::S),
    )
    .class(design::surface(
        Some(design::raised),
        [design::RADIUS_M; 4],
        true,
    ))
    .padding([space::S, space::M])
    .width(Length::Fill)
    .into()
}

/// The narrowest a request's text gets beside its button before the button
/// goes beneath it.
const REQUEST_TEXT_LEAST: f32 = 200.0;

impl Cagents {
    fn approval_repository(&self) -> Option<&Path> {
        match self.active_workspace_destination()? {
            WorkspaceDestination::Folder(id) => self
                .sidebar_model
                .project(id)
                .map(|project| project.repository.as_path()),
            WorkspaceDestination::Worktree(id) => self
                .sidebar_model
                .projects
                .iter()
                .find(|project| project.worktrees.iter().any(|worktree| worktree.id == id))
                .map(|project| project.repository.as_path()),
            WorkspaceDestination::Channel(id) => self
                .durable
                .channels
                .iter()
                .find(|channel| channel.id == id)
                .and_then(|channel| self.sidebar_model.project(channel.project_id))
                .map(|project| project.repository.as_path()),
            WorkspaceDestination::Bot(_) => None,
        }
    }

    /// The repositories of every project this window lists, whose pending
    /// requests it reads: a request is found from the sidebar whichever
    /// project the workspace shows.
    fn approval_repositories(&self) -> Vec<PathBuf> {
        let mut repositories: Vec<PathBuf> = self
            .sidebar_model
            .projects
            .iter()
            .map(|project| project.repository.clone())
            .collect();
        repositories.sort_unstable_by(|one, other| one.as_os_str().cmp(other.as_os_str()));
        repositories.dedup_by(|one, other| one.as_os_str() == other.as_os_str());
        repositories
    }

    /// Whether `proposal` may be reviewed from this window: it is still
    /// pending, and either workspace-wide (command) or for a listed project.
    fn offers(&self, proposal: &Proposal) -> bool {
        if !proposal.is_pending() {
            return false;
        }
        match proposal.repository() {
            Some(repository) => self
                .sidebar_model
                .projects
                .iter()
                .any(|project| project.repository == repository),
            None => true,
        }
    }

    /// Gives the Commands view and the sidebar's list of bots what waits for
    /// approval, from the single `available` proposal list.
    pub(super) fn sync_pending_proposal_views(&mut self) {
        let mut automation_summaries = Vec::new();
        let mut command_summaries = Vec::new();
        for proposal in &self.automation_approval.available {
            match proposal {
                Proposal::Automation(automation) => {
                    automation_summaries.push(crate::automations::ProposalSummary::from(
                        automation.as_ref(),
                    ));
                }
                Proposal::Command(_) => {
                    if let Some(summary) = proposal.command_summary() {
                        command_summaries.push(summary);
                    }
                }
            }
        }
        self.commands.pane.set_proposals(&command_summaries);
        self.automation_ui.set_proposals(&automation_summaries);
        self.sync_sidebar_bots();
    }

    /// Finds the pane each offered request shows in, the one holding the
    /// conversation that asked for it, and marks those panes in the sidebar
    /// as waiting for the user's approval. Called after each read and after
    /// the workspace's panes or their conversations change.
    pub(super) fn reproject_automation_requests(&mut self) {
        if self
            .automation_approval
            .available
            .iter()
            .any(|proposal| !self.offers(proposal))
        {
            let retained: Vec<_> = self
                .automation_approval
                .available
                .iter()
                .filter(|proposal| self.offers(proposal))
                .cloned()
                .collect();
            self.automation_approval.available = retained;
        }
        let mut request_cards = HashMap::new();
        if !self.automation_approval.available.is_empty() {
            let cards = self.request_attention_cards();
            let state = &self.automation_approval;
            let mut unfound = false;
            for proposal in &state.available {
                let Some(parent) = proposal.asker_lineage() else {
                    continue;
                };
                // The live sessions continuing the conversation that asked,
                // then the session it began as.
                match state
                    .askers
                    .get(&parent)
                    .into_iter()
                    .flat_map(|asker| &asker.sessions)
                    .chain(std::iter::once(&parent.0))
                    .find_map(|session| cards.get(session).copied().flatten())
                {
                    Some(card) => {
                        request_cards.insert(proposal.id(), card);
                    }
                    None => unfound = true,
                }
            }
            // A conversation relaunched since the last read continues under a
            // session that read did not see: once the panes' sessions change
            // while a request's conversation can't be found, read again.
            let sessions = sessions_fingerprint(&cards);
            match state.sessions_read {
                None => self.automation_approval.sessions_read = Some(sessions),
                Some(read) if unfound && read != sessions => {
                    self.automation_approval.sessions_read = Some(sessions);
                    self.automation_approval.changes =
                        self.automation_approval.changes.wrapping_add(1);
                }
                Some(_) => {}
            }
        }
        let marked = request_cards.values().copied().collect();
        self.automation_approval.request_cards = request_cards;
        self.sync_pending_proposal_views();
        // One no open pane shows gets a row under its project instead.
        let mut unplaced: BTreeMap<ProjectId, Vec<sidebar::ProjectRequest>> = BTreeMap::new();
        for proposal in &self.automation_approval.available {
            if let Proposal::Automation(automation) = proposal
                && let Some(repository) = proposal.repository()
                && !self.request_has_pane(proposal)
            {
                for project in &self.sidebar_model.projects {
                    if project.repository == repository {
                        unplaced
                            .entry(project.id)
                            .or_default()
                            .push(sidebar::ProjectRequest {
                                id: proposal.id(),
                                revision: proposal.revision(),
                                name: shown_line(automation.definition.name.clone()),
                                origin: shown_line(self.unplaced_request_origin(proposal)),
                            });
                    }
                }
            }
        }
        let projects_changed = self.sidebar_state.set_project_requests(unplaced);
        if self.sidebar_state.set_approval_requests(marked) || projects_changed {
            self.refresh_sidebar_channels();
        }
    }

    /// The open pane holding each session, as [`Self::notification_attention_cards`]
    /// finds it, and each terminal pane also by the sessions it was relaunched
    /// or recovered from, which a request read before the relaunch names.
    fn request_attention_cards(&self) -> HashMap<TerminalId, Option<CardId>> {
        let mut cards = self.notification_attention_cards();
        let mut earlier: HashMap<TerminalId, Option<CardId>> = HashMap::new();
        for card in self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
        {
            let CardKind::Terminal(session) = &card.kind else {
                continue;
            };
            for id in [session.recovery_origin, session.predecessor]
                .into_iter()
                .flatten()
                .filter(|id| *id != session.id)
            {
                earlier
                    .entry(id)
                    .and_modify(|entry| {
                        if *entry != Some(card.id) {
                            *entry = None;
                        }
                    })
                    .or_insert(Some(card.id));
            }
        }
        for (id, card) in earlier {
            cards.entry(id).or_insert(card);
        }
        cards
    }

    /// The requests the pane `card` shows, as cards beside its agent's other
    /// requests: what would run, when and where, and the way to review it.
    pub(super) fn automation_request_cards<'a>(&self, card: CardId) -> Vec<Element<'a, Message>> {
        self.automation_approval
            .requests_in(card)
            .map(|proposal| self.automation_request_card(proposal))
            .collect()
    }

    fn proposal_request_props(
        &self,
        proposal: &Proposal,
        can_review: bool,
    ) -> AutomationRequestProps {
        match proposal {
            Proposal::Automation(automation) => AutomationRequestProps {
                id: automation.id,
                revision: automation.revision,
                heading: shown_line(format!("Turn on “{}”?", automation.definition.name)),
                review_name: shown_line(format!(
                    "Review the request to turn on {}",
                    automation.definition.name
                )),
                summary: shown_line(request_summary(automation)),
                can_review,
            },
            Proposal::Command(command) => AutomationRequestProps {
                id: command.id,
                revision: command.revision,
                heading: shown_line(command_question(
                    command,
                    self.automation_approval.replaced.get(&command.id),
                    &self.commands.rows,
                )),
                review_name: shown_line(format!(
                    "Review the request to save command {}",
                    command.definition.name
                )),
                summary: shown_line(command_request_summary(
                    command,
                    &self.commands.rows,
                    self.commands.catalog == crate::command_ui::Catalog::Read,
                )),
                can_review,
            },
        }
    }

    pub(super) fn automation_request_props(&self, card: CardId) -> Vec<AutomationRequestProps> {
        if self.automation_approval.available.is_empty() {
            return Vec::new();
        }
        let can_review = !self.modal_is_open() && !self.window_exit.update_prepared;
        self.automation_approval
            .requests_in(card)
            .map(|proposal| self.proposal_request_props(proposal, can_review))
            .collect()
    }

    fn automation_request_card<'a>(&self, proposal: &Proposal) -> Element<'a, Message> {
        let can_review = !self.modal_is_open() && !self.window_exit.update_prepared;
        automation_request_card_view(&self.proposal_request_props(proposal, can_review))
    }

    /// What opens the review of `proposal`, while one may open.
    fn review_message(&self, proposal: &Proposal) -> Option<Message> {
        (!self.modal_is_open() && !self.window_exit.update_prepared).then_some(
            Message::AutomationApproval(Action::Open {
                id: proposal.id(),
                revision: proposal.revision(),
            }),
        )
    }

    /// A request whose conversation no pane here holds, such as one closed
    /// since it asked: a notice heading the workspace, since there is no
    /// conversation to show it in.
    pub(super) fn automation_request_notice(&self) -> Element<'_, Message> {
        let mut requests = self.unplaced_automation_requests();
        let Some(proposal) = requests.next() else {
            return iced::widget::Space::new().height(Length::Shrink).into();
        };
        let more = requests.count();
        let asked = self.unplaced_request_origin(proposal);
        let severity = NoticeSeverity::Warning;
        let (title, detail, review_name) = match proposal {
            Proposal::Automation(automation) => (
                format!("Bot requested: {}", automation.definition.name),
                format!("{asked} {}", request_starts(automation)),
                format!(
                    "Review the request to turn on {}",
                    automation.definition.name
                ),
            ),
            Proposal::Command(command) => (
                format!("Command requested: {}", command.definition.name),
                format!(
                    "{asked} {}",
                    command_change_summary(
                        command,
                        &self.commands.rows,
                        self.commands.catalog == crate::command_ui::Catalog::Read,
                    )
                ),
                format!(
                    "Review the request to save command {}",
                    command.definition.name
                ),
            ),
        };
        let [title, detail, review_name] = [title, detail, review_name].map(shown_line);
        notice_surface(
            severity,
            widget::column::with_children(vec![notice_body(title), notice_surface_details(detail)])
                .push_maybe(more_requests(more).map(notice_surface_details))
                .spacing(space::XXS)
                .width(Length::Fill)
                .into(),
            Some(
                widget::button::text("Review request")
                    .id(widget::Id::new("automation-request.review"))
                    .name(review_name)
                    .class(notice_surface_button())
                    .on_press_maybe(self.review_message(proposal))
                    .into(),
            ),
        )
    }

    /// The title of the conversation that asked for `proposal`, where this
    /// window has read it.
    fn request_asker_title(&self, proposal: &Proposal) -> Option<&str> {
        self.automation_approval
            .askers
            .get(&proposal.asker_lineage()?)?
            .title
            .as_deref()
    }

    /// Who asked for `proposal`, which no open pane shows.
    fn unplaced_request_origin(&self, proposal: &Proposal) -> String {
        self.request_asker_title(proposal).map_or_else(
            || "Asked by a chat that isn't open here.".to_owned(),
            |title| format!("Asked by “{title}”, which isn't open here."),
        )
    }

    /// Whether an open pane here shows `proposal`.
    fn request_has_pane(&self, proposal: &Proposal) -> bool {
        self.automation_approval
            .request_cards
            .get(&proposal.id())
            .and_then(|card| self.card_state(*card))
            .is_some_and(|card| card.existence.is_open())
    }

    /// The pending requests that no open pane here shows, oldest first
    /// (matching the active project for automations, or any workspace for
    /// saved commands).
    fn unplaced_automation_requests(&self) -> impl Iterator<Item = &Proposal> {
        let active_repository = self.approval_repository();
        self.automation_approval
            .available
            .iter()
            .filter(move |proposal| {
                let scope_matches = match proposal.repository() {
                    Some(repository) => active_repository == Some(repository),
                    None => true,
                };
                scope_matches && !self.request_has_pane(proposal)
            })
    }

    /// A timer runs only while a focused window owes a read it could not
    /// make at once. Otherwise the daemon says when there is something new.
    pub(super) fn automation_approval_subscription(&self) -> Subscription<Message> {
        if self.refresh_ui.watching() && self.automation_approval_read_owed() {
            cosmic::iced::time::every(
                self.automation_approval
                    .retry_interval(&self.approval_repositories()),
            )
            .map(|_| Message::AutomationApproval(Action::Tick))
        } else {
            Subscription::none()
        }
    }

    /// Whether what this window offers may be out of date: it has not read
    /// the projects it lists (and saved commands once watched) since the daemon
    /// last said their requests changed.
    fn automation_approval_read_owed(&self) -> bool {
        let state = &self.automation_approval;
        // Runs after every update, so it compares in place rather than
        // gathering the listed projects again.
        let projects = &self.sidebar_model.projects;
        (!projects.is_empty() || state.command_changes > 0)
            && !state.read_for.as_ref().is_some_and(|(read, changes)| {
                // As bytes, which `approval_repositories` tells them apart
                // by: comparing paths walks their components.
                let listed = |repository: &Path| {
                    projects
                        .iter()
                        .any(|project| project.repository.as_os_str() == repository.as_os_str())
                };
                let was_read = |repository: &Path| {
                    read.iter()
                        .any(|read| read.as_os_str() == repository.as_os_str())
                };
                *changes == state.changes
                    && projects.iter().all(|project| was_read(&project.repository))
                    && read.iter().all(|repository| listed(repository))
            })
    }

    /// The daemon said saved-command proposals changed, or this window just
    /// started watching them.
    pub(super) fn command_requests_changed(&mut self) -> Task<Message> {
        self.automation_approval.failed_reads = None;
        self.automation_approval.command_changes =
            self.automation_approval.command_changes.wrapping_add(1);
        self.automation_approval.changes = self.automation_approval.changes.wrapping_add(1);
        self.read_owed_automation_requests()
    }

    /// The daemon said the pending requests of the project at `repository`
    /// changed, or, with none, that it may have missed saying so for any
    /// project, as when this window began watching or could not. A focused
    /// window that lists that project reads them at once, unless reads keep
    /// failing and the daemon has not been heard from since.
    pub(super) fn automation_requests_changed(
        &mut self,
        repository: Option<&Path>,
    ) -> Task<Message> {
        if repository.is_some_and(|repository| {
            !self
                .sidebar_model
                .projects
                .iter()
                .any(|project| project.repository == repository)
        }) {
            // A project this window does not list: listing it reads it.
            return Task::none();
        }
        if repository.is_some() {
            // The daemon was just heard from.
            self.automation_approval.failed_reads = None;
        } else if self.automation_approval.command_changes == 0 {
            // An unscoped refresh (watch start or reconnect) covers saved
            // commands too, even before a project is listed.
            self.automation_approval.command_changes = 1;
        }
        self.automation_approval.changes = self.automation_approval.changes.wrapping_add(1);
        self.read_owed_automation_requests()
    }

    /// Reads pending requests now if this window owes a read and can make it:
    /// after anything that could have changed the projects it lists, ended
    /// what held a read off, or made one owed. Reads that keep failing are
    /// left to the subscription's slower retries.
    pub(super) fn read_owed_automation_requests(&mut self) -> Task<Message> {
        if self.refresh_ui.watching()
            && self.automation_approval_read_owed()
            && self
                .automation_approval
                .failed_reads(&self.approval_repositories())
                == 0
        {
            self.update_automation_approval(Action::Tick)
        } else {
            Task::none()
        }
    }

    pub(super) fn adopt_automation_approval_keyboard_nav(&mut self, restore: bool) -> bool {
        if !self.automation_approval_open() {
            return false;
        }
        self.automation_approval.restore_keyboard_nav = Some(restore);
        true
    }

    pub(super) fn cancel_automation_approval(&mut self) -> Task<Message> {
        let Some(proposal) = self.automation_approval.proposal.as_ref() else {
            return Task::none();
        };
        let action = Action::Dismiss {
            id: proposal.id(),
            revision: proposal.revision(),
            generation: self.automation_approval.generation,
        };
        self.update_automation_approval(action)
    }

    /// The control the open approval last gave the keyboard.
    pub(super) fn automation_approval_focus(&self) -> Option<widget::Id> {
        let state = &self.automation_approval;
        state.proposal.is_some().then(|| state.focused())
    }

    pub(super) fn automation_approval_open(&self) -> bool {
        self.automation_approval.proposal.is_some()
    }

    /// The request the open review is about.
    pub(super) fn automation_approval_asking(&self) -> Option<uuid::Uuid> {
        self.automation_approval.proposal.as_ref().map(Proposal::id)
    }

    fn approval_action_is_current(&self, id: uuid::Uuid, revision: u64, generation: u64) -> bool {
        !self.window_exit.update_prepared
            && self.update_ui.confirmation.is_none()
            && !self.automation_approval.deciding
            && self.automation_approval.generation == generation
            && self
                .automation_approval
                .proposal
                .as_ref()
                .is_some_and(|proposal| proposal.id() == id && proposal.revision() == revision)
    }

    fn close_automation_approval(&mut self) -> Task<Message> {
        let state = &mut self.automation_approval;
        state.proposal = None;
        state.prompt = PromptReview::default();
        state.generation = state.generation.wrapping_add(1);
        self.show_bot_images();
        let state = &mut self.automation_approval;
        if let Some(restore) = state.restore_keyboard_nav.take() {
            self.core.set_keyboard_nav(restore);
        }
        if self.window_exit.update_prepared || self.update_ui.confirmation.is_some() {
            return Task::none();
        }
        self.focus_after_closing(ModalLayer::AutomationApproval)
    }

    pub(super) fn update_automation_approval(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Tick => {
                if self.modal_is_open()
                    || self.automation_approval.reading
                    || self.chrome_ui.workspace_preview_since.is_some()
                {
                    return Task::none();
                }
                let repositories = self.approval_repositories();
                if repositories.is_empty() && self.automation_approval.command_changes == 0 {
                    return Task::none();
                }
                self.automation_approval.reading_for =
                    Some((repositories.clone(), self.automation_approval.changes));
                self.automation_approval.reading = true;
                self.automation_approval.generation =
                    self.automation_approval.generation.wrapping_add(1);
                let generation = self.automation_approval.generation;
                let reader = Arc::clone(&self.automation_approval.reader);
                let context = transport::Context::capture();
                let scoped = context.is_scoped();
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        // A read that panicked may have left a reply unread.
                        let mut reader = reader.lock().unwrap_or_else(|poisoned| {
                            let mut reader = poisoned.into_inner();
                            *reader = None;
                            reader
                        });
                        with_connection(
                            &mut reader,
                            || context.connect(Activity::ViewApprovals),
                            |client| pending_proposals(client, &repositories),
                            |error| {
                                request_failure::message(error, Activity::ViewApprovals, scoped)
                            },
                        )
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::AutomationApproval(Action::Read {
                        generation,
                        result: Arc::new(result),
                    })
                })
            }
            Action::Read { generation, result } => {
                if generation != self.automation_approval.generation {
                    return Task::none();
                }
                self.automation_approval.reading = false;
                let read_for = self.automation_approval.reading_for.take();
                let Ok(pending) = result.as_ref() else {
                    // The read stays owed, and is tried again less often.
                    if let Some((repositories, _)) = read_for {
                        let failed = self
                            .automation_approval
                            .failed_reads(&repositories)
                            .saturating_add(1);
                        self.automation_approval.failed_reads = Some((repositories, failed));
                    }
                    return Task::none();
                };
                // Not offered now, so still owed for when it can be.
                if self.modal_is_open()
                    || !self.refresh_ui.watching()
                    || self.chrome_ui.workspace_preview_since.is_some()
                {
                    return Task::none();
                }
                if pending.unread.is_empty() && !pending.commands_unread {
                    self.automation_approval.failed_reads = None;
                    self.automation_approval.read_for = read_for;
                } else if let Some((repositories, _)) = read_for {
                    // A source that refused stays owed, tried again less
                    // often; what was read of it before stays offered.
                    let failed = self
                        .automation_approval
                        .failed_reads(&repositories)
                        .saturating_add(1);
                    self.automation_approval.failed_reads = Some((repositories, failed));
                }
                let kept = self
                    .automation_approval
                    .available
                    .iter()
                    .filter(|proposal| match proposal.repository() {
                        Some(repository) => pending
                            .unread
                            .iter()
                            .any(|unread| unread.as_path() == repository),
                        None => pending.commands_unread,
                    });
                let mut seen = HashSet::new();
                let mut available: Vec<Proposal> = pending
                    .proposals
                    .iter()
                    .chain(kept)
                    .filter(|proposal| self.offers(proposal) && seen.insert(proposal.id()))
                    .cloned()
                    .collect();
                // A request kept from a source that refused keeps the
                // sessions its conversation was last found under.
                let previous = std::mem::take(&mut self.automation_approval.askers);
                let mut askers = pending.askers.clone();
                for proposal in &available {
                    if let Some(parent) = proposal.asker_lineage()
                        && !askers.contains_key(&parent)
                        && let Some(asker) = previous.get(&parent)
                    {
                        askers.insert(parent, asker.clone());
                    }
                }
                self.automation_approval.askers = askers;
                if !pending.commands_unread {
                    self.automation_approval.replaced = pending.replaced.clone();
                }
                available.sort_by_key(|proposal| (proposal.created_ms(), proposal.id()));
                self.automation_approval.available = available;
                self.automation_approval.sessions_read = None;
                self.reproject_automation_requests();
                // Requests changed during the read, or another project is listed.
                self.read_owed_automation_requests()
            }
            Action::Open { id, revision } => {
                if self.window_exit.update_prepared
                    || self.modal_is_open()
                    || self.chrome_ui.workspace_preview_since.is_some()
                {
                    return Task::none();
                }
                let Some(proposal) = self
                    .automation_approval
                    .available
                    .iter()
                    .find(|proposal| {
                        proposal.id() == id
                            && proposal.revision() == revision
                            && self.offers(proposal)
                    })
                    .cloned()
                else {
                    return Task::none();
                };
                self.automation_approval.generation =
                    self.automation_approval.generation.wrapping_add(1);
                self.automation_approval.reading = false;
                self.automation_approval.models = self.automation_models();
                self.automation_approval.prompt = match &proposal {
                    Proposal::Command(command) => PromptReview::new(
                        &command.definition.prompt,
                        self.automation_approval
                            .replaced
                            .get(&command.id)
                            .map(|former| former.prompt.as_str()),
                    ),
                    Proposal::Automation(automation) => PromptReview::of(&automation.definition),
                };
                let changes_command = matches!(
                    &proposal,
                    Proposal::Command(command)
                        if matches!(command.change, crate::commands::Change::Edit { .. })
                );
                self.automation_approval.proposal = Some(proposal);
                self.show_bot_images();
                self.automation_approval.focus = 0;
                self.automation_approval.error = None;
                self.automation_approval.restore_keyboard_nav = Some(self.core.keyboard_nav());
                self.core.set_keyboard_nav(false);
                Task::batch([
                    approval_focus(self.automation_approval.generation, 0),
                    // Which automations would follow a changed command.
                    if changes_command {
                        self.read_command_users()
                    } else {
                        Task::none()
                    },
                ])
            }
            Action::OpenImage(at) => {
                let images = self.automation_approval.prompt.images.clone();
                self.open_shelf_images(&images, at)
            }
            Action::Dismiss {
                id,
                revision,
                generation,
            } => {
                if !self.approval_action_is_current(id, revision, generation) {
                    return Task::none();
                }
                // Dismissal is local navigation. The immutable pending proposal
                // stays available for another review; no daemon decision runs.
                if let Some(proposal) = self.automation_approval.proposal.clone() {
                    let available = &mut self.automation_approval.available;
                    match available
                        .iter_mut()
                        .find(|offered| offered.id() == proposal.id())
                    {
                        Some(offered) => *offered = proposal,
                        None => available.push(proposal),
                    }
                }
                self.automation_approval.error = None;
                self.reproject_automation_requests();
                self.close_automation_approval()
            }
            Action::Decide {
                id,
                revision,
                generation,
                approved,
            } => {
                if !self.approval_action_is_current(id, revision, generation) {
                    return Task::none();
                }
                let state = &mut self.automation_approval;
                if approved && state.prompt.unseen().is_some() {
                    return Task::none();
                }
                let is_command = state.proposal.as_ref().is_some_and(Proposal::is_command);
                state.deciding = true;
                state.error = None;
                let generation = state.generation;
                let context = transport::Context::capture();
                cosmic::task::future(async move {
                    let result = tokio::task::spawn_blocking(move || {
                        if is_command {
                            match context.command(crate::commands::Request::ResolveProposal {
                                id,
                                revision,
                                approved,
                            })? {
                                crate::commands::Response::Proposal(proposal) => {
                                    Ok(Proposal::Command(proposal))
                                }
                                crate::commands::Response::Refused(error) => Err(error.to_string()),
                                _ => Err("Unexpected command approval result".into()),
                            }
                        } else {
                            match context.request(Request::ResolveProposal {
                                id,
                                revision,
                                approved,
                                shown_images: true,
                            })? {
                                Response::Proposal(proposal) => Ok(Proposal::Automation(proposal)),
                                _ => Err("Unexpected automation approval result".into()),
                            }
                        }
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()));
                    Message::AutomationApproval(Action::Finished {
                        generation,
                        result: Arc::new(result),
                    })
                })
            }
            Action::Finished { generation, result } => {
                let state = &mut self.automation_approval;
                if generation != state.generation || !state.deciding {
                    return Task::none();
                }
                state.deciding = false;
                let verified = result
                    .as_ref()
                    .as_ref()
                    .map_err(|error| error.to_string())
                    .and_then(|receipt| {
                        let mut expected = state
                            .proposal
                            .clone()
                            .ok_or_else(|| "No proposal is being reviewed".to_owned())?;
                        expected.set_state(receipt.state());
                        if receipt.state().is_pending() || &expected != receipt {
                            Err(
                                "The background service did not return the exact resolved approval receipt"
                                    .to_owned(),
                            )
                        } else {
                            Ok(receipt)
                        }
                    });
                match verified {
                    Ok(receipt) => {
                        let refresh_commands =
                            receipt.is_command() && receipt.state().approved().is_some();
                        self.status = Some(match (receipt, receipt.state()) {
                            (Proposal::Automation(automation), ProposalState::Approved { .. }) => {
                                TransientNotice::success(
                                    Raised::Asked,
                                    shown_line(format!(
                                        "Turned on bot {}",
                                        automation.definition.name
                                    )),
                                )
                            }
                            (Proposal::Automation(_), _) => TransientNotice::success(
                                Raised::Asked,
                                "Request declined; no bot was created",
                            ),
                            (Proposal::Command(command), ProposalState::Approved { .. }) => {
                                TransientNotice::success(
                                    Raised::Asked,
                                    shown_line(format!(
                                        "Saved command {}",
                                        command.definition.name
                                    )),
                                )
                            }
                            (Proposal::Command(_), _) => TransientNotice::success(
                                Raised::Asked,
                                "Command request declined; no command was saved",
                            ),
                        });
                        let id = receipt.id();
                        state.available.retain(|offered| offered.id() != id);
                        self.reproject_automation_requests();
                        let close = self.close_automation_approval();
                        if refresh_commands {
                            Task::batch([
                                close,
                                self.update_commands(super::command_ui::Action::Changed),
                            ])
                        } else {
                            close
                        }
                    }
                    Err(error) => {
                        // An Enter held on the decision does not dismiss
                        // the failure it reports.
                        self.input_focus.held_key.forget();
                        state.error = Some(error.to_string());
                        state.focus = 0;
                        approval_focus(state.generation, 0)
                    }
                }
            }
        }
    }

    pub(super) fn automation_approval_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        let proposal = self.automation_approval.proposal.as_ref()?;
        if self.update_ui.confirmation.is_some() {
            return None;
        }
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        if !self.approval_action_is_current(
            proposal.id(),
            proposal.revision(),
            self.automation_approval.generation,
        ) {
            return Some(Task::none());
        }
        let key = match key {
            keyboard::Key::Named(key) => key,
            _ => return Some(Task::none()),
        };
        use keyboard::key::Named;
        if matches!(key, Named::Tab | Named::ArrowLeft | Named::ArrowRight) {
            // The two answers and "Not now", and the images after them.
            let stops = 3 + self.automation_approval.prompt.images.len();
            let backwards = *key == Named::ArrowLeft || (*key == Named::Tab && modifiers.shift());
            self.automation_approval.focus =
                (self.automation_approval.focus + if backwards { stops - 1 } else { 1 }) % stops;
            return Some(
                iced::widget::operation::focus(self.automation_approval.focused())
                    .map(cosmic::Action::App),
            );
        }
        if *key == Named::Enter
            && !captured
            && !modifiers.control()
            && !modifiers.alt()
            && !modifiers.logo()
            // Only an Enter pressed on this approval answers it, not one
            // held from the approval it replaced.
            && self.input_focus.held_key.admits(
                event,
                held_key::Surface::AutomationApproval(self.automation_approval.generation),
            )
        {
            if let Some(at) = self.automation_approval.focus.checked_sub(3) {
                return Some(self.update_automation_approval(Action::OpenImage(at)));
            }
            let action = if self.automation_approval.focus == 0 {
                Action::Dismiss {
                    id: proposal.id(),
                    revision: proposal.revision(),
                    generation: self.automation_approval.generation,
                }
            } else {
                Action::Decide {
                    id: proposal.id(),
                    revision: proposal.revision(),
                    generation: self.automation_approval.generation,
                    approved: self.automation_approval.focus == 2,
                }
            };
            return Some(self.update_automation_approval(action));
        }
        Some(Task::none())
    }

    pub(super) fn automation_approval_dialog(&self) -> Option<Element<'_, Message>> {
        let state = &self.automation_approval;
        let proposal = state.proposal.as_ref()?;
        let accounts = self.automation_account_choices();
        let models = &state.models;
        let mut shown = Shown {
            revealed: state.prompt.revealed,
        };
        let asker = self.request_asker_title(proposal).map_or_else(
            || "Asked for by an agent.".to_owned(),
            |title| format!("Asked for by “{title}”."),
        );
        let (title, asked, allows, warnings, cards, instructions, approve_label) = match proposal {
            Proposal::Automation(automation) => {
                let definition = &automation.definition;
                let calendar = crate::ui_controls::Calendar::now();
                let review = crate::automation_ui::RequestReview::new(
                    automation, &accounts, models, &calendar,
                );
                shown.revealed |= review.revealed;
                (
                    format!("Turn on “{}”?", definition.name),
                    asker,
                    review.allows.clone(),
                    (state.prompt.unseen() == Some(Unseen::Failed))
                        .then(|| Unseen::FAILED.to_owned())
                        .into_iter()
                        .collect(),
                    vec![review.view()],
                    (
                        "Instructions",
                        widget::column::with_capacity(2)
                            .spacing(space::M)
                            .width(Length::Fill)
                            .push(notice_body(state.prompt.shown(&definition.prompt)))
                            .push_maybe(state.prompt.picture_row())
                            .into(),
                    ),
                    "Turn on",
                )
            }
            Proposal::Command(command) => {
                let definition = &command.definition;
                let former = state.replaced.get(&command.id);
                let review = crate::command_ui::CommandReview::new(
                    command_name(command, former, &self.commands.rows).unwrap_or_default(),
                    definition,
                    former,
                    &accounts,
                    models,
                );
                shown.revealed |= review.revealed;
                let asked = match former {
                    Some(_) => format!("{asker} Anything not shown here stays as it is."),
                    None => asker,
                };
                let mut warnings: Vec<String> = Vec::with_capacity(2);
                warnings.extend(
                    command_comparison_warning(
                        command.change,
                        former.is_some(),
                        &self.commands.rows,
                    )
                    .map(str::to_owned),
                );
                if let crate::commands::Change::Edit { command, .. } = command.change {
                    let known = self.commands.rows.iter().any(|row| row.id == command);
                    if !known && self.commands.catalog == crate::command_ui::Catalog::Read {
                        warnings.push("That command was removed since.".to_owned());
                    }
                    warnings.extend(
                        crate::commands::Followers::of(self.commands.users(command)).unattended(),
                    );
                }
                (
                    command_question(command, former, &self.commands.rows),
                    asked,
                    (command.requested.variants != definition.variants).then(|| {
                        "Its permissions are limited to what the agent that asked may do."
                            .to_owned()
                    }),
                    warnings,
                    review.view(),
                    match &state.prompt.changes {
                        Some(changes) => ("Instructions", prompt_changes_view(changes)),
                        None => (
                            if former.is_some() {
                                "Instructions, unchanged"
                            } else {
                                "Instructions"
                            },
                            notice_body(state.prompt.shown(&definition.prompt)),
                        ),
                    },
                    "Save",
                )
            }
        };
        let (title, asked) = (shown.line(title), shown.line(asked));
        // Names an agent wrote may be long, and written out far longer. Such a
        // question scrolls with the rest rather than take the room of it.
        let pinned = title.chars().count() + asked.chars().count() <= PINNED_QUESTION;
        let head = widget::column::with_children(vec![
            design::title(title)
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
            design::description(asked).into(),
        ])
        .spacing(design::rhythm::TITLE_TO_DESCRIPTION)
        .width(Length::Fill);
        let mut content = widget::column::with_capacity(cards.len() + 6).spacing(space::L);
        let head = if pinned {
            Some(head)
        } else {
            content = content.push(head);
            None
        };
        // Above everything it is said of.
        for warning in warnings {
            content = content.push(notice_warning(shown.line(warning)));
        }
        if shown.revealed {
            content = content.push(notice_warning(crate::hidden_text::NOTE));
        }
        if let Some(allows) = allows {
            content = content.push(
                design::body(shown.line(allows))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill),
            );
        }
        // Last, since they may be long and their lines can read as anything.
        let (titled, instructions) = instructions;
        let content = content.extend(cards).push(crate::settings_widgets::headed(
            titled,
            crate::settings_widgets::card(vec![instructions]),
        ));
        let decision = |approved| {
            Message::AutomationApproval(Action::Decide {
                id: proposal.id(),
                revision: proposal.revision(),
                generation: state.generation,
                approved,
            })
        };
        let dismiss = Message::AutomationApproval(Action::Dismiss {
            id: proposal.id(),
            revision: proposal.revision(),
            generation: state.generation,
        });
        // Away from the answers: it gives none.
        let not_now = crate::ui_controls::button::secondary("Not now")
            .id(approval_control_id(state.generation, "dismiss"))
            .on_press_maybe((!state.deciding).then(|| dismiss.clone()));
        let unseen = state.prompt.unseen();
        let mut approve = crate::ui_controls::button::primary(approve_label)
            .id(approval_control_id(state.generation, "approve"))
            .on_press_maybe((!state.deciding && unseen.is_none()).then(|| decision(true)));
        if let Some(unseen) = unseen {
            approve = approve.disabled_reason(unseen.says());
        }
        let controls = dialog_ui::closing_actions(
            Some(not_now.into()),
            [
                crate::ui_controls::button::secondary("Decline")
                    .id(approval_control_id(state.generation, "decline"))
                    .on_press_maybe((!state.deciding).then(|| decision(false)))
                    .into(),
                approve.into(),
            ],
        );
        // Why the answer failed stays beside the way to give it again, however
        // far the request is scrolled.
        let error = state
            .error
            .as_deref()
            .map(|error| failure(Shown::default().text(error).into_owned()));
        let controls = widget::column::with_capacity(2)
            .push_maybe(error)
            .push(controls)
            .spacing(space::S);
        // The request scrolls; the decision stays in reach at any window size
        // and interface scale.
        let (width, height) = (600.0, dialog_ui::MAX_HEIGHT);
        let overlay = dialog_ui::overlay(
            match head {
                Some(head) => dialog_ui::headed_scrolling_surface_with_actions(
                    head, content, controls, width, height,
                ),
                None => dialog_ui::scrolling_surface_with_actions(content, controls, width, height),
            },
            (!state.deciding).then_some(dismiss),
            1.0,
        );
        // Reset unnamed pointer state for each review. Named button state is
        // restored outside keyed diff, so those IDs also carry this generation.
        Some(
            iced::widget::keyed::Column::with_children([(state.generation, overlay)])
                .width(Length::Fill)
                .height(Length::Fill)
                .into(),
        )
    }
}

/// The most characters of a request's question and of who asks it that stay
/// above what scrolls: a few lines in the smallest window.
const PINNED_QUESTION: usize = 240;

fn approval_control_id(generation: u64, role: &str) -> widget::Id {
    widget::Id::new(format!("automation-approval.{generation}.{role}"))
}

fn approval_focus(generation: u64, index: usize) -> Task<Message> {
    iced::widget::operation::focus(approval_control_at(generation, index)).map(cosmic::Action::App)
}

fn approval_control_at(generation: u64, index: usize) -> widget::Id {
    approval_control_id(
        generation,
        match index {
            0 => "dismiss",
            1 => "decline",
            _ => "approve",
        },
    )
}

#[cfg(test)]
pub(super) mod tests {
    mod authority;

    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Origin, Spec, Surface, Target},
        automations::{
            Definition, DirectoryIdentity, Schedule, SchedulePattern, SessionMode, When,
        },
    };

    /// Asks `app` to approve an automation.
    pub(in crate::app) fn ask(app: &mut Cagents) {
        app.automation_approval.proposal = Some(Proposal::from(proposal()));
    }

    fn proposal() -> crate::automations::Proposal {
        let definition = Definition {
            name: "Weekday recap".into(),
            prompt: "Review only the approved project".into(),
            agent: Spec {
                provider: Provider::Codex,
                account: Some("codex/system".parse().unwrap()),
                target: Target {
                    repository: "/fixture".into(),
                    directory: "/fixture".into(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: Some("offline".into()),
                reasoning_effort: Some("low".into()),
                permission_mode: None,
            },
            when: When::Schedule(Schedule {
                timezone: "America/Vancouver".into(),
                pattern: SchedulePattern::Weekdays {
                    hour: 9,
                    minute: 30,
                },
            }),
            visibility: None,
            session_mode: SessionMode::Fresh,
            reuse_minutes: None,
            account_chosen: false,
            command: None,
            precheck: None,
            builtin: None,
            bot: Default::default(),
        };
        crate::automations::Proposal {
            id: uuid::Uuid::new_v4(),
            revision: 1,
            owner: Origin::User,
            requested: definition.clone(),
            definition,
            target_identity: DirectoryIdentity {
                device: 1,
                inode: 2,
            },
            channel_title: None,
            created_ms: 1,
            state: ProposalState::Pending,
        }
    }

    fn command_proposal(owner: crate::agent_execution::Lineage) -> crate::commands::Proposal {
        let definition = crate::commands::Definition {
            name: "Ship checklist".into(),
            description: "Verify release checklist before tagging".into(),
            accepts: crate::commands::Accepts::Nothing,
            prompt: "Check formatting, tests, and changelog.".into(),
            input_label: None,
            variants: vec![crate::commands::Variant {
                provider: Provider::Codex,
                model: Some("offline".into()),
                reasoning_effort: Some("low".into()),
                permission_mode: Some("full-access".into()),
            }],
            accounts: crate::commands::Accounts::Auto,
            session: crate::commands::Session::Foreground,
        };
        crate::commands::Proposal {
            id: uuid::Uuid::new_v4(),
            revision: 1,
            owner,
            change: crate::commands::Change::Create,
            requested: definition.clone(),
            definition,
            created_ms: 5,
            state: ProposalState::Pending,
        }
    }

    /// Pending-request reads reuse one connection, and reach a restarted
    /// daemon on the read that finds the old connection closed.
    #[test]
    fn approval_reads_reuse_one_connection_and_replace_one_that_closed() {
        struct Connection(u32);
        let refused = || ControlError::Remote {
            code: crate::terminal_ipc::ProtocolErrorCode::TerminalUnavailable,
            message: "refused".into(),
            retryable: false,
        };
        let never = || -> Result<Connection, String> { panic!("no new connection") };
        let mut slot = None;
        let mut connects = 0;
        let mut connect = |id| {
            connects += 1;
            Ok(Connection(id))
        };
        let read = |connection: &mut Connection| Ok::<_, ControlError>(connection.0);

        assert_eq!(
            with_connection(&mut slot, || connect(1), read, |error| error.to_string()),
            Ok(1)
        );
        for _ in 0..3 {
            assert_eq!(
                with_connection(&mut slot, never, read, |error| error.to_string()),
                Ok(1)
            );
        }
        // The daemon answered with a refusal, so its connection still serves.
        let refusal = with_connection(
            &mut slot,
            never,
            |_: &mut Connection| Err::<u32, _>(refused()),
            |error| error.to_string(),
        );
        assert!(refusal.unwrap_err().contains("refused"));
        assert!(matches!(slot, Some(Connection(1))));

        // The daemon restarted: the kept connection is closed, and a new one
        // reads in the same turn.
        let closed_unless_new = |connection: &mut Connection| match connection.0 {
            1 => Err(ControlError::ConnectionClosed),
            id => Ok(id),
        };
        assert_eq!(
            with_connection(
                &mut slot,
                || connect(2),
                closed_unless_new,
                |error| error.to_string()
            ),
            Ok(2)
        );
        assert_eq!(
            with_connection(&mut slot, never, read, |error| error.to_string()),
            Ok(2)
        );

        // A daemon too slow to answer is not asked again on another
        // connection; the next read connects afresh.
        let slow = |_: &mut Connection| {
            Err::<u32, _>(ControlError::ReplyTimeout {
                timeout: Duration::from_secs(5),
                error: crate::terminal_ipc::FrameError::Io(std::io::ErrorKind::TimedOut.into()),
            })
        };
        assert!(with_connection(&mut slot, never, slow, |error| error.to_string()).is_err());
        assert!(slot.is_none());

        // A new connection that fails is not tried again until the next read.
        slot = None;
        let closed = |_: &mut Connection| Err::<u32, _>(ControlError::ConnectionClosed);
        assert!(
            with_connection(&mut slot, || connect(3), closed, |error| error.to_string()).is_err()
        );
        assert!(slot.is_none());
        assert!(
            with_connection(
                &mut slot,
                || Err::<Connection, _>("no background service".into()),
                read,
                |error| error.to_string()
            )
            .is_err()
        );
        assert!(slot.is_none());
        assert_eq!(connects, 3);
    }

    fn list_project(app: &mut Cagents, repository: &str) {
        app.sidebar_model.projects.push(
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                repository.into(),
                repository.into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
    }

    /// A window reads the pending requests of every project it lists, when
    /// it starts listing one and when the daemon says they changed, never on
    /// a timer that runs while nothing does. A read it could not make or
    /// apply stays owed.
    #[test]
    fn approval_reads_follow_the_daemon_instead_of_polling() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        for repository in ["/fixture", "/second"] {
            list_project(&mut app, repository);
        }
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        let finish =
            |app: &mut Cagents, result: Result<Vec<crate::automations::Proposal>, String>| {
                assert!(app.automation_approval.reading, "a read is in flight");
                let generation = app.automation_approval.generation;
                drop(app.update_automation_approval(Action::Read {
                    generation,
                    result: Arc::new(result.map(|items| {
                        Pending::from(items.into_iter().map(Proposal::from).collect::<Vec<_>>())
                    })),
                }));
            };
        let reads = |app: &mut Cagents| {
            let generation = app.automation_approval.generation;
            drop(app.read_owed_automation_requests());
            app.automation_approval.generation != generation
        };

        // Nothing read yet: every project listed is read.
        assert!(app.automation_approval_read_owed());
        assert!(reads(&mut app));
        assert_eq!(
            app.automation_approval.reading_for.as_ref().unwrap().0,
            [PathBuf::from("/fixture"), PathBuf::from("/second")]
        );
        finish(&mut app, Ok(Vec::new()));
        assert!(!app.automation_approval_read_owed());
        assert!(!reads(&mut app), "nothing changed, so nothing is read");

        // A project this window does not list is not read.
        drop(app.automation_requests_changed(Some(Path::new("/elsewhere"))));
        assert!(!app.automation_approval.reading);
        assert!(!app.automation_approval_read_owed());

        // Another listed project's change is read at once and offered,
        // though the workspace shows a different one.
        drop(app.automation_requests_changed(Some(Path::new("/second"))));
        let mut second = proposal();
        second.definition.agent.target.repository = "/second".into();
        finish(&mut app, Ok(vec![second.clone()]));
        assert_eq!(
            app.automation_approval.available,
            vec![Proposal::from(second)]
        );
        assert!(!app.automation_approval_read_owed());

        // A change during a read is read again as soon as it lands.
        drop(app.automation_requests_changed(Some(Path::new("/fixture"))));
        drop(app.automation_requests_changed(Some(Path::new("/fixture"))));
        finish(&mut app, Ok(vec![proposal()]));
        assert!(app.automation_approval_read_owed());
        finish(&mut app, Ok(Vec::new()));
        assert!(app.automation_approval.available.is_empty());
        assert!(!app.automation_approval_read_owed());

        // A daemon that cannot be reached is tried less and less often, on
        // the subscription's timer rather than at every chance.
        let interval = |app: &Cagents| {
            app.automation_approval
                .retry_interval(&app.approval_repositories())
                .as_secs()
        };
        drop(app.automation_requests_changed(Some(Path::new("/fixture"))));
        let mut intervals = Vec::new();
        for _ in 0..4 {
            finish(&mut app, Err("no background service".into()));
            assert!(app.automation_approval_read_owed());
            intervals.push(interval(&app));
            assert!(!reads(&mut app), "a failing read waits for its retry");
            drop(app.automation_requests_changed(None));
            assert!(!app.automation_approval.reading, "so does watching again");
            drop(app.update_automation_approval(Action::Tick));
        }
        assert_eq!(intervals, [4, 8, 16, 16]);
        finish(&mut app, Err("no background service".into()));

        // Listing another project is read at once, and the daemon telling of
        // a change shows it is back.
        list_project(&mut app, "/third");
        assert_eq!(interval(&app), 2);
        assert!(reads(&mut app));
        finish(&mut app, Err("no background service".into()));
        drop(app.automation_requests_changed(Some(Path::new("/third"))));
        assert!(app.automation_approval.reading);
        finish(&mut app, Ok(Vec::new()));
        assert_eq!(interval(&app), 2);
        assert!(!app.automation_approval_read_owed());

        // Switching the project shown reads nothing: every one is read.
        app.active_workspace = Some("/second".into());
        assert!(!app.automation_approval_read_owed());

        // A read that lands while the window is away stays owed, and is
        // made on its return.
        drop(app.automation_requests_changed(Some(Path::new("/fixture"))));
        app.refresh_ui.focused = false;
        finish(&mut app, Ok(vec![proposal()]));
        assert!(app.automation_approval.available.is_empty());
        assert!(!reads(&mut app), "an unfocused window waits");
        let window = cosmic::iced::window::Id::RESERVED;
        app.core.set_main_window_id(Some(window));
        drop(app.update(Message::RefreshUi(
            super::super::refresh_ui::Action::Focused(window, true),
        )));
        assert!(app.automation_approval.reading, "focus returning reads");
        finish(&mut app, Ok(vec![proposal()]));
        assert!(!app.automation_approval.available.is_empty());
        assert!(!app.automation_approval_read_owed());

        // Watching again after missing what the daemon said owes a read.
        drop(app.automation_requests_changed(None));
        finish(&mut app, Ok(vec![proposal()]));
        assert!(!app.automation_approval_read_owed());
    }

    /// Opening a review discards the read in flight, which stays owed and is
    /// made once the review closes.
    #[test]
    fn a_review_opened_during_a_read_reads_again_when_it_closes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.sidebar_model.projects.push(
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                "/fixture".into(),
                "/fixture".into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        let offered = proposal();
        drop(app.read_owed_automation_requests());
        let generation = app.automation_approval.generation;
        drop(app.update_automation_approval(Action::Read {
            generation,
            result: Arc::new(Ok(vec![Proposal::from(offered.clone())].into())),
        }));
        assert!(!app.automation_approval.available.is_empty());

        drop(app.automation_requests_changed(Some(Path::new("/fixture"))));
        let in_flight = app.automation_approval.generation;
        assert!(app.automation_approval.reading);
        drop(app.update_automation_approval(Action::Open {
            id: offered.id,
            revision: offered.revision,
        }));
        assert!(app.automation_approval_open());
        drop(app.update_automation_approval(Action::Read {
            generation: in_flight,
            result: Arc::new(Ok(Pending::default())),
        }));
        assert!(
            app.automation_approval_read_owed(),
            "the late read is set aside"
        );
        drop(app.read_owed_automation_requests());
        assert!(
            !app.automation_approval.reading,
            "not while the review is open"
        );

        let generation = app.automation_approval.generation;
        drop(app.update(Message::AutomationApproval(Action::Dismiss {
            id: offered.id,
            revision: offered.revision,
            generation,
        })));
        assert!(!app.automation_approval_open());
        assert!(app.automation_approval.reading, "closing the review reads");
    }

    fn key(named: keyboard::key::Named) -> keyboard::Event {
        crate::app::tests::KeyPress::named(named)
            .code(keyboard::key::Code::Tab)
            .event()
    }

    #[test]
    fn pending_requests_require_explicit_review_and_do_not_interrupt_another_project() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.sidebar_model.projects.push(
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                "Fixture".into(),
                "/fixture".into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        app.core.set_keyboard_nav(true);
        let proposal = proposal();
        let mut unrelated = proposal.clone();
        unrelated.definition.agent.target.repository = "/other-project".into();
        drop(app.read_owed_automation_requests());
        drop(app.update_automation_approval(Action::Read {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(vec![Proposal::from(unrelated)].into())),
        }));
        assert!(app.automation_approval.available.is_empty());
        drop(app.automation_requests_changed(Some(Path::new("/fixture"))));
        let task = app.update_automation_approval(Action::Read {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(vec![Proposal::from(proposal.clone())].into())),
        });
        assert!(
            iced::runtime::task::into_stream(task).is_none(),
            "background attention must not move keyboard focus"
        );
        assert!(!app.modal_is_open());
        assert!(app.core.keyboard_nav());
        assert_eq!(
            app.automation_approval.available,
            vec![Proposal::from(proposal.clone())]
        );
        drop(app.update_automation_approval(Action::Open {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        }));
        assert!(!app.automation_approval_open());
        let task = app.update_automation_approval(Action::Open {
            id: proposal.id,
            revision: proposal.revision,
        });
        assert!(app.modal_is_open());
        assert!(!app.core.keyboard_nav());
        assert_eq!(
            super::super::tests::focused_element(app.automation_approval_dialog().unwrap(), task),
            Some(approval_control_id(
                app.automation_approval.generation,
                "dismiss"
            ))
        );
        app.automation_approval.deciding = true;
        let mut declined = proposal.clone();
        declined.state = ProposalState::Declined;
        drop(app.update_automation_approval(Action::Finished {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(Proposal::from(declined))),
        }));
        assert!(!app.automation_approval_open());
        assert!(app.core.keyboard_nav());
        // A read begun before the review is set aside.
        drop(app.update_automation_approval(Action::Read {
            generation: 0,
            result: Arc::new(Ok(vec![Proposal::from(proposal)].into())),
        }));
        assert!(!app.automation_approval_open());
        assert!(app.automation_approval.available.is_empty());
    }

    /// A request shows in the pane of the conversation that asked for it,
    /// which the sidebar marks as waiting for approval until it is decided;
    /// one whose conversation no pane holds heads the workspace instead.
    #[test]
    fn a_request_shows_in_the_conversation_that_asked_and_marks_it_in_the_sidebar() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        list_project(&mut app, "/fixture");
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        let card = app.durable.cards[0].id;
        let session = super::super::notification_ui::card_session(&app.durable.cards[0]).unwrap();
        let mut asked = proposal();
        asked.owner = Origin::Child {
            parent: crate::agent_execution::Lineage(session),
        };
        let mut unplaced = proposal();
        unplaced.created_ms = 2;
        unplaced.owner = Origin::Child {
            parent: crate::agent_execution::Lineage(crate::model::TerminalId::new()),
        };
        drop(app.read_owed_automation_requests());
        drop(
            app.update_automation_approval(Action::Read {
                generation: app.automation_approval.generation,
                result: Arc::new(Ok(vec![
                    Proposal::from(unplaced.clone()),
                    Proposal::from(asked.clone()),
                ]
                .into())),
            }),
        );
        assert_eq!(
            app.automation_approval
                .requests_in(card)
                .map(Proposal::id)
                .collect::<Vec<_>>(),
            [asked.id]
        );
        assert_eq!(app.automation_request_cards(card).len(), 1);
        assert_eq!(
            app.sidebar_state.card_attention(card).state(),
            Some(crate::sidebar::AttentionState::Approval)
        );
        assert_eq!(
            app.unplaced_automation_requests().next().map(Proposal::id),
            Some(unplaced.id)
        );
        // It has a row under its project, which no pane's row is for it.
        let project = app.sidebar_model.projects.last().unwrap().id;
        let rows = |app: &Cagents| {
            app.sidebar_state
                .project_requests(project)
                .iter()
                .map(|request| request.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&app), [unplaced.id]);
        // Another project shown: its unplaced request does not head it.
        list_project(&mut app, "/second");
        app.active_workspace = Some("/second".into());
        assert!(app.unplaced_automation_requests().next().is_none());
        // Its row still opens the review there.
        drop(app.update(Message::Sidebar(SidebarAction::ReviewRequest {
            id: unplaced.id,
            revision: unplaced.revision,
        })));
        let reviewed = app.automation_approval.proposal.clone();
        assert_eq!(reviewed.map(|proposal| proposal.id()), Some(unplaced.id));
        drop(app.update_automation_approval(Action::Dismiss {
            id: unplaced.id,
            revision: unplaced.revision,
            generation: app.automation_approval.generation,
        }));
        app.active_workspace = Some("/fixture".into());

        // Deciding the request takes it and its mark away.
        drop(app.update_automation_approval(Action::Open {
            id: asked.id,
            revision: asked.revision,
        }));
        assert!(app.automation_approval_open());
        app.automation_approval.deciding = true;
        let mut approved = asked.clone();
        approved.state = ProposalState::Approved {
            target: uuid::Uuid::new_v4(),
            revision: 1,
        };
        drop(app.update_automation_approval(Action::Finished {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(Proposal::from(approved))),
        }));
        assert!(!app.automation_approval_open());
        assert!(app.automation_request_cards(card).is_empty());
        assert_ne!(
            app.sidebar_state.card_attention(card).state(),
            Some(crate::sidebar::AttentionState::Approval)
        );
        assert_eq!(
            app.automation_approval.available,
            vec![Proposal::from(unplaced.clone())]
        );
        let request = Proposal::from(unplaced);
        assert_eq!(
            app.unplaced_request_origin(&request),
            "Asked by a chat that isn't open here."
        );
        app.automation_approval.askers.insert(
            request.asker_lineage().unwrap(),
            Asker {
                sessions: Vec::new(),
                title: Some("Tidy the backlog".into()),
            },
        );
        assert_eq!(
            app.unplaced_request_origin(&request),
            "Asked by “Tidy the backlog”, which isn't open here."
        );
        // It keeps its row until it is decided too.
        assert_eq!(rows(&app), [request.id()]);
        app.automation_approval.available.clear();
        app.reproject_automation_requests();
        assert!(rows(&app).is_empty());
    }

    /// A conversation relaunched or recovered since it asked continues under
    /// a new session ID, and its request still shows in its pane. A project
    /// the daemon refused to read this time keeps the requests read of it
    /// before, and stays owed.
    #[test]
    fn a_request_follows_its_conversation_through_a_relaunch_and_survives_a_refused_project() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        list_project(&mut app, "/fixture");
        list_project(&mut app, "/second");
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        let card = app.durable.cards[0].id;
        let current = super::super::notification_ui::card_session(&app.durable.cards[0]).unwrap();
        let first = crate::agent_execution::Lineage(crate::model::TerminalId::new());
        let mut asked = proposal();
        asked.owner = Origin::Child { parent: first };
        let mut elsewhere = proposal();
        elsewhere.definition.agent.target.repository = "/second".into();
        drop(app.read_owed_automation_requests());
        drop(app.update_automation_approval(Action::Read {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(Pending {
                proposals: vec![
                    Proposal::from(asked.clone()),
                    Proposal::from(elsewhere.clone()),
                ],
                unread: Vec::new(),
                commands_unread: false,
                askers: HashMap::from([(
                    first,
                    Asker {
                        sessions: vec![current],
                        title: None,
                    },
                )]),
                replaced: HashMap::new(),
            })),
        }));
        assert_eq!(
            app.automation_approval
                .requests_in(card)
                .map(Proposal::id)
                .collect::<Vec<_>>(),
            [asked.id]
        );
        assert!(app.unplaced_automation_requests().next().is_none());
        assert!(!app.automation_approval_read_owed());

        // The second project refuses: its request stays offered, and the
        // read stays owed, retried later rather than at once.
        drop(app.automation_requests_changed(None));
        assert!(app.automation_approval.reading);
        drop(app.update_automation_approval(Action::Read {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(Pending {
                proposals: vec![Proposal::from(asked.clone())],
                unread: vec!["/second".into()],
                commands_unread: false,
                askers: HashMap::from([(
                    first,
                    Asker {
                        sessions: vec![current],
                        title: None,
                    },
                )]),
                replaced: HashMap::new(),
            })),
        }));
        assert!(
            app.automation_approval
                .available
                .iter()
                .any(|proposal| proposal.id() == elsewhere.id)
        );
        assert!(app.automation_approval_read_owed());
        assert!(!app.automation_approval.reading);
        assert!(
            app.automation_approval
                .failed_reads(&app.approval_repositories())
                > 0
        );
    }

    /// A terminal relaunched after the read is still found by the session it
    /// replaced. A request whose conversation can't be found is read again
    /// once when the panes' sessions change, and only once.
    #[test]
    fn a_relaunch_after_the_read_keeps_or_finds_the_request_again() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        list_project(&mut app, "/fixture");
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        let card = app.durable.cards[0].id;
        let first = super::super::notification_ui::card_session(&app.durable.cards[0]).unwrap();
        let mut asked = proposal();
        asked.owner = Origin::Child {
            parent: crate::agent_execution::Lineage(first),
        };
        let mut unfound = proposal();
        unfound.owner = Origin::Child {
            parent: crate::agent_execution::Lineage(crate::model::TerminalId::new()),
        };
        drop(app.read_owed_automation_requests());
        drop(app.update_automation_approval(Action::Read {
            generation: app.automation_approval.generation,
            result: Arc::new(Ok(
                vec![Proposal::from(asked.clone()), Proposal::from(unfound)].into(),
            )),
        }));
        assert!(!app.automation_approval_read_owed());
        let relaunch = |app: &mut Cagents, predecessor: Option<crate::model::TerminalId>| {
            let CardKind::Terminal(session) = &mut Arc::make_mut(&mut app.durable).cards[0].kind
            else {
                panic!("the fixture pane holds a terminal");
            };
            session.predecessor = predecessor.or(session.predecessor);
            session.id = crate::model::TerminalId::new();
            app.reproject_automation_requests();
        };

        relaunch(&mut app, Some(first));
        assert_eq!(
            app.automation_approval
                .requests_in(card)
                .map(Proposal::id)
                .collect::<Vec<_>>(),
            [asked.id]
        );
        // The other request's conversation is still unfound, and the
        // sessions changed: one read is owed.
        assert!(app.automation_approval_read_owed());
        let changes = app.automation_approval.changes;
        app.reproject_automation_requests();
        assert_eq!(app.automation_approval.changes, changes, "owed once");
    }

    fn reviewing() -> (Cagents, crate::automations::Proposal) {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.sidebar_model.projects.push(
            SidebarProject::new(
                ProjectId::new(),
                RepositoryId::new(),
                "Fixture".into(),
                "/fixture".into(),
                Vec::new(),
                Vec::new(),
            )
            .with_kind(ProjectKind::Folder),
        );
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        app.core.set_keyboard_nav(true);
        let mut proposal = proposal();
        // As read from a daemon that says nothing of it.
        let headless = Some(crate::automations::Visibility::Headless);
        proposal.requested.visibility = headless;
        proposal.definition.visibility = headless;
        app.automation_approval.available = vec![Proposal::from(proposal.clone())];
        drop(app.update(Message::AutomationApproval(Action::Open {
            id: proposal.id,
            revision: proposal.revision,
        })));
        assert!(app.automation_approval_open());
        (app, proposal)
    }

    fn dialog_frame(
        element: &mut Element<'_, Message>,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
    ) -> (
        cosmic::iced::advanced::layout::Node,
        HashMap<String, cosmic::iced::Rectangle>,
    ) {
        use cosmic::iced::advanced::{
            Layout, layout,
            widget::{Operation, operation::Focusable},
        };
        struct Bounds(HashMap<String, cosmic::iced::Rectangle>);
        impl Operation for Bounds {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: cosmic::iced::Rectangle,
                _: &mut dyn Focusable,
            ) {
                if let Some(id) = id {
                    self.0.insert(id.to_string(), bounds);
                }
            }
        }
        let node = element.as_widget_mut().layout(
            tree,
            renderer,
            &layout::Limits::new(
                cosmic::iced::Size::ZERO,
                cosmic::iced::Size::new(1000.0, 900.0),
            ),
        );
        let mut bounds = Bounds(HashMap::new());
        element
            .as_widget_mut()
            .operate(tree, Layout::new(&node), renderer, &mut bounds);
        (node, bounds.0)
    }

    fn dialog_pointer_event(
        element: &mut Element<'_, Message>,
        tree: &mut cosmic::iced::advanced::widget::Tree,
        renderer: &cosmic::Renderer,
        node: &cosmic::iced::advanced::layout::Node,
        point: cosmic::iced::Point,
        event: cosmic::iced::mouse::Event,
    ) -> Vec<Message> {
        use cosmic::iced::{
            Event, Rectangle, Size,
            advanced::{Layout, Shell, clipboard},
            mouse,
        };
        let mut messages = Vec::new();
        element.as_widget_mut().update(
            tree,
            &Event::Mouse(event),
            Layout::new(node),
            mouse::Cursor::Available(point),
            renderer,
            &mut clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(1000.0, 900.0)),
        );
        messages
    }

    // Deliver pointer events to the production dialog and its actual widgets.
    fn dialog_click(app: &Cagents, control: Option<&str>) -> Vec<Message> {
        use cosmic::iced::{Point, advanced::widget::Tree, mouse};
        let renderer = super::super::tests::headless_renderer();
        let mut element = app.automation_approval_dialog().unwrap();
        let mut tree = Tree::new(element.as_widget());
        let (node, bounds) = dialog_frame(&mut element, &mut tree, &renderer);
        let point = control
            .map(|role| {
                bounds[&approval_control_id(app.automation_approval.generation, role).to_string()]
                    .center()
            })
            .unwrap_or(Point::new(4.0, 4.0));
        let mut messages = dialog_pointer_event(
            &mut element,
            &mut tree,
            &renderer,
            &node,
            point,
            mouse::Event::ButtonPressed(mouse::Button::Left),
        );
        messages.extend(dialog_pointer_event(
            &mut element,
            &mut tree,
            &renderer,
            &node,
            point,
            mouse::Event::ButtonReleased(mouse::Button::Left),
        ));
        messages
    }

    /// At the minimum 900x600 window with 150% interface scale, a long
    /// request scrolls and every decision stays whole and inside the window.
    #[test]
    fn approval_decisions_stay_in_reach_at_the_scaled_minimum_window() {
        let (mut app, _) = reviewing();
        let Proposal::Automation(automation) = app.automation_approval.proposal.as_mut().unwrap()
        else {
            panic!("reviewing() opens an automation proposal");
        };
        automation.definition.prompt =
            "Read all of the saved request before deciding.\n".repeat(80);
        // Each blank of its name after another is written out.
        automation.definition.name = format!("Watch{}it", " ".repeat(150));
        let generation = app.automation_approval.generation;
        for role in ["dismiss", "decline", "approve"] {
            let geometry = |window| {
                super::super::dialog_ui::tests::action_geometry(
                    app.automation_approval_dialog().unwrap(),
                    window,
                    &approval_control_id(generation, role),
                )
            };
            let (_, _, _, natural) = geometry(cosmic::iced::Size::new(1200.0, 900.0));
            let (window, viewport, content, control) =
                geometry(cosmic::iced::Size::new(600.0, 400.0));
            assert!(
                control.height == natural.height
                    && control.y >= 0.0
                    && control.y + control.height <= window.height,
                "{role} must stay whole and inside the window: {control:?}, not {natural:?}"
            );
            assert!(viewport.y + viewport.height <= control.y);
            assert!(content > viewport.height, "the request scrolls instead");
        }
    }

    #[test]
    fn approval_native_press_does_not_transfer_to_a_reopened_review() {
        use cosmic::iced::{
            advanced::widget::{Tree, tree},
            mouse,
        };
        for role in ["dismiss", "decline", "approve"] {
            let (mut app, proposal) = reviewing();
            let old = app.automation_approval.generation;
            let renderer = super::super::tests::headless_renderer();
            let mut element = app.automation_approval_dialog().unwrap();
            let mut state = Tree::new(element.as_widget());
            let (node, bounds) = dialog_frame(&mut element, &mut state, &renderer);
            let point = bounds[&approval_control_id(old, role).to_string()].center();
            assert!(
                dialog_pointer_event(
                    &mut element,
                    &mut state,
                    &renderer,
                    &node,
                    point,
                    mouse::Event::ButtonPressed(mouse::Button::Left)
                )
                .is_empty()
            );
            drop(element);
            // No empty widget frame runs between the old press and new review.
            drop(app.update(Message::KeyEvent {
                event: key(keyboard::key::Named::Escape),
                captured: false,
            }));
            assert!(!app.automation_approval_open());
            assert_eq!(
                app.automation_approval.available,
                vec![Proposal::from(proposal.clone())]
            );
            drop(app.update(Message::AutomationApproval(Action::Open {
                id: proposal.id,
                revision: proposal.revision,
            })));
            let current = app.automation_approval.generation;
            assert_ne!(old, current);
            let mut element = app.automation_approval_dialog().unwrap();
            // The pinned iced runtime lifts named widget state before keyed diff
            // and restores it afterward. A key alone cannot isolate these IDs.
            tree::NAMED.with(|named| *named.borrow_mut() = state.take_all_named());
            state.diff(element.as_widget_mut());
            iced::runtime::user_interface::restore_cached_named_states(&mut state);
            tree::NAMED.with(|named| named.borrow_mut().clear());
            let (node, bounds) = dialog_frame(&mut element, &mut state, &renderer);
            let current_point = bounds[&approval_control_id(current, role).to_string()].center();
            assert_eq!(point, current_point);
            assert!(
                dialog_pointer_event(
                    &mut element,
                    &mut state,
                    &renderer,
                    &node,
                    current_point,
                    mouse::Event::ButtonReleased(mouse::Button::Left)
                )
                .is_empty()
            );
            assert!(
                dialog_pointer_event(
                    &mut element,
                    &mut state,
                    &renderer,
                    &node,
                    current_point,
                    mouse::Event::ButtonPressed(mouse::Button::Left)
                )
                .is_empty()
            );
            let messages = dialog_pointer_event(
                &mut element,
                &mut state,
                &renderer,
                &node,
                current_point,
                mouse::Event::ButtonReleased(mouse::Button::Left),
            );
            assert_eq!(messages.len(), 1, "the current control still works");
            assert!(match &messages[0] {
                Message::AutomationApproval(Action::Dismiss {
                    id,
                    revision,
                    generation,
                }) if role == "dismiss" =>
                    *id == proposal.id && *revision == proposal.revision && *generation == current,
                Message::AutomationApproval(Action::Decide {
                    id,
                    revision,
                    generation,
                    approved,
                }) if role != "dismiss" =>
                    *id == proposal.id
                        && *revision == proposal.revision
                        && *generation == current
                        && *approved == (role == "approve"),
                _ => false,
            });
            drop(element);
            for message in messages {
                drop(app.update(message));
            }
            assert_eq!(app.automation_approval.deciding, role != "dismiss");
        }
    }

    #[test]
    fn approval_escape_and_default_enter_keep_the_proposal_pending_and_reopenable() {
        for named in [keyboard::key::Named::Escape, keyboard::key::Named::Enter] {
            let (mut app, proposal) = reviewing();
            assert_eq!(
                super::super::tests::focused_element(
                    app.automation_approval_dialog().unwrap(),
                    approval_focus(app.automation_approval.generation, 0)
                ),
                Some(approval_control_id(
                    app.automation_approval.generation,
                    "dismiss"
                ))
            );
            drop(app.update(Message::KeyEvent {
                event: key(named),
                captured: false,
            }));
            assert!(!app.automation_approval_open());
            assert!(!app.automation_approval.deciding);
            assert_eq!(
                app.automation_approval.available,
                vec![Proposal::from(proposal.clone())]
            );
            assert!(app.core.keyboard_nav());
            drop(app.update(Message::AutomationApproval(Action::Open {
                id: proposal.id,
                revision: proposal.revision,
            })));
            assert_eq!(
                app.automation_approval.proposal,
                Some(Proposal::from(proposal))
            );
            assert_eq!(app.automation_approval.focus, 0);
        }
    }

    #[test]
    fn approval_answers_only_an_enter_pressed_while_it_shows() {
        let enter = |repeat| {
            crate::app::tests::KeyPress::named(keyboard::key::Named::Enter)
                .code(keyboard::key::Code::Enter)
                .repeat(repeat)
                .message(false)
        };
        let (mut app, proposal) = reviewing();
        let reopen = |app: &mut Cagents| {
            drop(app.update(Message::AutomationApproval(Action::Open {
                id: proposal.id,
                revision: proposal.revision,
            })));
            assert!(app.automation_approval_open());
        };
        // Enter on Not now answers this review, and keeps repeating at the
        // one that takes its place.
        drop(app.update(enter(false)));
        assert!(!app.automation_approval_open());
        reopen(&mut app);
        drop(app.update(enter(true)));
        assert!(
            app.automation_approval_open(),
            "a held Enter must not answer the review that replaced the one it answered"
        );
        // Nor does an Enter pressed before the review showed, as one that
        // sent a message whose agent asked for it.
        drop(app.update(Message::AutomationApproval(Action::Dismiss {
            id: proposal.id,
            revision: proposal.revision,
            generation: app.automation_approval.generation,
        })));
        drop(app.update(enter(false)));
        reopen(&mut app);
        drop(app.update(enter(true)));
        assert!(app.automation_approval_open());
        drop(app.update(enter(false)));
        assert!(
            !app.automation_approval_open(),
            "an Enter pressed on the review answers it"
        );
    }

    #[test]
    fn approval_backdrop_and_not_now_emit_only_exact_neutral_dismissal() {
        for control in [None, Some("dismiss")] {
            let (mut app, proposal) = reviewing();
            let generation = app.automation_approval.generation;
            let messages = dialog_click(&app, control);
            assert_eq!(messages.len(), 1);
            assert!(
                matches!(&messages[0], Message::AutomationApproval(Action::Dismiss { id, revision, generation: shown })
                if *id==proposal.id && *revision==proposal.revision && *shown==generation)
            );
            for message in messages {
                drop(app.update(message));
            }
            assert!(!app.automation_approval_open());
            assert!(!app.automation_approval.deciding);
            assert_eq!(
                app.automation_approval.available,
                vec![Proposal::from(proposal)]
            );
        }
    }

    /// Escape leaves the keyboard on the row the request was opened from,
    /// which kept it beneath the dialog.
    #[test]
    fn a_dismissed_approval_returns_the_keyboard_to_the_row_it_was_opened_from() {
        let (mut app, _) = reviewing();
        let focus = app.automation_approval_focus().unwrap();
        let dismissed = dialog_ui::tests::press(
            &mut app,
            focus,
            dialog_ui::tests::key_press(keyboard::key::Named::Escape),
        );
        assert!(!app.automation_approval_open());
        let row = widget::Id::new("fixture.sidebar.request");
        let control = |id: widget::Id| widget::text_input("", "").id(id).into();
        let window = widget::column::with_children(vec![
            control(widget::Id::new(TOOLBAR_FOCUS_ID)),
            control(row.clone()),
        ]);
        let held = iced::widget::operation::focus(row.clone()).map(cosmic::Action::App);
        assert_eq!(
            super::super::tests::focused_element(window.into(), held.chain(dismissed)),
            Some(row)
        );
    }

    #[test]
    fn approval_explicit_buttons_and_keyboard_decisions_keep_the_exact_review() {
        for (index, control, approved) in [(1, "decline", false), (2, "approve", true)] {
            for use_keyboard in [false, true] {
                let (mut app, proposal) = reviewing();
                let generation = app.automation_approval.generation;
                let messages = dialog_click(&app, Some(control));
                assert_eq!(messages.len(), 1);
                assert!(
                    matches!(&messages[0], Message::AutomationApproval(Action::Decide { id, revision, generation: shown, approved: choice })
                if *id==proposal.id && *revision==proposal.revision && *shown==generation && *choice==approved)
                );
                if use_keyboard {
                    for _ in 0..index {
                        drop(app.update(Message::KeyEvent {
                            event: key(keyboard::key::Named::Tab),
                            captured: false,
                        }));
                    }
                    assert_eq!(app.automation_approval.focus, index);
                    drop(app.update(Message::KeyEvent {
                        event: key(keyboard::key::Named::Enter),
                        captured: false,
                    }));
                } else {
                    for message in messages {
                        drop(app.update(message));
                    }
                }
                assert!(app.automation_approval.deciding);
                drop(app.update(Message::CancelDialog));
                assert!(
                    app.automation_approval_open(),
                    "an in-flight decision owns its receipt"
                );
                let mut receipt = proposal;
                receipt.state = if approved {
                    ProposalState::Approved {
                        target: uuid::Uuid::new_v4(),
                        revision: 1,
                    }
                } else {
                    ProposalState::Declined
                };
                drop(app.update(Message::AutomationApproval(Action::Finished {
                    generation,
                    result: Arc::new(Ok(Proposal::from(receipt))),
                })));
                assert!(!app.automation_approval_open());
                assert!(app.automation_approval.available.is_empty());
            }
        }
    }

    #[test]
    fn approval_reopened_review_rejects_old_actions_and_prepared_user_input() {
        let (mut app, proposal) = reviewing();
        let old = app.automation_approval.generation;
        drop(app.update(Message::CancelDialog));
        assert_eq!(
            app.automation_approval.available,
            vec![Proposal::from(proposal.clone())]
        );
        drop(app.update(Message::AutomationApproval(Action::Open {
            id: proposal.id,
            revision: proposal.revision,
        })));
        let current = app.automation_approval.generation;
        assert_ne!(old, current);
        for generation in [old, current] {
            app.window_exit.update_prepared = generation == current;
            for action in [
                Action::Dismiss {
                    id: proposal.id,
                    revision: proposal.revision,
                    generation,
                },
                Action::Decide {
                    id: proposal.id,
                    revision: proposal.revision,
                    generation,
                    approved: false,
                },
            ] {
                drop(app.update(Message::AutomationApproval(action)));
                assert_eq!(
                    app.automation_approval.proposal,
                    Some(Proposal::from(proposal.clone()))
                );
                assert!(!app.automation_approval.deciding);
            }
        }
        app.window_exit.update_prepared = false;
        for (id, revision) in [
            (uuid::Uuid::new_v4(), proposal.revision),
            (proposal.id, proposal.revision + 1),
        ] {
            drop(app.update(Message::AutomationApproval(Action::Decide {
                id,
                revision,
                generation: current,
                approved: true,
            })));
            assert!(!app.automation_approval.deciding);
        }
        drop(app.update(Message::AutomationApproval(Action::Decide {
            id: proposal.id,
            revision: proposal.revision,
            generation: current,
            approved: true,
        })));
        assert!(app.automation_approval.deciding);
        let mut stale = proposal.clone();
        stale.state = ProposalState::Declined;
        drop(app.update(Message::AutomationApproval(Action::Finished {
            generation: old,
            result: Arc::new(Ok(Proposal::from(stale))),
        })));
        assert!(
            app.automation_approval.deciding,
            "an old completion cannot retire the new decision"
        );
        assert_eq!(
            app.automation_approval.proposal,
            Some(Proposal::from(proposal))
        );
    }

    #[test]
    fn approval_failure_returns_focus_to_not_now_and_leaves_the_request_unresolved() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        app.automation_approval.proposal = Some(Proposal::from(proposal()));
        app.automation_approval.deciding = true;
        app.automation_approval.focus = 1;
        let task = app.update_automation_approval(Action::Finished {
            generation: 0,
            result: Arc::new(Err("The saved account was removed".into())),
        });
        assert!(app.automation_approval_open());
        assert!(!app.automation_approval.deciding);
        assert_eq!(
            super::super::tests::focused_element(app.automation_approval_dialog().unwrap(), task),
            Some(approval_control_id(
                app.automation_approval.generation,
                "dismiss"
            ))
        );
        let unresolved = app.automation_approval.proposal.clone().unwrap();
        app.automation_approval.deciding = true;
        drop(app.update_automation_approval(Action::Finished {
            generation: 0,
            result: Arc::new(Ok(unresolved.clone())),
        }));
        assert!(
            app.automation_approval_open(),
            "a pending reply proves no decision"
        );
        let mut wrong = match unresolved {
            Proposal::Automation(inner) => *inner,
            Proposal::Command(_) => panic!("expected automation proposal"),
        };
        wrong.id = uuid::Uuid::new_v4();
        wrong.state = ProposalState::Declined;
        app.automation_approval.deciding = true;
        drop(app.update_automation_approval(Action::Finished {
            generation: 0,
            result: Arc::new(Ok(Proposal::from(wrong))),
        }));
        assert!(
            app.automation_approval_open(),
            "another proposal's receipt cannot dismiss this review"
        );
    }

    /// Saved-command proposals flow through the same pending-proposal state,
    /// inline conversation card, unplaced workspace notice, sidebar approval
    /// mark, modal review dialog, and partial-refusal retention as automation
    /// proposals.
    #[test]
    fn command_proposals_share_the_unified_approval_surface_and_pending_counts() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        list_project(&mut app, "/fixture");
        app.active_workspace = Some("/fixture".into());
        app.refresh_ui.focused = true;
        let card = app.durable.cards[0].id;
        let session = super::super::notification_ui::card_session(&app.durable.cards[0]).unwrap();

        let asked = command_proposal(crate::agent_execution::Lineage(session));
        let unplaced = command_proposal(crate::agent_execution::Lineage(
            crate::model::TerminalId::new(),
        ));
        let automation = proposal();

        drop(app.command_requests_changed());
        assert!(app.automation_approval.reading);
        let generation = app.automation_approval.generation;
        drop(app.update_automation_approval(Action::Read {
            generation,
            result: Arc::new(Ok(Pending {
                proposals: vec![
                    Proposal::from(automation.clone()),
                    Proposal::from(asked.clone()),
                    Proposal::from(unplaced.clone()),
                ],
                unread: Vec::new(),
                commands_unread: false,
                askers: HashMap::new(),
                replaced: HashMap::new(),
            })),
        }));

        // Inline card and sidebar mark attach to the asking conversation.
        let card_props = app.automation_request_props(card);
        assert_eq!(card_props.len(), 1);
        assert_eq!(card_props[0].id, asked.id);
        assert_eq!(card_props[0].heading, "Save the command “Ship checklist”?");
        assert_eq!(
            card_props[0].review_name,
            "Review the request to save command Ship checklist"
        );
        assert_eq!(
            app.sidebar_state.card_attention(card).state(),
            Some(crate::sidebar::AttentionState::Approval)
        );
        // Command list receives pending summaries automatically.
        assert_eq!(app.commands.pane.pending_proposals(), 2);

        // Partial refusal for commands preserves previously read command proposals
        // while keeping a retry owed.
        drop(app.command_requests_changed());
        let generation = app.automation_approval.generation;
        drop(app.update_automation_approval(Action::Read {
            generation,
            result: Arc::new(Ok(Pending {
                proposals: vec![Proposal::from(automation.clone())],
                unread: Vec::new(),
                commands_unread: true,
                askers: HashMap::new(),
                replaced: HashMap::new(),
            })),
        }));
        assert!(app.automation_approval_read_owed());
        assert!(
            app.automation_approval
                .available
                .iter()
                .any(|proposal| proposal.id() == asked.id)
        );

        // Selecting a command proposal opens the shared modal review dialog.
        let task = app.update_automation_approval(Action::Open {
            id: asked.id,
            revision: asked.revision,
        });
        assert!(app.automation_approval_open());
        assert_eq!(
            super::super::tests::focused_element(app.automation_approval_dialog().unwrap(), task),
            Some(approval_control_id(
                app.automation_approval.generation,
                "dismiss"
            ))
        );

        // Approving retires the command proposal and clears the conversation's mark.
        let review_generation = app.automation_approval.generation;
        drop(app.update(Message::AutomationApproval(Action::Decide {
            id: asked.id,
            revision: asked.revision,
            generation: review_generation,
            approved: true,
        })));
        assert!(app.automation_approval.deciding);
        let mut receipt = asked.clone();
        receipt.state = ProposalState::Approved {
            target: uuid::Uuid::new_v4(),
            revision: 1,
        };
        drop(app.update(Message::AutomationApproval(Action::Finished {
            generation: review_generation,
            result: Arc::new(Ok(Proposal::from(receipt))),
        })));
        assert!(!app.automation_approval_open());
        assert!(app.automation_request_props(card).is_empty());
        assert_ne!(
            app.sidebar_state.card_attention(card).state(),
            Some(crate::sidebar::AttentionState::Approval)
        );
        // The unplaced command proposal remains available and surfaces as workspace notice.
        assert_eq!(
            app.unplaced_automation_requests().next().map(Proposal::id),
            Some(automation.id)
        );
        // Remove the automation proposal so the unplaced command proposal heads the workspace.
        app.automation_approval
            .available
            .retain(|proposal| proposal.id() != automation.id);
        assert_eq!(
            app.unplaced_automation_requests().next().map(Proposal::id),
            Some(unplaced.id)
        );

        // Removing the last listed project prunes its automation proposals from available.
        app.automation_approval
            .available
            .push(Proposal::from(automation));
        app.sidebar_model.projects.clear();
        app.reproject_automation_requests();
        assert!(
            app.automation_approval
                .available
                .iter()
                .all(Proposal::is_command)
        );
    }

    /// A request says which command it changes, by the name that has now.
    #[test]
    fn a_command_request_names_what_it_changes() {
        let owner = crate::agent_execution::Lineage(crate::model::TerminalId::new());
        let proposal = command_proposal(owner);
        assert_eq!(
            command_question(&proposal, None, &[]),
            "Save the command “Ship checklist”?"
        );

        // Before the command catalog loads, an Edit proposal does not falsely
        // say the command is gone.
        let mut edit = proposal;
        edit.change = crate::commands::Change::Edit {
            command: uuid::Uuid::new_v4(),
            revision: 2,
        };
        assert_eq!(
            command_change_summary(&edit, &[], false),
            "An agent asked to change a command."
        );
        assert_eq!(
            command_change_summary(&edit, &[], true),
            "An agent asked to change a command that is gone."
        );
        let crate::commands::Change::Edit { command, .. } = edit.change else {
            unreachable!()
        };
        let saved = crate::commands::Summary {
            id: command,
            revision: 2,
            name: "Release checklist".into(),
            description: String::new(),
            accepts: crate::commands::Accepts::Nothing,
            input_label: None,
            providers: vec![Provider::Codex],
            created_by: crate::commands::CreatedBy::User,
            updated_at: 0,
            last_run_at: None,
        };
        // Nor is the name it asks for taken for the one the command has.
        assert_eq!(
            command_question(&edit, None, &[]),
            "Change a saved command?"
        );
        assert_eq!(
            command_question(&edit, None, &[saved]),
            "Change the command “Release checklist”?"
        );
        let mut former = edit.definition.clone();
        former.name = "Release checklist".into();
        assert_eq!(
            command_question(&edit, Some(&former), &[]),
            "Change the command “Release checklist”?",
            "before the command list loads"
        );
    }

    /// A change to a saved command's instructions is reviewed among the lines
    /// it takes away.
    #[test]
    fn a_change_to_a_saved_command_shows_the_lines_it_replaces() {
        use crate::diff_view::DiffRowKind::{Addition, Context, Deletion};

        assert_eq!(
            prompt_changes(
                "Check.\nRun the tests.\nTag.",
                "Check.\nSkip the tests.\nTag."
            ),
            [
                (Context, "Check.".to_owned()),
                (Deletion, "− Run the tests.".to_owned()),
                (Addition, "+ Skip the tests.".to_owned()),
                (Context, "Tag.".to_owned()),
            ]
        );
    }

    /// What an agent wrote can't show less than it says, or pass for a line
    /// of the review it isn't.
    #[test]
    fn a_review_writes_out_what_does_not_show() {
        use crate::diff_view::DiffRowKind::{Addition, Context, Deletion};

        let mut shown = Shown::default();
        assert_eq!(
            shown.text("Read it.\n\tThen stop."),
            "Read it.\n\tThen stop."
        );
        assert!(!shown.revealed, "what shows whole gets no warning");
        assert_eq!(shown.text("Read\u{200b} it."), "Read\\u{200b} it.");
        assert!(shown.revealed);

        // A change to nothing but what doesn't show is still a change, even to
        // the same thing typed out.
        assert_eq!(
            prompt_changes("Check.\nTag.", "Check.\nTag\u{e0041}."),
            [
                (Context, "Check.".to_owned()),
                (Deletion, "− Tag.".to_owned()),
                (Addition, "+ Tag\\u{e0041}.".to_owned()),
            ]
        );
        assert_eq!(prompt_changes("Tag\\u{200b}.", "Tag\u{200b}.").len(), 2);
        assert_eq!(
            prompt_changes("Same.\r\nTag", "Same.\r\nTag\r"),
            [
                (Context, "Same.".to_owned()),
                (Deletion, "− Tag".to_owned()),
                (Addition, "+ Tag\\u{d}".to_owned()),
            ]
        );
    }

    /// Nobody agrees to an image they haven't seen.
    #[test]
    fn a_request_with_images_can_be_turned_on_once_they_show() {
        let (mut app, mut request) = reviewing();
        drop(app.cancel_automation_approval());
        let image = |number: u64| crate::chat::ImageReference {
            id: uuid::Uuid::from_u128(number.into()),
            number,
            device: uuid::Uuid::from_u128(1000),
            name: "page.png".into(),
            sha256: "0".repeat(64),
            extension: "png".into(),
        };
        request.definition.prompt = "Like [Image 8], not [Image 3].".into();
        request.definition.bot.images = Some(vec![image(3), image(8)]);
        app.automation_approval.available = vec![Proposal::from(request.clone())];
        drop(app.update_automation_approval(Action::Open {
            id: request.id,
            revision: request.revision,
        }));
        let prompt = &app.automation_approval.prompt;
        assert_eq!(
            prompt.shown(&request.definition.prompt),
            "Like [Image 1], not [Image 2]."
        );
        assert_eq!(prompt.images, [image(8), image(3)]);
        assert!(!prompt.revealed);
        let answer = |app: &mut Cagents| {
            let generation = app.automation_approval.generation;
            drop(app.update_automation_approval(Action::Decide {
                id: request.id,
                revision: request.revision,
                generation,
                approved: true,
            }));
            app.automation_approval.deciding
        };
        assert!(prompt.unseen() == Some(Unseen::Loading));
        assert!(!answer(&mut app));
        let handle = iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4]);
        let read = |other| [(image(8).id, Some(handle.clone())), (image(3).id, other)];
        app.automation_approval.set_pictures(read(None).into());
        assert!(app.automation_approval.prompt.unseen() == Some(Unseen::Failed));
        assert!(!answer(&mut app));
        app.automation_approval
            .set_pictures(read(Some(handle.clone())).into());
        assert!(app.automation_approval.prompt.unseen().is_none());
        // One opens over the request, and closing it returns there.
        drop(app.update(Message::AutomationApproval(Action::OpenImage(1))));
        assert!(app.shelf_image_open());
        let close = app.shelf_image_close().unwrap();
        drop(app.update(close));
        assert!(!app.shelf_image_open());
        assert!(app.automation_approval_open());
        // The keyboard goes on from the answers to the images.
        app.automation_approval.focus = 4;
        assert_eq!(
            app.automation_approval.focused(),
            picture_id(REVIEWED, image(3).id)
        );
        assert!(answer(&mut app));
    }

    /// The instructions are written out once, as the review opens, which says
    /// so for what they replace too.
    #[test]
    fn a_review_prepares_its_instructions_as_it_opens() {
        let (mut app, mut request) = reviewing();
        assert!(!app.automation_approval.prompt.revealed);
        assert_eq!(app.automation_approval.prompt.written_out, None);

        drop(app.cancel_automation_approval());
        request.definition.prompt = "Read\u{200b} it.".into();
        app.automation_approval.available = vec![Proposal::from(request.clone())];
        drop(app.update_automation_approval(Action::Open {
            id: request.id,
            revision: request.revision,
        }));
        let prompt = &app.automation_approval.prompt;
        assert!(prompt.revealed);
        assert_eq!(prompt.written_out.as_deref(), Some("Read\\u{200b} it."));
        assert!(prompt.changes.is_none());

        let replaced = PromptReview::new("Tag.", Some("Tag\u{200b}."));
        assert!(replaced.revealed);
        assert_eq!(replaced.written_out, None);
        assert_eq!(replaced.changes.unwrap().len(), 2);
        let same = PromptReview::new("Tag.", Some("Tag."));
        assert!(!same.revealed && same.changes.is_none());
    }

    /// In a narrow pane a request's text wraps, and its button still shows.
    #[test]
    fn a_terminals_only_request_shows_whole_however_narrow_its_pane() {
        use iced::advanced::{layout, widget::Tree};
        let height = |mut element: Element<'_, Message>, width| {
            let mut tree = Tree::new(element.as_widget());
            element
                .as_widget_mut()
                .layout(
                    &mut tree,
                    &crate::app::tests::headless_renderer(),
                    &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 900.0)),
                )
                .size()
                .height
        };
        let request = |id| AutomationRequestProps {
            id: uuid::Uuid::from_u128(id),
            revision: 1,
            heading: "Turn on “Read the issues opened since yesterday”?".into(),
            review_name: "Review the request".into(),
            summary: "Weekdays at 08:30 (America/Vancouver) · Claude Code in a terminal".into(),
            can_review: true,
        };
        let width = 200.0;
        let card = height(
            automation_request_card_view(&request(1)),
            width - 2.0 * space::S,
        );
        let wide = height(automation_request_card_view(&request(1)), 800.0);
        assert!(wide < 64.0, "with room it is two lines: {wide}");
        assert!(card > 2.0 * wide, "the text wraps: {card}");
        let alone = height(automation_request_heads_view(&[request(1)]).unwrap(), width);
        assert!(alone >= card, "{alone} cuts off a card of {card}");
        let two = automation_request_heads_view(&[request(1), request(2)]).unwrap();
        assert!(height(two, width) <= TERMINAL_REQUESTS_CEILING);
    }

    /// The review says when what is shown can't be saved, or can't be
    /// compared, rather than let an unmarked change read as none.
    #[test]
    fn a_change_that_cannot_be_compared_says_so() {
        let command = uuid::Uuid::from_u128(7);
        let change = crate::commands::Change::Edit {
            command,
            revision: 2,
        };
        let saved = |revision| crate::commands::Summary {
            id: command,
            revision,
            name: "Ship checklist".into(),
            description: String::new(),
            accepts: crate::commands::Accepts::Nothing,
            input_label: None,
            providers: vec![Provider::Codex],
            created_by: crate::commands::CreatedBy::User,
            updated_at: 0,
            last_run_at: None,
        };
        let warning =
            |compared, revision| command_comparison_warning(change, compared, &[saved(revision)]);
        assert_eq!(warning(true, 2), None);
        assert!(warning(false, 2).unwrap().contains("couldn't be read"));
        assert!(warning(true, 3).unwrap().contains("can't be saved"));
        assert_eq!(
            command_comparison_warning(crate::commands::Change::Create, false, &[]),
            None
        );
    }
}
