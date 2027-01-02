//! The ended terminal: its report, its actions, and the final screen it keeps.
//!
//! A terminal whose process has ended keeps showing what the process left on
//! screen, read-only, with a compact footer that says how it ended and offers
//! what can be done next. A card restored after the window restarted asks the
//! daemon for that final screen again; only when the daemon no longer holds
//! it does the card fall back to saying so.

use super::account_ui::{InstallEnd, SignInEnd, sign_in_name, sign_in_service, signed_in};
use super::start_ui::clone::{self, CloneEnd, clone_end, clone_name};
use super::*;
use crate::account::login::sign_in_provider;
use cagents_terminal_client::HostedTerminalHandle;

/// How long a restored card waits for the daemon to hand back a final screen.
const RETAINED_ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a card whose final screen could not be loaded waits before it
/// asks again. A host that was briefly unreachable at startup must not leave
/// the card saying so for good, but the next visibility pass must not hammer
/// a host that stays unreachable either.
const RETAINED_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// How long after a window sees a process end Enter on its final screen is
/// still taken as typing meant for the process. A command's Enter can arrive
/// a moment after the process exits -- the reader typed ahead, or pressed it
/// twice -- and must not launch a new one.
const ENTER_RELAUNCH_GRACE: Duration = Duration::from_millis(750);

/// How long a program's last output and anything it started get to end after
/// it, before the pane says that something still runs.
const EXIT_SETTLES: Duration = Duration::from_secs(1);

/// Where a restored ended card stands in getting its final screen back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetainedOutput {
    /// Asked for; `again`, after an answer the card keeps showing meanwhile.
    Attaching { again: Option<NoRetainedOutput> },
    /// The daemon no longer holds the screen.
    Discarded,
    /// The card asks again once `retry_at` has passed and it is in view.
    Missing {
        why: NoRetainedOutput,
        retry_at: Instant,
    },
    /// A sign-in's screen is never attached: it can hold a pasted
    /// authorization code.
    Withheld,
}

/// Why an ended card has no final screen yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoRetainedOutput {
    /// The daemon could not be asked, or could not hand the screen back.
    Unreachable,
    /// Something the program started still runs, and the daemon hands the
    /// screen over once that ends.
    StillRunning,
}

/// The relaunch an ended terminal's card offers as its primary action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalRelaunch {
    /// A managed agent's conversation lives on in the native chat view.
    OpenConversation,
    /// Another open pane already continues the agent's conversation.
    ShowOpen,
    /// The agent's exact conversation can be resumed in a new terminal.
    Resume,
    /// The agent's conversation picker opens in a new terminal, since the
    /// conversation its command names may be one it has since left.
    Choose,
    /// Only the command itself can run again, from the start.
    Restart,
    /// Running the command again could reopen a conversation the agent has
    /// since left, and nothing else can restart it, so a shell opens instead.
    NewTerminal,
    /// A sign-in that didn't finish starts over.
    SignInAgain,
    /// An install that brought no agent runs again.
    InstallAgain,
    /// The agent an install was to bring is looked for again.
    LookAgain,
    /// The repository a clone brought opens as a project.
    OpenProject,
    /// A clone that didn't work runs again.
    CloneAgain,
    /// A sign-in that worked goes back to the conversation it was for.
    BackToChat,
    /// A sign-in that worked, or that another one has settled, with no
    /// conversation behind it, is over.
    Done,
}

impl TerminalRelaunch {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::OpenConversation | Self::ShowOpen => "Open chat",
            Self::Resume => "Resume chat",
            Self::Choose => "Choose chat",
            Self::Restart => "Restart",
            Self::NewTerminal => "Open new terminal",
            Self::SignInAgain => "Try signing in again",
            Self::InstallAgain | Self::CloneAgain => "Try again",
            Self::OpenProject => "Open project",
            Self::LookAgain => "Check again",
            Self::BackToChat => "Back to chat",
            Self::Done => "Done",
        }
    }

    /// Whether the action closes the pane itself, so that a Close beside it
    /// would say the same twice.
    fn closes(self) -> bool {
        matches!(self, Self::BackToChat | Self::Done)
    }

    /// What pressing the action does, in the reader's terms.
    pub(super) fn explanation(self, session: &TerminalSession) -> String {
        let name = terminal_process_name(session);
        match self {
            Self::OpenConversation => "Continue this chat in the chat view".into(),
            Self::ShowOpen => "Go to the pane this chat is open in".into(),
            Self::Resume => format!("Continue this {name} chat in a new terminal"),
            Self::Choose => format!(
                "Choose a {name} chat in a new terminal: cagents couldn't confirm which one this was last in"
            ),
            Self::Restart => format!(
                "Run {name} again in {}",
                display_path(&session.launch.working_directory)
            ),
            Self::NewTerminal if crate::upgrade::is_worktree_setup_recipe(&session.launch) => {
                super::terminal_failure::SETUP_RUNS_ONCE.into()
            }
            Self::NewTerminal => format!(
                "Open a new terminal: running {name} again could reopen a chat it has since left"
            ),
            Self::SignInAgain => "Start this sign-in over".into(),
            Self::InstallAgain => "Run this install again".into(),
            Self::OpenProject => "Open the cloned folder as a project".into(),
            Self::CloneAgain => "Run this clone again".into(),
            Self::LookAgain => "See whether it is there now, without installing again".into(),
            Self::BackToChat => "Close this and go back to the chat you signed in for".into(),
            Self::Done => "Close this tab".into(),
        }
    }

    /// The message pressing the action sends.
    pub(super) fn message(self, card: CardId) -> Message {
        match self {
            Self::NewTerminal => {
                Message::TerminalFailure(super::terminal_failure::Action::NewTerminal(card))
            }
            Self::OpenConversation
            | Self::ShowOpen
            | Self::Resume
            | Self::Choose
            | Self::Restart
            | Self::SignInAgain
            | Self::InstallAgain
            | Self::CloneAgain => Message::RetryCard(card),
            Self::OpenProject => Message::Start(super::start_ui::Action::Clone(
                clone::Action::OpenProject(card),
            )),
            Self::LookAgain => Message::Start(super::start_ui::Action::CheckAgain {
                provider: None,
                account: None,
            }),
            Self::BackToChat | Self::Done => {
                Message::AccountUi(super::account_ui::Action::LeaveSignIn(card))
            }
        }
    }
}

