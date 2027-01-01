//! What another agent, cagents or the CLI queued for a conversation's agent,
//! as rows of the queue above its composer. The daemon keeps it and sends it.
//!
//! Every change to an agent's runs reaches the window as an edge of the shared
//! model, which is when the window asks what waits now.

use super::*;
use crate::{
    agent_execution::{Agent, HostedSession},
    chat::waiting_work::{Entry, For, Request, Sender},
    control::ControlError,
    model::TerminalId,
};

/// How much of a sender's name a row says, so that it leaves room for the
/// message.
const NAME_CHARS: usize = 80;

#[derive(Default)]
pub(super) struct Waiting {
    rows: Vec<Row>,
    /// The last question asked. Answers to earlier ones are dropped.
    asked: Option<Arc<()>>,
    /// The rows the daemon was asked to drop and hasn't answered for.
    leaving: HashSet<uuid::Uuid>,
}

impl Waiting {
    pub(super) fn is_leaving(&self, id: uuid::Uuid) -> bool {
        self.leaving.contains(&id)
    }

    pub(super) fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// Whether any of it goes on after the person stops the turn: a stop
    /// withdraws what cagents itself wrote.
    pub(super) fn outlasts_stop(&self) -> bool {
        self.rows.iter().any(|row| !row.by_cagents)
    }
}

#[cfg(test)]
impl Waiting {
    pub(super) fn of(entries: Vec<Entry>) -> Self {
        Self {
            rows: entries.into_iter().map(Row::new).collect(),
            ..Self::default()
        }
    }
}

pub(super) struct Row {
    pub(super) id: uuid::Uuid,
    /// Who sent it and how it begins, on one line.
    pub(super) line: String,
    /// The message, as far as the daemon sent it.
    pub(super) text: String,
    pub(super) waits: For,
    /// Whether the reader's own queued messages go before it.
    pub(super) after_person: bool,
    pub(super) by_cagents: bool,
    pub(super) slots: Option<crate::agent_execution::concurrency::SlotOccupancy>,
}

impl Row {
    fn new(entry: Entry) -> Self {
        let by_cagents = entry.from == Some(Sender::Cagents);
        let name = entry.from.map(|from| match from {
            Sender::Person => "You".to_owned(),
            Sender::Cagents => "cagents".to_owned(),
            Sender::Chat { title: Some(title) } => shortened(title),
            Sender::Chat { title: None } => "Another agent".to_owned(),
        });
        let files = match entry.files {
            0 => None,
            1 => Some("1 file".to_owned()),
            files => Some(format!("{files} files")),
        };
        let mut line = [name, files]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
        let words = prompt::queue_preview(&entry.text);
        if !line.is_empty() && !words.is_empty() {
            line.push_str(": ");
        }
        line.push_str(&words);
        line.truncate(line.floor_char_boundary(prompt::QUEUE_PREVIEW_BYTES));
        Self {
            id: entry.id,
            line,
            text: entry.text,
            waits: entry.waits,
            after_person: entry.after_person,
            by_cagents,
            slots: entry.slots,
        }
    }
}

fn shortened(name: String) -> String {
    let end = name.char_indices().nth(NAME_CHARS).map(|(end, _)| end);
    match end {
        Some(end) => format!("{}…", name[..end].trim_end()),
        None => name,
    }
}

/// What the daemon said waits for the conversation in one pane.
#[derive(Clone)]
pub struct Answer {
    target: Target,
    /// The question it answers.
    asked: Arc<()>,
    entries: Vec<Entry>,
}

/// The conversation `agent` works in, if it isn't a terminal.
pub(in crate::app) fn chat_of(agent: &Agent) -> Option<TerminalId> {
    match &agent.session {
        Some(HostedSession::Chat(session)) => Some(session.id),
        Some(HostedSession::Terminal(_)) | None => None,
    }
}

/// Asks over one connection. A question that fails is answered with nothing:
/// what was read before may have gone since.
fn ask(asked: Vec<(Target, Arc<()>, TerminalId)>) -> Vec<Answer> {
    let mut daemon = match limit_wait::connect() {
        Ok(daemon) => Some(daemon),
        Err(error) => {
            tracing::warn!(%error, "couldn't ask what waits for an agent");
            None
        }
    };
    asked
        .into_iter()
        .map(|(target, asked, chat)| Answer {
            target,
            asked,
            entries: daemon
                .as_mut()
                .map(|daemon| answered(daemon.chat_waiting_work(Request::Read(chat))))
                .unwrap_or_default(),
        })
        .collect()
}

/// What an answer lists: nothing where the question failed, or from a daemon
/// that doesn't know it.
fn answered(answer: Result<Option<Vec<Entry>>, ControlError>) -> Vec<Entry> {
    answer
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "couldn't read what waits for an agent");
            None
        })
        .unwrap_or_default()
}

