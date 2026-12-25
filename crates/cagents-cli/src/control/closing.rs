//! Stops the chats and terminals of a channel or project being closed, as the
//! app does when it deletes one: without its channel, a session left running
//! shows in no window.
use super::*;
use cagents::{
    agent::ActivityState,
    agent_execution::{
        Agent, HostedSession, Operation, Origin, Reply,
        directory::{self, Member, Owner, Relation, Sessions, Shown},
    },
    browser_agent::{self, BrowserControl},
    chat,
    model::{BrowserId, CardKind},
    terminal_ipc::{ChatCloseOutcome, TerminalCloseResult, capabilities::Capability},
    workspace_model::views::Scope,
};
use std::collections::{HashMap, HashSet};

/// How long one chat may take to stop before the close gives up on it.
const CHAT_STOP_TIMEOUT: Duration = Duration::from_secs(75);
/// How often the sessions are read and stopped again when more start meanwhile.
const ROUNDS: usize = 3;

/// A session of what is being closed.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Held {
    id: TerminalId,
    surface: &'static str,
    state: &'static str,
    title: String,
    /// Known to be doing nothing that stopping it would cut short.
    #[serde(skip)]
    quiet: bool,
    /// A chat's descriptor, which its close has to name: the daemon's own, or
    /// the pane's for a chat the daemon doesn't host.
    #[serde(skip)]
    chat: Option<chat::Session>,
    /// Whether the daemon hosts it. One it lost with an earlier daemon has an
    /// open agent, or a provider that may have gone on without the daemon.
    #[serde(skip)]
    hosted: bool,
    /// The terminal a chat was converted from, which goes with it.
    #[serde(skip)]
    source: Option<TerminalId>,
}

impl Held {
    fn end(&self, client: &mut ControlClient) -> Result<(), String> {
        let Some(chat) = &self.chat else {
            return stop_terminal(client, self.id);
        };
        if !self.hosted {
            return client
                .close_retained_chat(chat.clone())
                .map_err(|error| error.reason());
        }
        stop_chat(client, chat.clone())?;
        // A reopened conversation that was given no work leaves its agent open
        // when it closes, for a later reopening to go on with.
        if open_agents(client)
            .map_err(|error| error.reason())?
            .iter()
            .any(|agent| runs_as(agent, chat.id))
        {
            client
                .close_retained_chat(chat.clone())
                .map_err(|error| error.reason())?;
        }
        // The chat's close normally ends this too.
        let Some(source) = self.source else {
            return Ok(());
        };
        let remains = client
            .list()
            .map_err(|error| error.reason())?
            .iter()
            .any(|terminal| terminal.session.id == source && runs(&terminal.session));
        if remains {
            stop_terminal(client, source)
        } else {
            Ok(())
        }
    }

    fn name(&self) -> String {
        format!(
            "{}\t{}\t{}",
            self.id,
            self.surface,
            format::plain(&self.title)
        )
    }
}