/// The name a reader knows a terminal's process by: the agent it runs, or the
/// program's own file name.
pub(super) fn terminal_process_name(session: &TerminalSession) -> Cow<'_, str> {
    let program = &session.launch.program;
    if let Some(provider) = crate::agent::Provider::from_program(program) {
        return Cow::Borrowed(provider.label());
    }
    Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy())
        .filter(|name| !name.is_empty())
        .unwrap_or(Cow::Borrowed("Process"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalOutcome {
    /// Status zero, no signal.
    Clean,
    /// A nonzero status.
    Failed,
    /// Ended by a signal.
    Stopped,
    /// The host recorded no status at all.
    Unknown,
}

impl TerminalOutcome {
    fn tone(self) -> design::Tone {
        design::Tone::Themed(match self {
            Self::Clean => design::success_color,
            // Both are failures, not something waiting on the reader.
            Self::Failed | Self::Stopped => design::destructive_color,
            Self::Unknown => design::muted_color,
        })
    }
}

/// How an ended terminal finished, as its card reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TerminalEndReport {
    /// A sentence naming the process and its outcome: `fish exited`,
    /// `cargo exited with code 101`, `Claude was stopped`.
    pub headline: String,
    /// The short status its badge carries: `exit 0`, `exit 101`, `Killed`.
    pub status: String,
    pub outcome: TerminalOutcome,
    pub at_unix_ms: Option<i64>,
}

impl TerminalEndReport {
    /// Says of a sign-in that didn't finish that another one has worked
    /// since, rather than that something went wrong.
    fn settle_sign_in(&mut self, provider: crate::agent::Provider) {
        self.headline = format!("You've since signed in to {}", sign_in_name(provider));
        self.status = "Not needed".to_owned();
        self.outcome = TerminalOutcome::Unknown;
    }

    /// Says of an install whether its agent is there now, whatever status the
    /// installer ended with.
    fn settle_install(&mut self, provider: crate::agent::Provider, end: InstallEnd) {
        let name = crate::account::install::name(provider);
        let (headline, status, outcome) = match end {
            InstallEnd::Looking => (
                format!("Looking for {name}…"),
                "Checking",
                TerminalOutcome::Unknown,
            ),
            InstallEnd::Installed => (
                format!("Installed {name}"),
                "Finished",
                TerminalOutcome::Clean,
            ),
            InstallEnd::Missing => (
                format!("{name} wasn't installed"),
                "Not finished",
                TerminalOutcome::Failed,
            ),
            InstallEnd::Unknown => (
                format!("Couldn't check whether {name} was installed"),
                "Not checked",
                TerminalOutcome::Unknown,
            ),
        };
        self.headline = headline;
        self.status = status.to_owned();
        self.outcome = outcome;
    }

    /// Says of a clone what became of the repository. Without its final screen,
    /// what there was to look at first is only known by running it again.
    fn settle_clone(&mut self, folder: &Path, end: CloneEnd, screen_is_gone: bool) {
        let name = clone_name(folder);
        let (headline, status, outcome) = match end {
            CloneEnd::Cloned => (format!("Cloned {name}"), "Finished", TerminalOutcome::Clean),
            CloneEnd::LookFirst if screen_is_gone => (
                format!("{name} is in its folder. Try again to check it"),
                "May be incomplete",
                TerminalOutcome::Unknown,
            ),
            CloneEnd::LookFirst => (
                format!("{name} is in its folder"),
                "Look above",
                TerminalOutcome::Unknown,
            ),
            CloneEnd::Failed => (
                format!("{name} wasn't cloned"),
                "Not finished",
                TerminalOutcome::Failed,
            ),
        };
        self.headline = headline;
        self.status = status.to_owned();
        self.outcome = outcome;
    }
}

pub(super) fn terminal_end_report(session: &TerminalSession) -> TerminalEndReport {
    let name = terminal_process_name(session);
    let last_exit = match &session.continuity {
        TerminalContinuity::RelaunchAvailable {
            last_exit: Some(last_exit),
            ..
        }
        | TerminalContinuity::Exited { last_exit } => Some(last_exit),
        _ => None,
    };
    let (outcome, headline, status) =
        match last_exit.map(|exit| (exit.code, exit.signal.as_deref())) {
            // The host names a signal the way a shell does -- "Killed",
            // "Terminated", "Hangup" -- and a signalled end has no status of
            // its own worth showing beside that name.
            Some((_, Some(signal))) => (
                TerminalOutcome::Stopped,
                format!("{name} was stopped"),
                signal.to_owned(),
            ),
            Some((Some(0), None)) => (
                TerminalOutcome::Clean,
                format!("{name} exited"),
                "exit 0".to_owned(),
            ),
            Some((Some(code), None)) => (
                TerminalOutcome::Failed,
                format!("{name} exited with code {code}"),
                format!("exit {code}"),
            ),
            Some((None, None)) | None => (
                TerminalOutcome::Unknown,
                format!("{name} ended"),
                "ended".to_owned(),
            ),
        };
    // Which program signed the reader in isn't news; whether it did is.
    let headline = match sign_in_service(&session.launch) {
        Some(name) => match outcome {
            TerminalOutcome::Clean => format!("Signed in to {name}"),
            TerminalOutcome::Failed | TerminalOutcome::Stopped => {
                format!("Signing in to {name} didn't finish")
            }
            TerminalOutcome::Unknown => format!("Sign-in to {name} ended"),
        },
        None => headline,
    };
    // A status code says nothing about a sign-in to whoever signs in.
    let status = match outcome {
        _ if sign_in_service(&session.launch).is_none() => status,
        TerminalOutcome::Clean => "Finished".to_owned(),
        TerminalOutcome::Failed | TerminalOutcome::Stopped => "Not finished".to_owned(),
        TerminalOutcome::Unknown => status,
    };
    TerminalEndReport {
        headline,
        status,
        outcome,
        at_unix_ms: last_exit.map(|exit| exit.occurred_at_unix_ms),
    }
}

/// Looks again at a terminal whose program just finished. An ordinary end
/// completes the terminal meanwhile.
pub(super) fn look_after_exit(card: CardId, worker: Option<uuid::Uuid>) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(EXIT_SETTLES).await;
        Message::TerminalProgramExited { card, worker }
    })
}

/// Has `card` ask for its final screen again at `at`.
fn ask_again(card: CardId, at: Instant) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep_until(at.into()).await;
        Message::RetainedOutputDue(card)
    })
}

/// Attaches to the final screen the daemon kept for an ended terminal, or
/// `None` when it kept none. Attaching grants nothing: the daemon refuses
/// input, resizing and scrolling for a terminal whose process has ended.
fn attach_retained(
    endpoint: super::device_keys::PaneEndpoint,
    card: CardId,
    session: &TerminalSession,
    sender: async_channel::Sender<TerminalWakeup>,
) -> Result<Option<TerminalSurface>, NoRetainedOutput> {
    let unreachable = |error: String| {
        tracing::debug!(terminal = %session.id, %error, "final terminal screen could not be attached");
        NoRetainedOutput::Unreachable
    };
    let endpoint = endpoint.map_err(|unavailable| unreachable(unavailable.to_string()))?;
    let (socket, proof, terminals) = {
        let crate::terminal::ReadyDaemon { socket, mut client } =
            crate::terminal::connect_ready_daemon_at(
                endpoint,
                crate::notifications::Application::Cagents,
            )
            .map_err(|error| unreachable(error.to_string()))?;
        let terminals = client
            .list()
            .map_err(|error| unreachable(error.to_string()))?;
        (socket, client.proof().clone(), terminals)
    };
    let Some(retained) = terminals.iter().find(|terminal| {
        terminal.session.id == session.id
            && terminal.session.launch == session.launch
            && !terminal.screen_lost_after_crash
    }) else {
        return Ok(None);
    };
    match retained.session.continuity {
        TerminalContinuity::RelaunchAvailable { .. } => {}
        TerminalContinuity::Live { .. } | TerminalContinuity::DetachedSameBoot { .. } => {
            return Err(NoRetainedOutput::StillRunning);
        }
        _ => return Ok(None),
    }
    let handle = HostedTerminalHandle::connect_at(socket, session.id, Some(proof), move |wake| {
        let _ = sender.try_send(TerminalWakeup {
            card,
            generation: wake.generation,
        });
    })
    .map_err(|error| unreachable(error.to_string()))?;
    handle
        .wait_until_attached(RETAINED_ATTACH_TIMEOUT)
        .map_err(unreachable)?;
    Ok(Some(TerminalSurface::from(handle)))
}