/// Asks the daemon to drop `id` from what waits for the agent of `chat`. An
/// error is for the person to read.
fn remove(chat: TerminalId, id: uuid::Uuid) -> Result<(), String> {
    let mut daemon =
        limit_wait::connect().map_err(|error| format!("Couldn't remove the message: {error}"))?;
    removed(daemon.chat_waiting_work(Request::Remove { chat, id }))
}

fn removed(answer: Result<Option<Vec<Entry>>, ControlError>) -> Result<(), String> {
    match answer {
        Ok(Some(_)) => Ok(()),
        Ok(None) => {
            tracing::warn!("background service does not support removing waiting work");
            Err(
                "This version of the background service can't remove waiting messages. Update cagents to use this."
                    .into(),
            )
        }
        Err(ControlError::Remote { message, .. }) => Err(message),
        Err(error) => {
            tracing::warn!(%error, "could not remove waiting work");
            Err(format!(
                "cagents didn't say whether it removed the message: {error}"
            ))
        }
    }
}

impl Cagents {
    /// Reads what waits for the agents of `chats`, for each pane connected to
    /// one.
    pub(in crate::app) fn read_waiting_work(
        &mut self,
        chats: &HashSet<TerminalId>,
    ) -> Task<Message> {
        if chats.is_empty() {
            return Task::none();
        }
        let shown: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(runtime.as_ref()),
                _ => None,
            })
            .chain(self.chat_ui.parked.values().map(Box::as_ref))
            .filter(|runtime| runtime.handle().is_some() && chats.contains(&runtime.session.id))
            .map(|runtime| runtime.target)
            .collect();
        let mut asked = Vec::with_capacity(shown.len());
        for target in shown {
            // The shared model is this computer's, and so is the daemon asked.
            if self.card_device(target.card) != crate::device::DeviceKey::Primary {
                continue;
            }
            let Some(runtime) = self.chat_runtime_mut(target) else {
                continue;
            };
            let question = Arc::new(());
            runtime.waiting_work.asked = Some(question.clone());
            asked.push((target, question, runtime.session.id));
        }
        if asked.is_empty() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let answers = tokio::task::spawn_blocking(move || ask(asked))
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "couldn't read what waits for an agent");
                    Vec::new()
                });
            Message::ChatUi(Action::WaitingWorkRead(answers))
        })
    }

    /// [`Self::read_waiting_work`] for every agent, whose edges a new
    /// snapshot of the shared model can stand in for.
    pub(in crate::app) fn read_all_waiting_work(&mut self) -> Task<Message> {
        let chats = self
            .workspace_model
            .agents
            .iter()
            .filter_map(chat_of)
            .collect();
        self.read_waiting_work(&chats)
    }

    /// [`Self::read_waiting_work`] for a pane that has just connected.
    pub(super) fn read_waiting_work_of(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let chat = runtime.session.id;
        if !self
            .workspace_model
            .agents
            .iter()
            .any(|agent| chat_of(agent) == Some(chat))
        {
            return Task::none();
        }
        self.read_waiting_work(&HashSet::from([chat]))
    }

    /// Drops a row for the person, which leaves once the daemon has.
    pub(super) fn remove_waiting_work(&mut self, target: Target, id: uuid::Uuid) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.drop_waiting_message_note();
        // The keyboard goes from its row to the composer, where a second press
        // would send what is written.
        runtime.rest_composer_keys();
        if !runtime.waiting_work.leaving.insert(id) {
            return Task::none();
        }
        let chat = runtime.session.id;
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || remove(chat, id))
                .await
                .unwrap_or_else(|error| Err(format!("Couldn't remove the message: {error}")));
            Message::ChatUi(Action::WaitingWorkRemoved(target, id, result))
        })
    }

    pub(super) fn waiting_work_removed(
        &mut self,
        target: Target,
        id: uuid::Uuid,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let waiting = &mut runtime.waiting_work;
        waiting.leaving.remove(&id);
        match result {
            Ok(()) => waiting.rows.retain(|row| row.id != id),
            Err(why) => runtime.note_waiting_message(why),
        }
        // Also drops the answer to a question asked before this.
        self.read_waiting_work_of(target)
    }

    pub(super) fn waiting_work_read(&mut self, answers: Vec<Answer>) {
        for Answer {
            target,
            asked,
            entries,
        } in answers
        {
            let Some(runtime) = self.chat_runtime_mut(target) else {
                continue;
            };
            let waiting = &mut runtime.waiting_work;
            if waiting
                .asked
                .as_ref()
                .is_some_and(|latest| Arc::ptr_eq(latest, &asked))
            {
                waiting.asked = None;
                waiting.rows = entries.into_iter().map(Row::new).collect();
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