/// One line for each session, with what it is doing.
pub(super) fn lines(held: &[Held]) -> String {
    held.iter()
        .map(|held| {
            format!(
                "{}\t{}\t{}\t{}",
                held.id,
                held.surface,
                held.state,
                format::plain(&held.title)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A browser page shown in what is being closed.
#[derive(Debug)]
struct Page {
    id: BrowserId,
    title: String,
}

/// What to do with each session of what is being closed.
#[derive(Debug, Default)]
pub(super) struct Found {
    pub(super) stop: Vec<Held>,
    /// An automation's unfinished runs, and its chats the daemon doesn't host,
    /// whose runs may be. They are the automation's, which shows each in a new
    /// channel when it goes on.
    pub(super) left: Vec<Held>,
    /// The session running this command, which would end before the command.
    own: Vec<Held>,
    /// Chats the calling agent has no command to stop.
    foreign: Vec<Held>,
    /// Pages the calling agent controls. They close before any session stops:
    /// a page is the person's once the session that opened it has ended.
    pages: Vec<Page>,
    /// Pages the calling agent may not close. The daemon keeps a channel that
    /// shows one from it.
    foreign_pages: Vec<Page>,
}

impl Found {
    /// The sessions that stopping could cut short or that can't be opened
    /// again, which the person has to be asked about.
    pub(super) fn running(&self) -> Vec<Held> {
        self.stop
            .iter()
            .filter(|held| !held.quiet)
            .cloned()
            .collect()
    }

    /// Refuses the whole close of `kept`, the channel or project, before it
    /// stops anything when it holds a session this caller can't stop.
    pub(super) fn may_stop(&self, kept: &str) -> Result<(), AppError> {
        if !self.own.is_empty() {
            return Err(AppError {
                kind: "own_session",
                message: format!(
                    "this command runs in a session of the {kept}, which closing it would stop; run it from outside the {kept}, or close the {kept} in the app:\n{}",
                    lines(&self.own)
                ),
                details: Some(json!({ "sessions": self.own })),
            });
        }
        if !self.foreign.is_empty() {
            return Err(AppError {
                kind: "permission_denied",
                message: format!(
                    "the {kept} holds chats that aren't yours to stop, so it was kept; ask the person to close it:\n{}",
                    lines(&self.foreign)
                ),
                details: Some(json!({ "sessions": self.foreign })),
            });
        }
        if !self.foreign_pages.is_empty() {
            let titles = self
                .foreign_pages
                .iter()
                .map(|page| format::plain(&page.title))
                .collect::<Vec<_>>();
            return Err(AppError {
                kind: "permission_denied",
                message: format!(
                    "the {kept} shows browser pages that aren't yours to close, so it was kept; ask the person to close it:\n{}",
                    titles.join("\n")
                ),
                details: Some(json!({ "pages": titles })),
            });
        }
        Ok(())
    }

    fn add(&mut self, held: Held, member: Option<&Member>, foreign: bool) {
        let automations = member.is_some_and(|member| {
            unfinished_run(member)
                && member
                    .session
                    .delegation
                    .as_ref()
                    .is_some_and(|delegation| matches!(delegation.owner, Owner::Automation(_)))
        });
        let kind = if automations {
            &mut self.left
        } else if member.is_some_and(|member| member.session.relation == Relation::Myself) {
            &mut self.own
        } else if foreign {
            &mut self.foreign
        } else {
            &mut self.stop
        };
        kind.push(held);
    }
}

/// One close, and what it stopped so far.
pub(super) struct Closing {
    authority: Authority,
    /// Whether the caller agreed to stop what still runs.
    confirmed: bool,
    stopped: Vec<Held>,
    /// Titles of the agent's own pages closed so far.
    closed_pages: Vec<String>,
    rounds: usize,
}

impl Closing {
    pub(super) fn new(authority: Authority, confirmed: bool) -> Self {
        Self {
            authority,
            confirmed,
            stopped: Vec::new(),
            closed_pages: Vec::new(),
            rounds: 0,
        }
    }

    /// The sessions shown in the views `closes` picks and in no other, those
    /// the daemon places there without a pane, and the pages shown there.
    pub(super) fn find(
        &self,
        client: &mut ControlClient,
        model: &WorkspaceModel,
        closes: impl Fn(&Scope) -> bool,
    ) -> Result<Found, AppError> {
        // The daemon answers these two reads only for those who may also delete
        // a channel: an agent with limited approvals, or on a linked computer,
        // is refused here, before anything stopped.
        let sessions = sessions(client, self.authority.clone())?;
        let chats = client.list_chats().map_err(protocol_error)?;
        let terminals = client.list().map_err(protocol_error)?;
        // The person's own shell carries a session's authority as well.
        let agent =
            self.authority.token().is_some() && !client.supports(Capability::PersonStanding);

        let mut shown = HashMap::new();
        let mut elsewhere = HashSet::new();
        let mut saved = Vec::new();
        let mut pages = Vec::new();
        for view in &model.views {
            let closing = closes(&view.scope);
            for pane in &view.panes {
                let ids = match &pane.kind {
                    CardKind::Chat(chat) => {
                        if closing {
                            saved.push(chat);
                        }
                        [
                            Some(chat.id),
                            chat.terminal.as_ref().map(|source| source.id),
                        ]
                    }
                    CardKind::Terminal(terminal) => [Some(terminal.id), None],
                    CardKind::Browser(page) => {
                        if closing {
                            pages.push(Page {
                                id: page.id,
                                title: pane.shown_title().to_owned(),
                            });
                        }
                        continue;
                    }
                    _ => continue,
                };
                for id in ids.into_iter().flatten() {
                    if closing {
                        shown.insert(id, pane.shown_title());
                    } else {
                        elsewhere.insert(id);
                    }
                }
            }
        }
        let members: HashMap<TerminalId, &Member> = sessions
            .caller
            .iter()
            .chain(&sessions.sessions)
            .map(|member| (member.session.id, member))
            .collect();
        let held_here = |id: TerminalId| {
            !elsewhere.contains(&id)
                && !self.stopped.iter().any(|held| held.id == id)
                && (shown.contains_key(&id)
                    || members
                        .get(&id)
                        .and_then(|member| member.session.view_scope.as_ref())
                        .is_some_and(&closes))
        };
        let title = |id: TerminalId, otherwise: &str| {
            shown
                .get(&id)
                .copied()
                .or_else(|| members.get(&id)?.session.title.as_deref())
                .unwrap_or(otherwise)
                .to_owned()
        };

        let mut found = Found::default();
        if agent && !pages.is_empty() {
            let controlled = controlled_pages(client)?;
            (found.pages, found.foreign_pages) = pages
                .into_iter()
                .partition(|page| controlled.contains(&page.id));
        }
        let mut hosted = chats.iter().map(|chat| chat.id).collect::<HashSet<_>>();
        let mut sources = HashSet::new();
        for chat in chats {
            if !held_here(chat.id) {
                continue;
            }
            let source = chat
                .terminal
                .as_ref()
                .map(|source| source.id)
                .filter(|source| !elsewhere.contains(source));
            sources.extend(source);
            let member = members.get(&chat.id).copied();
            let foreign =
                agent && member.is_none_or(|member| member.session.relation != Relation::Child);
            let with_terminal = source.is_some_and(|source| {
                terminals
                    .iter()
                    .any(|terminal| terminal.session.id == source && runs(&terminal.session))
            });
            let held = Held {
                id: chat.id,
                surface: if with_terminal {
                    "chat and its terminal"
                } else {
                    "chat"
                },
                state: state(member),
                title: title(chat.id, cagents::workspace_model::NEW_CHAT),
                quiet: is_quiet(member) && !with_terminal,
                source,
                hosted: true,
                chat: Some(chat),
            };
            found.add(held, member, foreign);
        }
        for terminal in terminals {
            let session = &terminal.session;
            if !runs(session) || sources.contains(&session.id) || !held_here(session.id) {
                continue;
            }
            let member = members.get(&session.id).copied();
            let held = Held {
                id: session.id,
                surface: "terminal",
                state: state(member),
                title: title(
                    session.id,
                    terminal.title.as_deref().unwrap_or(&session.launch.program),
                ),
                // Closing it can't be undone, and what an idle agent started
                // may still run in it.
                quiet: false,
                source: None,
                hosted: true,
                chat: None,
            };
            // The daemon decides which terminals an agent may close.
            found.add(held, member, false);
        }

        // Chats an earlier daemon left behind. Each is taken once, however
        // many panes show it.
        saved.retain(|chat| held_here(chat.id) && hosted.insert(chat.id));
        if saved.is_empty() {
            return Ok(found);
        }
        let mine = sessions.caller.as_ref().map(|caller| Origin::Child {
            parent: caller.session.lineage,
        });
        let agents = open_agents(client).map_err(protocol_error)?;
        for chat in saved {
            let owner = agents.iter().find(|agent| runs_as(agent, chat.id));
            if owner.is_none() && !may_have_outlived_daemon(chat) {
                continue;
            }
            let held = Held {
                id: chat.id,
                surface: "chat",
                state: "not connected",
                title: title(chat.id, cagents::workspace_model::NEW_CHAT),
                quiet: false,
                source: None,
                hosted: false,
                chat: Some(chat.clone()),
            };
            let kind =
                if owner.is_some_and(|owner| matches!(owner.origin, Origin::Automation { .. })) {
                    &mut found.left
                } else if agent && owner.is_none_or(|owner| Some(&owner.origin) != mine.as_ref()) {
                    &mut found.foreign
                } else {
                    &mut found.stop
                };
            kind.push(held);
        }
        Ok(found)
    }

    /// Stops what was `found` to stop, in turn. The first that can't be
    /// confirmed stopped ends the close, so that `kept`, the channel or
    /// project, still shows what runs.
    pub(super) fn stop(
        &mut self,
        client: &mut ControlClient,
        found: Found,
        kept: &str,
    ) -> Result<(), AppError> {
        let Found {
            stop: held, pages, ..
        } = found;
        if self.rounds == ROUNDS {
            return Err(AppError {
                kind: "conflict",
                message: format!(
                    "chats or terminals keep starting in the {kept}, so it was kept; still running:\n{}",
                    lines(&held)
                ),
                details: Some(json!({ "sessions": held })),
            });
        }
        self.rounds += 1;
        let mut held = held.into_iter();
        let mut pages = Some(pages);
        while let Some(next) = held.next() {
            if !self.confirmed {
                let waiting = std::iter::once(&next).chain(held.as_slice());
                self.still_quiet(client, waiting, kept)?;
            }
            if let Some(pages) = pages.take() {
                self.close_pages(client, pages)?;
            }
            if let Err(reason) = next.end(client) {
                let title = format::plain(&next.title);
                let remaining = std::iter::once(next).chain(held).collect::<Vec<_>>();
                return Err(AppError {
                    kind: "stop_failed",
                    message: format!(
                        "could not confirm that `{title}` stopped, so the {kept} was kept: {reason}\nnot stopped:\n{}",
                        lines(&remaining)
                    ),
                    details: Some(json!({ "sessions": remaining })),
                });
            }
            self.stopped.push(next);
        }
        Ok(())
    }

    /// Refuses to go on when one of `held`, each quiet when it was found, has
    /// started work since: nobody agreed to stop that.
    fn still_quiet<'a>(
        &self,
        client: &mut ControlClient,
        held: impl Iterator<Item = &'a Held>,
        kept: &str,
    ) -> Result<(), AppError> {
        let now = sessions(client, self.authority.clone())?;
        let started = held
            .filter_map(|held| {
                let member = now
                    .sessions
                    .iter()
                    .find(|member| member.session.id == held.id)?;
                (!is_quiet(Some(member))).then(|| Held {
                    state: state(Some(member)),
                    ..held.clone()
                })
            })
            .collect::<Vec<_>>();
        if started.is_empty() {
            return Ok(());
        }
        Err(AppError {
            kind: "confirmation",
            message: format!(
                "work started in the {kept} while it was closing, so it was kept; pass --yes to stop that too:\n{}",
                lines(&started)
            ),
            details: Some(json!({ "sessions": started })),
        })
    }

    fn close_pages(
        &mut self,
        client: &mut ControlClient,
        pages: Vec<Page>,
    ) -> Result<(), AppError> {
        for page in pages {
            // Like `browser close`, this may wait for the person to allow it.
            match client
                .browser_awaiting_approval(browser_agent::Request::Close { browser: page.id })
            {
                Ok(_) => self.closed_pages.push(page.title),
                // Someone else closed it first.
                Err(ControlError::Remote { message, .. })
                    if browser_agent::refusals::kind(&message) == Some("not_found") => {}
                Err(error) => return Err(protocol_error(error)),
            }
        }
        Ok(())
    }

    /// `error`, saying what this close had stopped and closed before it.
    pub(super) fn told(&self, mut error: AppError) -> AppError {
        if self.stopped.is_empty() && self.closed_pages.is_empty() {
            return error;
        }
        error.message.push_str(&self.stopped_lines());
        if !self.closed_pages.is_empty() {
            let titles = self.closed_pages.iter().map(|title| format::plain(title));
            error.message.push_str("\nclosed pages:\n");
            error
                .message
                .push_str(&titles.collect::<Vec<_>>().join("\n"));
        }
        let details = error.details.get_or_insert_with(|| json!({}));
        if let Value::Object(details) = details {
            details.insert("stopped".into(), json!(self.stopped));
            details.insert("closed_pages".into(), json!(self.closed_pages));
        }
        error
    }

    /// Adds to a finished close what it stopped and what it left running.
    pub(super) fn report(&self, left: &[Held], output: &mut CommandOutput) {
        output.data["stopped"] = json!(self.stopped);
        output.data["left_running"] = json!(left);
        output.human.push_str(&self.stopped_lines());
        if !left.is_empty() {
            output.human.push_str("\nleft to their automations:\n");
            output.human.push_str(&lines(left));
        }
    }

    fn stopped_lines(&self) -> String {
        if self.stopped.is_empty() {
            return String::new();
        }
        let again = if self.stopped.iter().any(|held| held.chat.is_some()) {
            "stopped (open a chat again from Resume chat in the app)"
        } else {
            "stopped"
        };
        let names = self.stopped.iter().map(Held::name).collect::<Vec<_>>();
        format!("\n{again}:\n{}", names.join("\n"))
    }
}

/// Stops what still runs in a channel, then deletes the channel.
///
/// Work under way is stopped only once `confirmed`, and the channel goes only
/// after everything in it was seen to stop: it is where a person finds the
/// rest. The sessions are read again after each round of stops, since another
/// window can start one meanwhile.
pub(super) fn close_channel(
    client: &mut ControlClient,
    authority: Authority,
    channel: ChannelId,
    confirmed: bool,
) -> Result<CommandOutput, AppError> {
    let mut closing = Closing::new(authority, confirmed);
    let closed = empty_channel(client, &mut closing, channel).and_then(|left| {
        client
            .edit_workspace_model(ModelEdit::DeleteChannel { id: channel })
            .map_err(protocol_error)?;
        Ok(left)
    });
    let left = closed.map_err(|error| closing.told(error))?;
    let mut output = CommandOutput {
        command: "channel.close",
        data: json!({ "channel_id": channel, "closed": true }),
        human: format!("closed {channel}"),
    };
    closing.report(&left, &mut output);
    Ok(output)
}

/// Stops the sessions of `channel` and returns those left to go on.
fn empty_channel(
    client: &mut ControlClient,
    closing: &mut Closing,
    channel: ChannelId,
) -> Result<Vec<Held>, AppError> {
    loop {
        let model = client.read_workspace_model().map_err(protocol_error)?;
        let Some(row) = model.channel(channel) else {
            return Ok(Vec::new());
        };
        let found = closing.find(client, &model, |scope| *scope == Scope::Channel(channel))?;
        found.may_stop("channel")?;
        let running = found.running();
        if !running.is_empty() && !closing.confirmed {
            return Err(AppError {
                kind: "confirmation",
                message: format!(
                    "closing channel `{}` stops {} session(s) that may still be running in it; pass --yes to confirm:\n{}",
                    format::plain(&row.title),
                    running.len(),
                    lines(&running)
                ),
                details: Some(json!({ "sessions": running })),
            });
        }
        if found.stop.is_empty() {
            return Ok(found.left);
        }
        closing.stop(client, found, "channel")?;
    }
}

/// Every session the daemon hosts, and how each relates to the caller.
fn sessions(client: &mut ControlClient, authority: Authority) -> Result<Sessions, AppError> {
    let operation = Operation::Context {
        scope: directory::Scope::All,
        standing: false,
    };
    match client.agent(authority, operation).map_err(protocol_error)? {
        Reply::Context(context) => Ok(context.into_sessions()),
        _ => Err(AppError::new(
            "sessions",
            "Unexpected reply from the background service",
        )),
    }
}

/// The browser pages the calling agent may close.
fn controlled_pages(client: &mut ControlClient) -> Result<HashSet<BrowserId>, AppError> {
    match client
        .browser(browser_agent::Request::List)
        .map_err(protocol_error)?
    {
        browser_agent::Reply::Listed(pages) => Ok(pages
            .into_iter()
            .filter(|page| page.control == BrowserControl::Agent)
            .map(|page| page.browser)
            .collect()),
        _ => Err(AppError::new(
            "browsers",
            "Unexpected reply from the background service",
        )),
    }
}

/// Every agent that wasn't closed, whether or not the daemon hosts it.
fn open_agents(client: &mut ControlClient) -> Result<Vec<Agent>, ControlError> {
    let (_, mut agents) = client.read_workspace_agents()?;
    agents.retain(|agent| !agent.closed);
    Ok(agents)
}

/// Whether `agent` runs as the conversation `chat`.
fn runs_as(agent: &Agent, chat: TerminalId) -> bool {
    matches!(&agent.session, Some(HostedSession::Chat(bound)) if bound.id == chat)
}

/// Whether the provider of a chat the daemon doesn't host may still run.
fn may_have_outlived_daemon(chat: &chat::Session) -> bool {
    chat.owned_codex_listener.is_some() || chat.native_continuity.retains_provider()
}

/// Whether a listed terminal still has a process, or one that may be running.
fn runs(session: &TerminalSession) -> bool {
    !matches!(
        session.continuity,
        TerminalContinuity::Exited { .. }
            | TerminalContinuity::RelaunchAvailable {
                last_exit: Some(_),
                ..
            }
    )
}

fn unfinished_run(member: &Member) -> bool {
    member
        .session
        .delegation
        .as_ref()
        .and_then(|delegation| delegation.run_state)
        .is_some_and(|state| !state.is_terminal())
}

/// Whether stopping the chat cuts nothing short, as far as the daemon can
/// tell. A chat out of usage may go on by itself.
fn is_quiet(member: Option<&Member>) -> bool {
    member.is_some_and(|member| {
        !unfinished_run(member)
            && matches!(
                member.shown(),
                Some(Shown::Exited | Shown::Reported(ActivityState::Idle))
            )
    })
}

fn state(member: Option<&Member>) -> &'static str {
    match member.and_then(Member::state_label) {
        Some("idle") if member.is_some_and(unfinished_run) => "run not finished",
        Some(state) => state,
        None => "running",
    }
}

/// Stops a chat through the daemon's close journal, as closing its pane does.
fn stop_chat(client: &mut ControlClient, chat: chat::Session) -> Result<(), String> {
    let receipt = uuid::Uuid::new_v4();
    client
        .begin_chat_close(receipt, chat)
        .map_err(|error| error.reason())?;
    let deadline = Instant::now() + CHAT_STOP_TIMEOUT;
    loop {
        // The daemon holds each read until the close ends or a short wait passes.
        match client
            .read_chat_close(receipt)
            .map_err(|error| error.reason())?
        {
            ChatCloseOutcome::Finished(result) => {
                if let Err(error) = client.acknowledge_chat_close(receipt) {
                    tracing::debug!(%error, "could not acknowledge a chat close");
                }
                return result;
            }
            ChatCloseOutcome::Pending if Instant::now() < deadline => {}
            ChatCloseOutcome::Pending => return Err("it is still stopping".into()),
            ChatCloseOutcome::Missing => {
                return Err("the background service did not record the close".into());
            }
        }
    }
}

fn stop_terminal(client: &mut ControlClient, terminal: TerminalId) -> Result<(), String> {
    match client.close_terminal_checked(terminal, true) {
        Ok(TerminalCloseResult::Closed)
        | Err(ControlError::Remote {
            code: ProtocolErrorCode::TerminalNotFound,
            ..
        }) => Ok(()),
        Ok(TerminalCloseResult::Active) => Err("it is still running".into()),
        Ok(
            TerminalCloseResult::Unknown(reason) | TerminalCloseResult::Unconfirmed { reason, .. },
        ) => Err(reason),
        Err(error) => Err(error.reason()),
    }
}

#[cfg(test)]
pub(super) mod tests;