/// Whether Enter was meant for the final screen of a terminal this window saw
/// end at `seen`. One that had ended before the window showed it has none.
fn enter_relaunches(seen: Option<Instant>, now: Instant) -> bool {
    seen.is_none_or(|seen| now.duration_since(seen) >= ENTER_RELAUNCH_GRACE)
}

/// Where a terminal action originated, including the launch in that pane.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct TerminalSource {
    pub(super) card: CardId,
    terminal: TerminalId,
    launch: LaunchRecipe,
}

impl std::fmt::Debug for TerminalSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalSource")
            .field("card", &self.card)
            .field("terminal", &self.terminal)
            .finish_non_exhaustive()
    }
}

impl TerminalSource {
    fn new(card: CardId, session: &TerminalSession) -> Self {
        Self {
            card,
            terminal: session.id,
            launch: session.launch.clone(),
        }
    }

    pub(super) fn current(app: &Cagents, card: CardId) -> Option<Self> {
        let state = app
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        if app.pane_close_owned(card) || matches!(app.residency(card), Residency::Hydrating { .. })
        {
            return None;
        }
        let CardKind::Terminal(session) = &state.kind else {
            return None;
        };
        Some(Self::new(card, session))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputIntent {
    source: TerminalSource,
    path: PathBuf,
}

impl OutputIntent {
    fn new(card: CardId, session: &TerminalSession) -> Option<Self> {
        Some(Self {
            source: TerminalSource::new(card, session),
            path: session.transcript_path.clone()?,
        })
    }

    pub(super) fn open(self, app: &mut Cagents) -> Task<Message> {
        let card = self.source.card;
        if TerminalSource::current(app, card).as_ref() != Some(&self.source)
            || app
                .ended_terminal(card)
                .and_then(|session| session.transcript_path.as_ref())
                != Some(&self.path)
        {
            return Task::none();
        }
        match Url::from_file_path(&self.path) {
            Ok(url) => app.open_document_link(Some(card), url.as_str()),
            Err(()) => Task::none(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EndedTerminalActionsProps {
    pub(super) process_name: String,
    pub(super) relaunch: TerminalRelaunch,
    pub(super) relaunch_explanation: String,
    pub(super) may_open_conversation: bool,
    pub(super) diagnostics: super::terminal_failure::TerminalDiagnosticsProps,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EndedTimeCaption {
    pub(super) label: String,
    pub(super) tooltip: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EndedTerminalFooterProps {
    pub(super) report: TerminalEndReport,
    /// Preformatted relative time caption and full-timestamp tooltip computed
    /// outside the pure builder so minute/hour/midnight/timezone transitions
    /// invalidate automatically and the pure builder never reads wall clock.
    pub(super) ended_time: Option<EndedTimeCaption>,
    pub(super) output_intent: Option<OutputIntent>,
    pub(super) actions: Option<EndedTerminalActionsProps>,
    /// Something the program started still runs.
    pub(super) left_running: bool,
    /// Whether closing the pane asks before stopping that.
    pub(super) close_asks: bool,
}

pub(super) fn ended_terminal_footer_view<'a>(
    card: CardId,
    props: &EndedTerminalFooterProps,
) -> Element<'a, Message> {
    let mut summary: Vec<Element<'a, Message>> = vec![
        crate::ui_controls::badge(props.report.status.clone(), props.report.outcome.tone()),
        design::heading(props.report.headline.clone())
            .wrapping(cosmic::iced::widget::text::Wrapping::None)
            .into(),
    ];
    if let Some(ended_time) = &props.ended_time {
        summary.push(crate::interaction::tooltip(
            design::caption(ended_time.label.clone())
                .wrapping(cosmic::iced::widget::text::Wrapping::None),
            ended_time.tooltip.clone(),
        ));
    }
    let summary = widget::row::with_children(summary)
        .spacing(space::M)
        .align_y(Alignment::Center);

    let mut actions: Vec<Element<'a, Message>> = Vec::with_capacity(4);
    // The pane's own controls draw the same named diagnostics; drawn
    // twice in one tree, their state would be shared between both.
    if let Some(action_props) = &props.actions {
        actions.push(super::terminal_failure::terminal_diagnostic_controls_view(
            card,
            &action_props.diagnostics,
            super::terminal_failure::DiagnosticsEnd::Trailing,
        ));
    }
    if let Some(intent) = props.output_intent.clone().map(Box::new) {
        actions.push(crate::ui_controls::owned(
            intent.clone(),
            crate::ui_controls::icon_button(Icon::OpenFile, "Open saved output")
                .on_press(Message::OpenTerminalOutput(intent))
                .id(card_control_id(card, "ended.output")),
        ));
    }
    if let Some(action_props) = &props.actions {
        if !action_props.relaunch.closes() {
            actions.push(
                crate::ui_controls::button::secondary("Close")
                    .id(card_control_id(card, "ended.close"))
                    .name(format!("Close {}", action_props.process_name))
                    .on_press(Message::CloseCard(card))
                    .into(),
            );
        }
        // The final screen keeps keyboard focus, and Enter there presses
        // this; the tooltip is where that is said without crowding the row.
        actions.push(crate::interaction::tooltip(
            crate::ui_controls::button::primary(action_props.relaunch.label())
                .keep_room_for(
                    action_props
                        .may_open_conversation
                        .then_some(TerminalRelaunch::OpenConversation.label()),
                )
                .id(card_control_id(card, "ended.relaunch"))
                .on_press(action_props.relaunch.message(card)),
            crate::interaction::RichTip::new(action_props.relaunch_explanation.clone())
                .shortcut("Enter"),
        ));
    }

    // Beside a summary they would cut short, the actions go beneath it, and on
    // more than one line where they need to. The main one, the last, is whole.
    let mut rows: Vec<Element<'a, Message>> = vec![
        crate::ui_controls::labeled_controls(widget::container(summary).clip(true), actions)
            .min_label(f32::INFINITY)
            .spacing(space::S)
            .label_gap(space::L)
            .stacked_gap(space::S)
            .into(),
    ];
    if let Some(reason) = props
        .actions
        .as_ref()
        .and_then(|actions| actions.diagnostics.device.clone())
    {
        rows.push(design::caption(reason).into());
    }
    if props.left_running {
        rows.push(
            design::caption(format!(
                "Something it started is still running. {}",
                closing_stops(props.close_asks)
            ))
            .into(),
        );
    }

    footer_surface(widget::column::with_children(rows).spacing(space::S).into())
}

/// What closing the pane does to what the program left running.
fn closing_stops(asks: bool) -> &'static str {
    if asks {
        "Closing the pane asks before stopping it."
    } else {
        "Closing the pane stops it."
    }
}

/// `fish ended. Something it started is still running.`
pub(super) fn left_running_headline(session: &TerminalSession) -> String {
    format!(
        "{} ended. Something it started is still running.",
        terminal_process_name(session)
    )
}

/// The footer of a terminal whose program finished before what it started. It
/// wraps in a narrow pane, as its second sentence is the news.
pub(super) fn left_running_footer_view<'a>(
    headline: String,
    close_asks: bool,
) -> Element<'a, Message> {
    footer_surface(
        widget::row::with_children(vec![
            crate::ui_controls::badge("ended".to_owned(), TerminalOutcome::Unknown.tone()),
            widget::column::with_children(vec![
                design::heading(headline).width(Length::Fill).into(),
                design::caption(format!(
                    "You can restart here once it ends. {}",
                    closing_stops(close_asks)
                ))
                .into(),
            ])
            .spacing(space::XXS)
            .width(Length::Fill)
            .into(),
        ])
        .spacing(space::M)
        .align_y(Alignment::Center)
        .into(),
    )
}

fn footer_surface(content: Element<'_, Message>) -> Element<'_, Message> {
    widget::container(content)
        .padding([space::S, space::L])
        .width(Length::Fill)
        // What a very narrow card has no room for is clipped rather than
        // spilled over its neighbour.
        .clip(true)
        .class(cosmic::theme::Container::custom(|theme| {
            widget::container::Style {
                background: Some(iced::Background::Color(design::raised(theme))),
                border: iced::Border {
                    color: design::hairline(theme),
                    width: design::BORDER_WIDTH,
                    ..Default::default()
                },
                ..Default::default()
            }
        }))
        .into()
}

impl Cagents {
    /// Whether the card says that it can't show `session`'s final screen.
    fn final_screen_is_gone(&self, session: &TerminalSession) -> bool {
        matches!(
            self.terminal_recovery.retained_outputs.get(&session.id),
            Some(
                RetainedOutput::Discarded
                    | RetainedOutput::Missing { .. }
                    | RetainedOutput::Attaching { again: Some(_) }
            )
        )
    }

    /// The primary action an ended terminal's card offers.
    pub(super) fn terminal_relaunch(
        &self,
        card: CardId,
        session: &TerminalSession,
    ) -> TerminalRelaunch {
        if let Some(end) = self.sign_in_end(card, session) {
            return match end {
                SignInEnd::Worked { to_chat: true } | SignInEnd::Settled { to_chat: true } => {
                    TerminalRelaunch::BackToChat
                }
                SignInEnd::Worked { to_chat: false } | SignInEnd::Settled { to_chat: false } => {
                    TerminalRelaunch::Done
                }
                SignInEnd::Unfinished => TerminalRelaunch::SignInAgain,
            };
        }
        if crate::github_sign_in::signs_in(&session.launch) && terminal_ended(session) {
            return if signed_in(session) {
                TerminalRelaunch::Done
            } else {
                TerminalRelaunch::SignInAgain
            };
        }
        if let Some((_, end)) = self.install_end(card, session) {
            return match end {
                InstallEnd::Installed => TerminalRelaunch::Done,
                InstallEnd::Missing => TerminalRelaunch::InstallAgain,
                InstallEnd::Looking | InstallEnd::Unknown => TerminalRelaunch::LookAgain,
            };
        }
        if let Some((_, end)) = clone_end(session) {
            return match end {
                CloneEnd::LookFirst if self.final_screen_is_gone(session) => {
                    TerminalRelaunch::CloneAgain
                }
                CloneEnd::Cloned | CloneEnd::LookFirst => TerminalRelaunch::OpenProject,
                CloneEnd::Failed => TerminalRelaunch::CloneAgain,
            };
        }
        if self.completed_terminal_has_native_owner(card) {
            TerminalRelaunch::OpenConversation
        } else if self.relaunch_already_open(card).is_some() {
            TerminalRelaunch::ShowOpen
        } else {
            match super::terminal_relaunch_plan(session) {
                Ok(super::Relaunch::Resume) => TerminalRelaunch::Resume,
                Ok(super::Relaunch::Picker(_)) => TerminalRelaunch::Choose,
                Ok(super::Relaunch::Rerun) => TerminalRelaunch::Restart,
                Err(_) => TerminalRelaunch::NewTerminal,
            }
        }
    }

    /// Whether a finished agent's action may read Open conversation while
    /// its footer shows. That depends on whether this window still holds the
    /// agent's conversation, or has it open in another pane, which can change
    /// under a footer already in view, so the action keeps that label's room
    /// either way.
    fn terminal_relaunch_may_open_conversation(
        &self,
        card: CardId,
        session: &TerminalSession,
    ) -> bool {
        self.ended_terminal(card).is_some() && chat_ui::conversion(session).is_ok()
    }

    /// Records that this window has just seen `card`'s terminal end, if it has
    /// ended. When the end was is another matter: a device says that by its
    /// own clock, which can be off from this computer's by minutes.
    pub(super) fn terminal_end_seen(&mut self, card: CardId) {
        let Some(terminal) = self.ended_terminal(card).map(|session| session.id) else {
            return;
        };
        let now = Instant::now();
        let seen = &mut self.terminal_recovery.ends_seen;
        seen.retain(|_, seen| !enter_relaunches(Some(*seen), now));
        seen.insert(terminal, now);
    }

    /// Relaunches an ended terminal from Enter on its final screen, unless the
    /// key followed the end too closely to have been meant for it.
    pub(super) fn relaunch_from_ended_screen(&mut self, card: CardId) -> Task<Message> {
        let settled = self.ended_terminal(card).is_some_and(|session| {
            let seen = self.terminal_recovery.ends_seen.get(&session.id);
            enter_relaunches(seen.copied(), Instant::now())
        });
        let Some(relaunch) = self
            .ended_terminal(card)
            .filter(|_| settled)
            .map(|session| self.terminal_relaunch(card, session))
        else {
            return Task::none();
        };
        // Going to a pane already open writes nothing.
        if relaunch != TerminalRelaunch::ShowOpen && self.refuse_workspace_write() {
            return Task::none();
        }
        match relaunch {
            TerminalRelaunch::NewTerminal => {
                self.update_terminal_failure(super::terminal_failure::Action::NewTerminal(card))
            }
            TerminalRelaunch::BackToChat | TerminalRelaunch::Done => self.leave_sign_in(card),
            TerminalRelaunch::LookAgain => {
                self.account_ui.look_again();
                self.locate_accounts()
            }
            TerminalRelaunch::OpenProject => self.open_clone(card),
            _ => self.retry_card(card),
        }
    }

    /// Asks the daemon for the final screens of ended cards that are coming
    /// into view. A screen the daemon no longer holds does not come back, so
    /// that answer is final; a daemon that could not be reached is asked
    /// again after a pause.
    pub(super) fn attach_retained_outputs(
        &mut self,
        cards: impl IntoIterator<Item = CardId>,
    ) -> Task<Message> {
        let now = Instant::now();
        let mut tasks = Vec::new();
        for card in cards {
            if !matches!(self.cards.get(&card), Some(CardRuntime::Completed))
                || self.terminal_close_pending(card)
                || self.terminal_close_state.closed_cards.contains(&card)
            {
                continue;
            }
            let Some(session) = self.ended_terminal(card).cloned() else {
                continue;
            };
            // A sign-in's screen can hold a pasted authorization code, which
            // is why it keeps no saved output either; it stays gone.
            if crate::account::login::is_sign_in(&session.launch) {
                self.terminal_recovery
                    .retained_outputs
                    .entry(session.id)
                    .or_insert(RetainedOutput::Withheld);
                continue;
            }
            let again = match self.terminal_recovery.retained_outputs.get(&session.id) {
                None => None,
                Some(RetainedOutput::Missing { why, retry_at }) if *retry_at <= now => Some(*why),
                Some(_) => continue,
            };
            self.terminal_recovery
                .retained_outputs
                .insert(session.id, RetainedOutput::Attaching { again });
            let sender = self.terminal_adoption.wake_tx.clone();
            let endpoint = self.card_endpoint(card);
            tasks.push(cosmic::task::future(async move {
                let terminal = session.id;
                let result = tokio::task::spawn_blocking(move || {
                    attach_retained(endpoint, card, &session, sender)
                })
                .await
                .unwrap_or(Err(NoRetainedOutput::Unreachable));
                Message::RetainedTerminalAttached {
                    card,
                    terminal,
                    result,
                }
            }));
        }
        Task::batch(tasks)
    }

    pub(super) fn retained_terminal_attached(
        &mut self,
        card: CardId,
        terminal: TerminalId,
        result: Result<Option<TerminalSurface>, NoRetainedOutput>,
    ) -> Task<Message> {
        // The card may have been closed, restarted or already given a surface
        // while the daemon answered; then this screen belongs to nobody.
        let current = matches!(self.cards.get(&card), Some(CardRuntime::Completed))
            && !self.terminal_close_pending(card)
            && !self.terminal_close_state.closed_cards.contains(&card)
            && self
                .ended_terminal(card)
                .is_some_and(|session| session.id == terminal);
        let outcome = match result {
            Ok(Some(surface)) if current => {
                self.terminal_recovery.retained_outputs.remove(&terminal);
                let previous = self.card_keyboard_focus(card);
                if surface
                    .set_theme(
                        self.effective_terminal_theme(),
                        self.settings.terminal_minimum_contrast,
                    )
                    .is_ok()
                {
                    self.resolve_notice(NoticeKey::Terminal(card, TerminalTopic::Theme));
                    self.clear_refused_terminal_theme(card);
                }
                self.cards.insert(card, CardRuntime::Terminal(surface));
                let mut tasks = vec![self.drain_terminal(card, 0)];
                // If the relaunch button held focus, give it to the screen so
                // Enter reaches a single action.
                tasks.push(self.handoff_pane_keyboard(card, previous));
                return Task::batch(tasks);
            }
            Ok(Some(surface)) => {
                self.terminal_recovery.retained_outputs.remove(&terminal);
                self.retire_terminal_surface(surface, false);
                return Task::none();
            }
            Ok(None) => RetainedOutput::Discarded,
            Err(why) => {
                let retry_at = Instant::now() + RETAINED_RETRY_INTERVAL;
                self.terminal_recovery
                    .retained_outputs
                    .insert(terminal, RetainedOutput::Missing { why, retry_at });
                // What still runs ends by itself, with nothing else happening
                // in a pane left in view. A daemon out of reach is asked with
                // the next sweep instead: asking may start one.
                return match why {
                    NoRetainedOutput::StillRunning => ask_again(card, retry_at),
                    NoRetainedOutput::Unreachable => Task::none(),
                };
            }
        };
        self.terminal_recovery
            .retained_outputs
            .insert(terminal, outcome);
        // The primary action stays mounted when the screen is unavailable.
        Task::none()
    }

    /// Asks again for a final screen a card in view could not have. One out of
    /// view asks when it comes back.
    pub(super) fn retained_output_due(&mut self, card: CardId) -> Task<Message> {
        // The strip's own visibility, as in a sweep: a card with nothing
        // running has no exposure kept up to date.
        if self.workspace.visibility(card) != Some(VisibilityClass::Visible)
            && self.chrome_ui.workspace_switcher_preview != Some(card)
        {
            return Task::none();
        }
        // The close may yet be called off.
        if self.terminal_close_pending(card) {
            return ask_again(card, Instant::now() + RETAINED_RETRY_INTERVAL);
        }
        self.attach_retained_outputs([card])
    }

    pub(super) fn ended_terminal_footer_props(
        &self,
        card: CardId,
        session: &TerminalSession,
        pane_offers_actions: bool,
    ) -> EndedTerminalFooterProps {
        let mut report = terminal_end_report(session);
        if let Some(SignInEnd::Settled { .. }) = self.sign_in_end(card, session)
            && let Some(provider) = sign_in_provider(&session.launch)
        {
            report.settle_sign_in(provider);
        }
        let install = self.install_end(card, session);
        if let Some((provider, end)) = install {
            report.settle_install(provider, end);
        }
        let clone = clone_end(session);
        if let Some((folder, end)) = clone {
            report.settle_clone(folder, end, self.final_screen_is_gone(session));
        }
        let ended_time = report
            .at_unix_ms
            .filter(|at| *at > 0)
            .and_then(|at| u64::try_from(at).ok())
            .and_then(crate::ui_controls::timestamp_ms)
            .map(|at| {
                let calendar = crate::ui_controls::Calendar::now();
                EndedTimeCaption {
                    label: calendar.recent(at).text,
                    tooltip: calendar.full(at),
                }
            });
        let output_intent = OutputIntent::new(card, session);
        let actions = (!pane_offers_actions).then(|| {
            let relaunch = self.terminal_relaunch(card, session);
            EndedTerminalActionsProps {
                process_name: if sign_in_service(&session.launch).is_some() {
                    "sign-in".to_owned()
                } else if install.is_some() {
                    "install".to_owned()
                } else if clone.is_some() {
                    "clone".to_owned()
                } else {
                    terminal_process_name(session).into_owned()
                },
                relaunch,
                relaunch_explanation: relaunch.explanation(session),
                may_open_conversation: self.terminal_relaunch_may_open_conversation(card, session),
                diagnostics: self.terminal_diagnostics_props(card),
            }
        });
        EndedTerminalFooterProps {
            report,
            ended_time,
            output_intent,
            actions,
            left_running: self.program_left_terminal(card),
            close_asks: self.asks(super::terminal_close::QUESTION),
        }
    }

    /// The footer an ended terminal shows under its final screen: how the
    /// process ended, when, and what can be done next. Under a failed pane,
    /// or one a Retry is checking, the pane's own controls already offer
    /// Close, the next attempt and the diagnostics, so the footer keeps only
    /// how the process ended and its saved output.
    #[cfg(test)]
    pub(super) fn ended_terminal_footer<'a>(
        &self,
        card: CardId,
        session: &TerminalSession,
        pane_offers_actions: bool,
    ) -> Element<'a, Message> {
        ended_terminal_footer_view(
            card,
            &self.ended_terminal_footer_props(card, session, pane_offers_actions),
        )
    }

