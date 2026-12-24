//! Stops the chats and terminals of a channel or project being closed, as the
//! app does when it deletes one: without its channel, a session left running
//! shows in no window.
use super::*;
use cagents::{
    agent::ActivityState,
    agent_execution::{
        Operation, Reply,
        directory::{self, Member, Owner, Relation, Sessions, Shown},
    },
    chat,
    model::CardKind,
    terminal_ipc::{ChatCloseOutcome, TerminalCloseResult, capabilities::Capability},
    workspace_model::views::Scope,
};
use std::collections::{HashMap, HashSet};

/// How long one chat may take to stop before the close gives up on it.
const CHAT_STOP_TIMEOUT: Duration = Duration::from_secs(75);
/// How often the sessions are read and stopped again when more start meanwhile.
const ROUNDS: usize = 3;

/// A live session of what is being closed.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Held {
    id: TerminalId,
    surface: &'static str,
    state: &'static str,
    title: String,
    /// Known to be doing nothing that stopping it would cut short.
    #[serde(skip)]
    quiet: bool,
    /// The daemon's own descriptor of a chat, which its close has to name.
    #[serde(skip)]
    chat: Option<chat::Session>,
    /// The terminal a chat was converted from, which goes with it.
    #[serde(skip)]
    source: Option<TerminalId>,
}

impl Held {
    fn end(&self, client: &mut ControlClient) -> Result<(), String> {
        let Some(chat) = &self.chat else {
            return stop_terminal(client, self.id);
        };
        stop_chat(client, chat.clone())?;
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

/// What to do with each live session of what is being closed.
#[derive(Debug, Default)]
pub(super) struct Found {
    pub(super) stop: Vec<Held>,
    /// An automation's unfinished runs. They are the automation's, which shows
    /// each in a new channel when it goes on.
    pub(super) left: Vec<Held>,
    /// The session running this command, which would end before the command.
    own: Vec<Held>,
    /// Chats the calling agent has no command to stop.
    foreign: Vec<Held>,
}

impl Found {
    /// The sessions whose work stopping them would cut short.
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
                    "this command runs in a session of the {kept}, which closing it would stop; run it from outside the {kept}:\n{}",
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
    stopped: Vec<Held>,
    rounds: usize,
}

impl Closing {
    pub(super) fn new(authority: Authority) -> Self {
        Self {
            authority,
            stopped: Vec::new(),
            rounds: 0,
        }
    }

    /// The live sessions shown in the views `closes` picks and in no other,
    /// and those the daemon places there without a pane.
    pub(super) fn find(
        &self,
        client: &mut ControlClient,
        model: &WorkspaceModel,
        closes: impl Fn(&Scope) -> bool,
    ) -> Result<Found, AppError> {
        let sessions = sessions(client, self.authority.clone())?;
        let chats = client.list_chats().map_err(protocol_error)?;
        let terminals = client.list().map_err(protocol_error)?;
        // The person's own shell carries a session's authority as well.
        let agent =
            self.authority.token().is_some() && !client.supports(Capability::PersonStanding);

        let mut shown = HashMap::new();
        let mut elsewhere = HashSet::new();
        for view in &model.views {
            let closing = closes(&view.scope);
            for pane in &view.panes {
                let ids = match &pane.kind {
                    CardKind::Chat(chat) => [
                        Some(chat.id),
                        chat.terminal.as_ref().map(|source| source.id),
                    ],
                    CardKind::Terminal(terminal) => [Some(terminal.id), None],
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
            let held = Held {
                id: chat.id,
                surface: "chat",
                state: state(member),
                title: title(chat.id, cagents::workspace_model::NEW_CHAT),
                quiet: is_quiet(member),
                source,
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
                quiet: is_quiet(member),
                source: None,
                chat: None,
            };
            // The daemon decides which terminals an agent may close.
            found.add(held, member, false);
        }
        Ok(found)
    }

    /// Stops `held` in turn. The first that can't be confirmed stopped ends the
    /// close, so that `kept`, the channel or project, still shows what runs.
    pub(super) fn stop(
        &mut self,
        client: &mut ControlClient,
        held: Vec<Held>,
        kept: &str,
    ) -> Result<(), AppError> {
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
        while let Some(next) = held.next() {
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

    /// `error`, saying what this close had stopped before it.
    pub(super) fn told(&self, mut error: AppError) -> AppError {
        if self.stopped.is_empty() {
            return error;
        }
        error.message.push_str(&self.stopped_lines());
        let details = error.details.get_or_insert_with(|| json!({}));
        if let Value::Object(details) = details {
            details.insert("stopped".into(), json!(self.stopped));
        }
        error
    }

    /// Adds to a finished close what it stopped and what it left running.
    pub(super) fn report(&self, left: &[Held], output: &mut CommandOutput) {
        output.data["stopped"] = json!(self.stopped);
        output.data["left_running"] = json!(left);
        output.human.push_str(&self.stopped_lines());
        if !left.is_empty() {
            output.human.push_str("\nstill running:\n");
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
    let mut closing = Closing::new(authority);
    let closed = empty_channel(client, &mut closing, channel, confirmed).and_then(|left| {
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
    confirmed: bool,
) -> Result<Vec<Held>, AppError> {
    loop {
        let model = client.read_workspace_model().map_err(protocol_error)?;
        let Some(row) = model.channel(channel) else {
            return Ok(Vec::new());
        };
        let found = closing.find(client, &model, |scope| *scope == Scope::Channel(channel))?;
        found.may_stop("channel")?;
        let running = found.running();
        if !running.is_empty() && !confirmed {
            return Err(AppError {
                kind: "confirmation",
                message: format!(
                    "closing channel `{}` stops {} session(s) still running in it; pass --yes to confirm:\n{}",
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
        closing.stop(client, found.stop, "channel")?;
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

/// Whether stopping the session cuts nothing short, as far as the daemon can
/// tell. It can't of a plain shell. A chat out of usage may go on by itself.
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