    /// What an ended card shows where its final screen would be, while the
    /// daemon is asked for it and once the daemon has said it kept none.
    pub(super) fn ended_terminal_placeholder<'a>(
        &self,
        card: CardId,
        session: Option<&TerminalSession>,
    ) -> Element<'a, Message> {
        let outcome =
            session.and_then(|session| self.terminal_recovery.retained_outputs.get(&session.id));
        let detail = match outcome {
            Some(RetainedOutput::Discarded) => {
                "The terminal host no longer holds its final screen."
            }
            Some(RetainedOutput::Withheld) => {
                "Sign-in output is not kept, so codes are not left on screen."
            }
            Some(
                RetainedOutput::Missing { why, .. }
                | RetainedOutput::Attaching { again: Some(why) },
            ) => match why {
                NoRetainedOutput::Unreachable => {
                    "Its final screen could not be loaded from the terminal host."
                }
                NoRetainedOutput::StillRunning => {
                    "Something it started is still running. Its final screen shows once that ends."
                }
            },
            // Not asked for yet, or on its way: usually answered within a
            // frame or two, so a message that flashes up and away is noise.
            Some(RetainedOutput::Attaching { again: None }) | None => {
                return iced::widget::Space::new()
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into();
            }
        };
        let mut children: Vec<Element<'a, Message>> = vec![
            crate::ui_controls::passive_icon(Icon::Terminal, design::STATUS_ICON_SIZE),
            design::heading("Output not available").into(),
            design::caption(detail)
                .align_x(Alignment::Center)
                .wrapping(cosmic::iced::widget::text::Wrapping::Word)
                .into(),
        ];
        if let Some(intent) = session
            .and_then(|session| OutputIntent::new(card, session))
            .map(Box::new)
        {
            children.push(crate::ui_controls::owned(
                intent.clone(),
                crate::ui_controls::button::quiet("Open saved output")
                    .on_press(Message::OpenTerminalOutput(intent)),
            ));
        }
        widget::container(
            widget::column::with_children(children)
                .align_x(Alignment::Center)
                .spacing(space::S)
                .max_width(STATUS_SURFACE_MAX_WIDTH),
        )
        .center(Length::Fill)
        .padding(space::XL)
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ended(program: &str, code: Option<i32>, signal: Option<&str>) -> TerminalSession {
        let launch = LaunchRecipe {
            unset_environment: Default::default(),
            program: program.into(),
            arguments: Vec::new(),
            working_directory: PathBuf::from("/work"),
            environment: Default::default(),
        };
        let mut session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: launch.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: launch,
                last_exit: None,
            },
        };
        transition_terminal_to_relaunchable(
            &mut session,
            TerminalExit {
                code,
                signal: signal.map(str::to_owned),
                occurred_at_unix_ms: 42_000,
            },
        );
        session
    }

    #[test]
    fn a_report_names_the_process_and_how_it_ended() {
        for (program, code, signal, outcome, headline, status) in [
            (
                "/usr/bin/fish",
                Some(0),
                None,
                TerminalOutcome::Clean,
                "fish exited",
                "exit 0",
            ),
            (
                "cargo",
                Some(101),
                None,
                TerminalOutcome::Failed,
                "cargo exited with code 101",
                "exit 101",
            ),
            (
                "/bin/sh",
                None,
                Some("Killed"),
                TerminalOutcome::Stopped,
                "sh was stopped",
                "Killed",
            ),
            (
                "claude",
                None,
                None,
                TerminalOutcome::Unknown,
                "Claude Code ended",
                "ended",
            ),
        ] {
            let report = terminal_end_report(&ended(program, code, signal));
            assert_eq!(report.outcome, outcome, "{program}");
            assert_eq!(report.headline, headline);
            assert_eq!(report.status, status);
            assert_eq!(report.at_unix_ms, Some(42_000));
        }
    }

    #[test]
    fn a_signal_outranks_the_status_it_leaves_behind() {
        // A shell reports a signalled child as 128+n; the card must not.
        let report = terminal_end_report(&ended("bash", Some(137), Some("Killed")));
        assert_eq!(report.outcome, TerminalOutcome::Stopped);
        assert_eq!(report.status, "Killed");
    }

    /// A restored ended card: its process ended before the window started.
    fn restored_ended_card() -> (Cagents, CardId, TerminalId) {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.set_residency(card, Residency::Hibernated);
        let state = app.card_state_mut(card).unwrap();
        let CardKind::Terminal(session) = &mut state.kind else {
            panic!("terminal fixture");
        };
        transition_terminal_to_relaunchable(session, terminal_exit(1, None));
        let terminal = session.id;
        app.cards.insert(card, CardRuntime::Completed);
        (app, card, terminal)
    }

    #[test]
    fn terminal_attachments_keep_sidebar_focus() {
        use super::super::tests::{context_inspector_test_app, focused};

        #[derive(Clone, Copy, Debug)]
        enum Attachment {
            Live,
            Retained,
            Discarded,
        }

        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("terminal.sock");
        // Keep the fixture connected but leave its handshake pending so an
        // unrelated transport error cannot change the card under the callback.
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for (attachment, sidebar_has_focus) in [
            (Attachment::Live, true),
            (Attachment::Retained, true),
            (Attachment::Discarded, true),
            (Attachment::Live, false),
            (Attachment::Retained, false),
            (Attachment::Discarded, false),
        ] {
            let (mut app, card, terminal) = if matches!(attachment, Attachment::Live) {
                let mut app = context_inspector_test_app(true);
                let card = app.workspace.focused().unwrap();
                let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
                    panic!("expected a terminal");
                };
                let terminal = session.id;
                app.register_presence(card, Exposure::Visible, Residency::Hydrating { epoch: 1 });
                (app, card, terminal)
            } else {
                restored_ended_card()
            };
            app.workspace.resize_viewport(1200.0);
            app.workspace.discard_widget_focus_request(card);
            app.refresh_ui.focused = true;
            assert!(app.card_holds_keyboard(card));

            let previous = if sidebar_has_focus {
                app.sidebar_model
                    .projects
                    .push(sidebar::SidebarProject::new(
                        crate::model::ProjectId::new(),
                        crate::repository::RepositoryId(uuid::Uuid::new_v4()),
                        "Project".into(),
                        "/repo".into(),
                        Vec::new(),
                        Vec::new(),
                    ));
                drop(app.update(Message::FocusProjectSearch));
                sidebar::search_focus_id()
            } else {
                app.card_keyboard_focus(card)
            };
            let focus_previous =
                || iced::widget::operation::focus(previous.clone()).map(cosmic::Action::App);
            assert_eq!(focused(&app, focus_previous()), Some(previous.clone()));
            let surface = || {
                TerminalSurface::from(
                    HostedTerminalHandle::connect_at(&socket, terminal, None, |_| {}).unwrap(),
                )
            };
            let arrived = match attachment {
                Attachment::Live => {
                    let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
                        panic!("expected a terminal");
                    };
                    let session = session.clone();
                    app.terminal_started_for_operation(
                        card,
                        terminal,
                        Ok(StartedTerminal {
                            handle: surface(),
                            session,
                            spawned: false,
                            save_failure: None,
                        }),
                        Some(TerminalStartIntent::Background),
                    )
                }
                Attachment::Retained => {
                    app.retained_terminal_attached(card, terminal, Ok(Some(surface())))
                }
                Attachment::Discarded => app.retained_terminal_attached(card, terminal, Ok(None)),
            };
            let expected = if sidebar_has_focus {
                previous.clone()
            } else {
                app.card_keyboard_focus(card)
            };
            assert_eq!(
                focused(&app, focus_previous().chain(arrived)),
                Some(expected),
                "{attachment:?}, sidebar focus: {sidebar_has_focus}",
            );
        }
    }

    #[test]
    fn a_restored_ended_card_asks_for_its_final_screen_once() {
        let (mut app, card, terminal) = restored_ended_card();
        // Dropping the task never connects to a daemon.
        drop(app.attach_retained_outputs([card]));
        assert_eq!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(&RetainedOutput::Attaching { again: None })
        );

        let _ = app.update(Message::RetainedTerminalAttached {
            card,
            terminal,
            result: Ok(None),
        });
        assert_eq!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(&RetainedOutput::Discarded)
        );
        // The card keeps its place and its end; nothing asks again.
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
        assert!(app.ended_terminal(card).is_some());
        drop(app.attach_retained_outputs([card]));
        assert_eq!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(&RetainedOutput::Discarded)
        );
    }

    #[test]
    fn a_failed_attach_leaves_the_card_ended_and_quiet() {
        let (mut app, card, terminal) = restored_ended_card();
        drop(app.attach_retained_outputs([card]));
        app.status = None;
        app.notices.clear();
        let _ = app.update(Message::RetainedTerminalAttached {
            card,
            terminal,
            result: Err(NoRetainedOutput::Unreachable),
        });
        assert!(matches!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(RetainedOutput::Missing { .. })
        ));
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
        // The end is already reported in the card; a missing old screen is
        // not an error the reader has to acknowledge.
        assert_eq!(crate::app::tests::last_notice(&app), None);
    }

    #[test]
    fn an_unreachable_host_is_asked_again_after_a_pause() {
        let (mut app, card, terminal) = restored_ended_card();
        drop(app.attach_retained_outputs([card]));
        let _ = app.update(Message::RetainedTerminalAttached {
            card,
            terminal,
            result: Err(NoRetainedOutput::Unreachable),
        });
        // The next visibility pass, moments later, does not ask again.
        drop(app.attach_retained_outputs([card]));
        assert!(matches!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(RetainedOutput::Missing { .. })
        ));

        // Once the pause has passed, it does.
        app.terminal_recovery.retained_outputs.insert(
            terminal,
            RetainedOutput::Missing {
                why: NoRetainedOutput::Unreachable,
                retry_at: Instant::now(),
            },
        );
        drop(app.attach_retained_outputs([card]));
        assert_eq!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(&RetainedOutput::Attaching {
                again: Some(NoRetainedOutput::Unreachable)
            })
        );
    }

    /// A reopened window has only the timer to ask again: nothing else
    /// happens in a pane left in view.
    #[tokio::test(start_paused = true)]
    async fn a_card_in_view_asks_again_by_itself_once_what_was_left_running_may_have_ended() {
        use cosmic::iced::futures::StreamExt;

        let (mut app, card, terminal) = restored_ended_card();
        app.workspace.resize_viewport(1_200.0);
        drop(app.attach_retained_outputs([card]));
        let retry = app.update(Message::RetainedTerminalAttached {
            card,
            terminal,
            result: Err(NoRetainedOutput::StillRunning),
        });
        assert!(matches!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(RetainedOutput::Missing {
                why: NoRetainedOutput::StillRunning,
                ..
            })
        ));
        let mut actions = cosmic::iced::runtime::task::into_stream(retry).expect("a retry");
        let mut due = None;
        while let Some(action) = actions.next().await {
            if let cosmic::iced::runtime::Action::Output(cosmic::Action::App(message)) = action {
                due = Some(message);
            }
        }
        let due = due.expect("it asks again");
        // The clock the pause is kept by isn't the paused one.
        app.terminal_recovery.retained_outputs.insert(
            terminal,
            RetainedOutput::Missing {
                why: NoRetainedOutput::StillRunning,
                retry_at: Instant::now(),
            },
        );
        drop(app.update(due));
        assert_eq!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(&RetainedOutput::Attaching {
                again: Some(NoRetainedOutput::StillRunning)
            })
        );
    }

    #[test]
    fn an_ended_sign_in_withholds_its_final_screen() {
        let (mut app, card, terminal) = restored_ended_card();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        session.launch.program = "claude".into();
        session.launch.arguments = vec!["auth".into(), "login".into()];
        drop(app.attach_retained_outputs([card]));
        assert_eq!(
            app.terminal_recovery.retained_outputs.get(&terminal),
            Some(&RetainedOutput::Withheld)
        );
    }

    #[test]
    fn a_live_card_is_never_asked_for_a_final_screen() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.cards.insert(card, CardRuntime::Loading);
        drop(app.attach_retained_outputs([card]));
        assert!(app.terminal_recovery.retained_outputs.is_empty());
    }

    #[test]
    fn a_second_relaunch_waits_for_the_first() {
        let (mut app, card, terminal) = restored_ended_card();
        // Dropping the task never launches anything.
        drop(app.retry_card(card));
        let CardKind::Terminal(first) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        let first = first.id;
        assert_ne!(first, terminal);
        assert!(app.terminal_start_in_flight(card));

        // The same Enter reaching both the final screen and a focused
        // Restart button must not start, and so tear down, a second one.
        drop(app.retry_card(card));
        let CardKind::Terminal(current) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        assert_eq!(current.id, first);
    }

    /// An ended Claude terminal launched with `arguments`, whose conversation
    /// observation recorded with this hint version.
    fn ended_claude(arguments: &[&str], version: u8) -> (Cagents, CardId, TerminalId) {
        let (mut app, card, terminal) = restored_ended_card();
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        session.launch.program = "claude".into();
        session.launch.arguments = arguments.iter().map(|arg| (*arg).into()).collect();
        session.resume_hint =
            Some(serde_json::json!({"version": version, "recipe": session.launch}).to_string());
        transition_terminal_to_relaunchable(session, terminal_exit(0, None));
        (app, card, terminal)
    }

    #[test]
    fn an_ended_agent_offers_what_its_relaunch_will_start() {
        let id = "a1b2c3d4-1111-4111-8111-123456789abc";
        for (arguments, version, expected) in [
            // Cleared away from the conversation its command names.
            (vec!["--resume", id], 2, TerminalRelaunch::Choose),
            (
                vec!["--resume", id, "--unknown"],
                2,
                TerminalRelaunch::NewTerminal,
            ),
            // Still in it, so its command runs again.
            (
                vec!["--resume", id, "--unknown"],
                3,
                TerminalRelaunch::Restart,
            ),
            // A command that names no conversation can't reopen one.
            (vec!["--unknown"], 2, TerminalRelaunch::Restart),
            (vec![], 2, TerminalRelaunch::Restart),
        ] {
            let (app, card, _) = ended_claude(&arguments, version);
            let session = app.completed_terminal(card).unwrap().clone();
            assert_eq!(
                app.terminal_relaunch(card, &session),
                expected,
                "{arguments:?} v{version}"
            );
        }
    }

    /// Signing in never ends in "Claude Code exited" and Restart.
    #[test]
    fn an_ended_sign_in_says_whether_it_worked_and_what_comes_next() {
        for (code, signal, headline, action) in [
            (Some(0), None, "Signed in to Claude", "Done"),
            (
                Some(1),
                None,
                "Signing in to Claude didn't finish",
                "Try signing in again",
            ),
            (
                Some(130),
                Some("Interrupt"),
                "Signing in to Claude didn't finish",
                "Try signing in again",
            ),
        ] {
            let (mut app, card, _) = ended_claude(&["auth", "login"], 3);
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                panic!("terminal fixture");
            };
            session.continuity = TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code,
                    signal: signal.map(str::to_owned),
                    occurred_at_unix_ms: 1,
                },
            };
            let session = app.ended_terminal(card).unwrap().clone();
            assert_eq!(terminal_end_report(&session).headline, headline);
            assert_eq!(app.terminal_relaunch(card, &session).label(), action);
        }
    }

    #[test]
    fn enter_on_an_agent_that_cant_restart_opens_a_new_terminal_beside_it() {
        let (mut app, card, terminal) = ended_claude(
            &[
                "--resume",
                "a1b2c3d4-1111-4111-8111-123456789abc",
                "--unknown",
            ],
            2,
        );
        let before = app.durable.cards.len();
        drop(app.relaunch_from_ended_screen(card));
        assert_eq!(app.durable.cards.len(), before + 1);
        // The ended card stays as it was, final screen and all.
        assert!(matches!(app.cards.get(&card), Some(CardRuntime::Completed)));
        assert!(!app.terminal_start_in_flight(card));
        let CardKind::Terminal(session) = &app.card_state(card).unwrap().kind else {
            panic!("terminal fixture");
        };
        assert_eq!(session.id, terminal);
    }

    /// Whatever the clock that timed the end says: a device's can run ahead of
    /// this computer's, or behind it.
    #[test]
    fn enter_typed_ahead_of_the_end_does_not_relaunch() {
        const HOUR_MS: i64 = 60 * 60 * 1000;
        // Its command can't run again, so relaunching opens a new terminal.
        let arguments = [
            "--resume",
            "a1b2c3d4-1111-4111-8111-123456789abc",
            "--unknown",
        ];
        for clock_off_by in [-HOUR_MS, 0, HOUR_MS] {
            let (mut app, card, terminal) = ended_claude(&arguments, 2);
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                panic!("terminal fixture");
            };
            let mut exit = terminal_exit(0, None);
            exit.occurred_at_unix_ms += clock_off_by;
            transition_terminal_to_relaunchable(session, exit);
            let before = app.durable.cards.len();

            app.terminal_end_seen(card);
            drop(app.relaunch_from_ended_screen(card));
            assert_eq!(app.durable.cards.len(), before, "{clock_off_by}");

            let seen = app.terminal_recovery.ends_seen.get_mut(&terminal).unwrap();
            *seen = seen.checked_sub(ENTER_RELAUNCH_GRACE).unwrap();
            drop(app.relaunch_from_ended_screen(card));
            assert_eq!(app.durable.cards.len(), before + 1, "{clock_off_by}");
        }
    }

    /// The final screen's own report repeats an end this window already has.
    #[test]
    fn an_end_is_first_seen_once() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.workspace.focused().unwrap();
        app.retire_ended_terminal(card, 1, None, false);
        assert_eq!(app.terminal_recovery.ends_seen.len(), 1);
        app.terminal_recovery.ends_seen.clear();
        app.retire_ended_terminal(card, 1, None, false);
        assert!(app.terminal_recovery.ends_seen.is_empty());
    }

    #[test]
    fn a_finished_agents_action_keeps_its_place_whether_or_not_it_opens_the_conversation() {
        let relaunch = |owned: bool| {
            let mut app = super::super::tests::context_inspector_test_app(true);
            let card = app.workspace.focused().unwrap();
            let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
                panic!("terminal fixture");
            };
            let identity = session.id;
            session.launch.program = "codex".into();
            let endpoint = PathBuf::from("/daemon-temporary-root")
                .join(format!("cagents-codex-{identity}"))
                .join("control.sock");
            session.launch.arguments =
                vec!["--remote".into(), format!("unix://{}", endpoint.display())];
            session.owned_codex_listener = owned.then(|| crate::chat::OwnedCodexListener {
                socket: endpoint,
                allocator: HostSessionProof {
                    host_session_id: "allocator".into(),
                    boot_id: "boot".into(),
                    host_incarnation: "previous-host".into(),
                },
            });
            transition_terminal_to_relaunchable(session, terminal_exit(0, None));
            app.set_residency(card, Residency::Hibernated);
            app.cards.insert(card, CardRuntime::Completed);
            let session = app.completed_terminal(card).unwrap().clone();
            assert_eq!(
                app.terminal_relaunch(card, &session) == TerminalRelaunch::OpenConversation,
                owned
            );
            let footer = app.ended_terminal_footer(card, &session, false);
            super::super::dialog_ui::tests::action_geometry(
                footer,
                iced::Size::new(900.0, 200.0),
                &card_control_id(card, "ended.relaunch"),
            )
            .3
        };
        let opens = relaunch(true);
        let resumes = relaunch(false);
        assert!(opens.width > 0.0, "{opens:?}");
        assert_eq!(opens, resumes);
    }

    #[test]
    fn a_plain_command_restarts_where_it_ran() {
        let session = ended("/usr/bin/fish", Some(0), None);
        assert_eq!(
            TerminalRelaunch::Restart.explanation(&session),
            "Run fish again in /work"
        );
        assert_eq!(TerminalRelaunch::Resume.label(), "Resume chat");
    }

    #[test]
    fn a_queued_output_action_cannot_open_a_replacement_transcript() {
        let mut app = super::super::tests::context_inspector_test_app(true);
        let card = app.durable.cards[0].id;
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.continuity = TerminalContinuity::Exited {
            last_exit: crate::model::TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 1,
            },
        };
        session.transcript_path = Some("/fixture/original.log".into());
        let intent = OutputIntent::new(card, session).unwrap();
        session.transcript_path = Some("/fixture/replacement.log".into());
        assert!(app.ended_terminal(card).is_some());
        assert_eq!(intent.clone().open(&mut app).units(), 0);
        let CardKind::Terminal(session) = &mut app.card_state_mut(card).unwrap().kind else {
            unreachable!()
        };
        session.transcript_path = Some(intent.path.clone());
        session.id = TerminalId::new();
        assert_eq!(intent.open(&mut app).units(), 0);
    }
}
