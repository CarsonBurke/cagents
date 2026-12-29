//! Logical message Copy reads canonical source pages off the UI thread.
use super::*;
use cagents_ui_transcript::chat_ui::text_copy::compatible;
#[cfg(test)]
pub(super) use cagents_ui_transcript::chat_ui::text_copy::isolated_context;
pub(super) use cagents_ui_transcript::chat_ui::text_copy::{
    CopyState, Intent, invalidate, write_shared_literal,
};

pub(super) const UNAVAILABLE: &str = chat::TEXT_COPY_UNAVAILABLE;

/// A details copy whose diagnostic changed between the click and the read.
const DETAILS_CHANGED: &str = "These details changed while copying. Copy them again.";

/// How long a copy's control shows that it copied. Tests let it lapse at
/// once, so a copy's task settles as soon as its work does.
const COPIED_FOR: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_millis(1500)
};
/// How long it shows why it didn't: long enough to read the sentence.
const REFUSED_FOR: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(6)
};

/// The copy control a copy answers at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CopyKey {
    /// An item's own Copy, in the row under it.
    #[cfg(test)]
    Item(String),
    /// The Copy on one block of a step: its input, its output or a change.
    #[cfg(test)]
    Block(String, CopyPart),
    Row(RowTarget, CopyPart),
    /// A failure card's Copy details.
    Failure(String),
    /// A `/btw` side question card's Copy answer.
    SideAnswer(String),
}

impl CopyKey {
    /// The control a copy of item `id`, or of its `part`, was made from.
    #[cfg(test)]
    pub(super) fn of(id: String, part: Option<&CopyPart>) -> Self {
        match part {
            None | Some(CopyPart::Text) => Self::Item(id),
            Some(part) => Self::Block(id, part.clone()),
        }
    }

    /// Whether this is the control for item `id`, or for its `part`.
    #[cfg(test)]
    pub(super) fn is(&self, id: &str, part: Option<&CopyPart>) -> bool {
        match (self, part) {
            (Self::Item(item), None | Some(CopyPart::Text)) => item == id,
            (Self::Block(item, block), Some(part)) => item == id && block == part,
            (Self::Row(row, copied), part) => {
                row.id == id && copied == part.unwrap_or(&CopyPart::Text)
            }
            _ => false,
        }
    }

    fn owns_item(&self, runtime: &Runtime, item: &chat::Item) -> bool {
        match self {
            Self::Row(row, _) => {
                #[cfg(test)]
                if row.test_by_id {
                    return row.id == item.id;
                }
                runtime.owns_row(row, item)
            }
            #[cfg(test)]
            Self::Item(id) | Self::Block(id, _) => {
                id == &item.id && !runtime.colliding_row_ids.contains(id)
            }
            Self::Failure(_) | Self::SideAnswer(_) => false,
        }
    }
}

/// What the last copy said at the control it was made from: that it copied,
/// or why it didn't. A copy is the reader's own action, so its outcome is told
/// there for a moment and is never the conversation's state.
#[derive(Debug, Clone)]
pub(super) struct CopyFeedback {
    pub(super) key: CopyKey,
    /// Why it didn't copy, or `None` once it did.
    pub(super) refusal: Option<Arc<str>>,
    pub(super) at: Instant,
}

impl Runtime {
    /// Says at `key` that its copy went through, or with `refusal` why it
    /// didn't, until a later copy says something else or the moment passes.
    pub(super) fn tell_copy(&mut self, key: CopyKey, refusal: Option<String>) -> Task<Message> {
        let at = Instant::now();
        let shown = if refusal.is_some() {
            REFUSED_FOR
        } else {
            COPIED_FOR
        };
        self.copy_feedback = Some(CopyFeedback {
            key,
            refusal: refusal.map(Arc::from),
            at,
        });
        let target = self.target;
        cosmic::task::future(async move {
            tokio::time::sleep(shown).await;
            Message::ChatUi(Action::ClearCopied(target, at))
        })
    }

    /// What the Copy for item `id`, or for its `part`, shows.
    #[cfg(test)]
    pub(super) fn copy_state(&self, id: &str, part: Option<&CopyPart>) -> CopyState {
        self.copy_state_where(|key| key.is(id, part))
    }

    pub(super) fn row_copy_state(&self, item: &chat::Item, part: Option<&CopyPart>) -> CopyState {
        self.copy_state_where(|key| {
            key.owns_item(self, item)
                && match key {
                    CopyKey::Row(_, copied) => copied == part.unwrap_or(&CopyPart::Text),
                    #[cfg(test)]
                    CopyKey::Item(_) | CopyKey::Block(..) => key.is(&item.id, part),
                    CopyKey::Failure(_) | CopyKey::SideAnswer(_) => false,
                }
        })
    }

    pub(super) fn row_copy_feedback(&self, item: &chat::Item) -> Option<&CopyFeedback> {
        self.copy_feedback
            .as_ref()
            .filter(|feedback| feedback.key.owns_item(self, item))
    }

    /// What failure `key`'s Copy details shows.
    pub(super) fn details_copy_state(&self, key: &str) -> CopyState {
        self.copy_state_where(
            |copied| matches!(copied, CopyKey::Failure(failure) if failure == key),
        )
    }

    fn copy_state_where(&self, at: impl Fn(&CopyKey) -> bool) -> CopyState {
        match &self.copy_feedback {
            Some(feedback) if at(&feedback.key) => match &feedback.refusal {
                Some(refusal) => CopyState::Refused(refusal.clone()),
                None => CopyState::Copied,
            },
            _ => CopyState::Ready,
        }
    }
}

#[derive(Clone)]
pub struct Request {
    intent: Intent,
    handle: Arc<ClientHandle>,
    source: chat::TextCopySource,
    conversation_revision: u64,
    /// The part of a step this copies, or `None` for a whole message.
    part: Option<CopyPart>,
    /// What the clipboard holds ahead of the source's text, such as the
    /// command a step's whole copy starts with.
    prefix: String,
    /// Whether this already read the item again after its text changed.
    retried: bool,
}

#[derive(Clone)]
pub struct FailureRequest {
    intent: Intent,
    handle: Arc<ClientHandle>,
    scope: Option<String>,
    plan: failure::CopyPlan,
}

#[cfg(test)]
impl FailureRequest {
    pub(super) fn for_test(
        handle: Arc<ClientHandle>,
        scope: Option<String>,
        plan: failure::CopyPlan,
    ) -> Self {
        Self {
            intent: Intent::begin(),
            handle,
            scope,
            plan,
        }
    }
}

/// The item of `snapshot` whose whole text `source` copies. Its text may
/// have grown since `source` was captured.
fn item_with_source<'a>(
    snapshot: &'a Snapshot,
    source: &chat::TextCopySource,
) -> Option<&'a chat::Item> {
    let (items, sources) = match &source.scope {
        chat::TextCopyScope::Conversation => {
            (&snapshot.items, &snapshot.text_copy_sources.conversation)
        }
        chat::TextCopyScope::Subagent { id } => (
            &snapshot
                .subagents
                .iter()
                .find(|agent| agent.id == *id)?
                .items,
            snapshot.text_copy_sources.children.get(id)?,
        ),
    };
    let index = sources.iter().position(|candidate| {
        candidate
            .as_ref()
            .is_some_and(|current| compatible(source, current))
    })?;
    items.get(index).map(AsRef::as_ref)
}

impl Request {
    fn read(self, target: Target, row: RowTarget) -> Task<Message> {
        let handle = self.handle.clone();
        let source = self.source.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || handle.copy_text(source))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::MessageCopied(target, row, Box::new(self), result))
        })
    }

    /// This copy of item `id` again, from what `snapshot` now holds for it,
    /// or `None` once the item or its whole text is gone.
    fn reread(&self, snapshot: &Snapshot, id: &str) -> Option<Self> {
        let (items, sources, index) = match &self.source.scope {
            // The store keeps a conversation item's cache and token when it
            // rewrites the item. Its ID is no key: a long message's parts and
            // a provider item can share one.
            chat::TextCopyScope::Conversation => {
                let sources = &snapshot.text_copy_sources.conversation;
                let index = sources.iter().position(|source| {
                    source.as_ref().is_some_and(|source| {
                        source.cache == self.source.cache && source.token == self.source.token
                    })
                })?;
                (&snapshot.items, sources, index)
            }
            // A rewritten child item gets a new source, so it is found by ID.
            chat::TextCopyScope::Subagent { id: child } => {
                let items = &snapshot
                    .subagents
                    .iter()
                    .find(|agent| agent.id == *child)?
                    .items;
                let index = items.iter().position(|item| item.id == id)?;
                (
                    items,
                    snapshot.text_copy_sources.children.get(child)?,
                    index,
                )
            }
        };
        let source = sources
            .get(index)?
            .clone()
            .filter(|source| source.scope == self.source.scope)?;
        let prefix = match &self.part {
            Some(part) => step_copy_prefix(part, &items.get(index)?.content)?,
            None => String::new(),
        };
        Some(Self {
            source,
            conversation_revision: snapshot.text_copy_sources.conversation_revision,
            prefix,
            retried: true,
            ..self.clone()
        })
    }

    /// Whether `snapshot` names this copy's sources without the items they are
    /// for, as a chat that was hidden does until its transcript is read again.
    fn awaits_items(&self, snapshot: &Snapshot) -> bool {
        let sources = &snapshot.text_copy_sources;
        match &self.source.scope {
            chat::TextCopyScope::Conversation => {
                snapshot.items.is_empty() && !sources.conversation.is_empty()
            }
            chat::TextCopyScope::Subagent { id } => {
                snapshot
                    .subagents
                    .iter()
                    .any(|agent| agent.id == *id && agent.items.is_empty())
                    && sources
                        .children
                        .get(id)
                        .is_some_and(|sources| !sources.is_empty())
            }
        }
    }

    fn snapshot_is_current(&self, snapshot: &Snapshot) -> bool {
        match &self.source.scope {
            // Paging and verified appends do not revoke the captured prefix.
            chat::TextCopyScope::Conversation => {
                snapshot.text_copy_sources.conversation_revision == self.conversation_revision
            }
            // Child authority belongs to its bounded resident items.
            chat::TextCopyScope::Subagent { id } => snapshot
                .text_copy_sources
                .children
                .get(id)
                .is_some_and(|sources| {
                    sources
                        .iter()
                        .flatten()
                        .any(|source| compatible(&self.source, source))
                }),
        }
    }
}

#[cfg(test)]
impl Request {
    pub(super) fn for_test(handle: Arc<ClientHandle>, source: chat::TextCopySource) -> Self {
        let conversation_revision = handle.snapshot().text_copy_sources.conversation_revision;
        Self {
            intent: Intent::begin(),
            handle,
            source,
            conversation_revision,
            part: None,
            prefix: String::new(),
            retried: false,
        }
    }
    /// The same request as the copy of a step's `part`, with the prefix
    /// that part puts ahead of its source.
    pub(super) fn for_step(mut self, part: CopyPart, prefix: &str) -> Self {
        self.part = Some(part);
        self.prefix = prefix.into();
        self
    }
}

impl Runtime {
    pub(super) fn message_copy_source(&self, item: &chat::Item) -> Option<chat::TextCopySource> {
        let (items, sources) = match self.selected_subagent.as_deref() {
            Some(child) => (
                &self
                    .snapshot
                    .subagents
                    .iter()
                    .find(|agent| agent.id == child)?
                    .items,
                self.snapshot.text_copy_sources.children.get(child)?,
            ),
            None => (
                &self.snapshot.items,
                &self.snapshot.text_copy_sources.conversation,
            ),
        };
        let index = items
            .iter()
            .position(|candidate| std::ptr::eq(candidate.as_ref(), item))?;
        sources
            .get(index)?
            .clone()
            .filter(|source| match &source.scope {
                chat::TextCopyScope::Conversation => self.selected_subagent.is_none(),
                chat::TextCopyScope::Subagent { id } => self.selected_subagent.as_ref() == Some(id),
            })
    }
    /// The source of a step's whole output when its row shows only an
    /// excerpt of it, which the store does for a long output. An output too
    /// large for the clipboard has none: its Copy, and the note beneath it,
    /// are about the excerpt it shows.
    pub(super) fn excerpted_output_source(
        &self,
        item: &chat::Item,
    ) -> Option<chat::TextCopySource> {
        let output = match &item.content {
            ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => output,
            _ => return None,
        };
        self.message_copy_source(item).filter(|source| {
            source.bytes > output.len() as u64 && source.bytes <= chat::TEXT_COPY_LIMIT_BYTES as u64
        })
    }
    fn contains_copy_source(&self, captured: &chat::TextCopySource) -> bool {
        let sources = match (&captured.scope, self.selected_subagent.as_deref()) {
            (chat::TextCopyScope::Conversation, None) => {
                Some(&self.snapshot.text_copy_sources.conversation)
            }
            (chat::TextCopyScope::Subagent { id }, Some(selected)) if id == selected => {
                self.snapshot.text_copy_sources.children.get(id)
            }
            _ => None,
        };
        sources.is_some_and(|sources| {
            sources
                .iter()
                .flatten()
                .any(|current| compatible(captured, current))
        })
    }
}

impl Cagents {
    pub(super) fn start_failure_copy(&mut self, target: Target, key: String) -> Task<Message> {
        let intent = Intent::begin();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let plan = match runtime.failure_copy_plan(&key) {
            Ok(Some(plan)) => plan,
            Ok(None) => return Task::none(),
            Err(error) => return runtime.tell_copy(CopyKey::Failure(key), Some(error)),
        };
        let Some(handle) = runtime.reader().cloned() else {
            return runtime.tell_copy(
                CopyKey::Failure(key),
                Some("Original diagnostic unavailable: reconnect this chat before copying".into()),
            );
        };
        let request = FailureRequest {
            intent: intent.clone(),
            handle: handle.clone(),
            scope: runtime.selected_subagent.clone(),
            plan: plan.clone(),
        };
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || plan.read(&handle, || intent.is_current()))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
            Message::ChatUi(Action::FailureCopied(target, key, request, result))
        })
    }

    pub(super) fn finish_failure_copy(
        &mut self,
        target: Target,
        key: String,
        request: FailureRequest,
        result: Result<String, String>,
    ) -> Task<Message> {
        if !request.intent.is_current() || self.workspace.focused() != Some(target.card) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.selected_subagent != request.scope
            || !runtime
                .reader()
                .is_some_and(|handle| Arc::ptr_eq(handle, &request.handle))
        {
            return Task::none();
        }
        let details = CopyKey::Failure(key.clone());
        match result {
            Ok(text) => {
                if runtime.failure_copy_plan(&key).ok().flatten().as_ref() != Some(&request.plan)
                    || !request.plan.is_current(&request.handle.snapshot())
                {
                    return runtime.tell_copy(details, Some(DETAILS_CHANGED.into()));
                }
                let (plan, handle) = (request.plan.clone(), request.handle.clone());
                let intent = request.intent.clone();
                intent.clone().write_text(
                    text,
                    move || plan.is_current(&handle.snapshot()),
                    move |text| {
                        Message::ChatUi(Action::FailureCopied(target, key, request, Ok(text)))
                    },
                    move |result| {
                        Message::ChatUi(Action::TextWritten(
                            intent.clone(),
                            target,
                            details.clone(),
                            result,
                        ))
                    },
                )
            }
            Err(error) => {
                let refusal = if runtime.failure_plan_still_shown(&key, &request.plan)
                    && request
                        .plan
                        .is_current_or_withdrawn(&request.handle.snapshot())
                {
                    const PREFIX: &str = "Original diagnostic unavailable: ";
                    if error.starts_with(PREFIX) {
                        error
                    } else {
                        format!("{PREFIX}{error}")
                    }
                } else {
                    DETAILS_CHANGED.into()
                };
                runtime.tell_copy(details, Some(refusal))
            }
        }
    }

    /// Copies the whole text of item `id`, or of its step `part`, from
    /// `source`.
    pub(super) fn start_message_copy(
        &mut self,
        target: Target,
        row: RowTarget,
        part: Option<CopyPart>,
        source: Option<chat::TextCopySource>,
    ) -> Task<Message> {
        let intent = Intent::begin();
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let key = CopyKey::Row(row.clone(), part.clone().unwrap_or(CopyPart::Text));
        let Some(source) = source.filter(|source| runtime.contains_copy_source(source)) else {
            return runtime.tell_copy(key, Some(UNAVAILABLE.into()));
        };
        let prefix = match &part {
            // By its source: a step's ID may also be a long message's
            // generated part ID.
            Some(part) => match item_with_source(&runtime.snapshot, &source)
                .and_then(|item| step_copy_prefix(part, &item.content))
            {
                Some(prefix) => prefix,
                None => return runtime.tell_copy(key, Some(UNAVAILABLE.into())),
            },
            None => String::new(),
        };
        let Some(handle) = runtime.reader().cloned() else {
            return runtime.tell_copy(
                key,
                Some("All of this text can be copied once this chat is back. Send a message to bring it back.".into()),
            );
        };
        let request = Request {
            intent,
            handle: handle.clone(),
            source: source.clone(),
            conversation_revision: runtime.snapshot.text_copy_sources.conversation_revision,
            part,
            prefix,
            retried: false,
        };
        request.read(target, row)
    }

    pub(super) fn finish_message_copy(
        &mut self,
        target: Target,
        row: RowTarget,
        request: Request,
        result: Result<String, String>,
    ) -> Task<Message> {
        if !request.intent.is_current() || self.workspace.focused() != Some(target.card) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime
            .reader()
            .filter(|handle| Arc::ptr_eq(handle, &request.handle))
        else {
            return Task::none();
        };
        // A publication may have reached the client before the next UI refresh.
        let current_snapshot = handle.snapshot();
        let scope_is_current = match &request.source.scope {
            chat::TextCopyScope::Conversation => runtime.selected_subagent.is_none(),
            chat::TextCopyScope::Subagent { id } => runtime.selected_subagent.as_ref() == Some(id),
        };
        if !scope_is_current {
            return Task::none();
        }
        // The text changed under the read, whether this client saw it first or
        // the store did. Read the item once more as it is now, rather than
        // dropping the copy without a word. A source the store refused, and
        // this client has nothing newer for, would only be refused again.
        let refused = result
            .as_ref()
            .is_err_and(|error| error == chat::TEXT_COPY_CHANGED);
        let key = CopyKey::Row(row.clone(), request.part.clone().unwrap_or(CopyPart::Text));
        if refused || !request.snapshot_is_current(&current_snapshot) {
            return match request.reread(&current_snapshot, &row.id) {
                Some(reread)
                    if !request.retried && !(refused && reread.source == request.source) =>
                {
                    reread.read(target, row)
                }
                Some(_) => runtime.tell_copy(key, Some(chat::TEXT_COPY_CHANGED.into())),
                // The step is still there to copy once the transcript is back.
                None if request.awaits_items(&current_snapshot) => {
                    runtime.tell_copy(key, Some(chat::TEXT_COPY_CHANGED.into()))
                }
                None => runtime.tell_copy(key, Some(UNAVAILABLE.into())),
            };
        }
        match result {
            Ok(text) => message_clipboard_write(target, row, request, text),
            Err(error) => runtime.tell_copy(key, Some(error)),
        }
    }
}

/// Checks the source when the task is polled and the copy order again when the
/// shell writes, then reports the outcome. A source that changed after the read
/// was accepted is read again as if the change had come first.
fn message_clipboard_write(
    target: Target,
    row: RowTarget,
    request: Request,
    text: String,
) -> Task<Message> {
    let mut read = Some((row, request, text));
    iced::Task::done(()).then(move |_| {
        let Some((row, request, text)) = read.take() else {
            return Task::none();
        };
        if !request.intent.is_current() {
            return Task::none();
        }
        if !request.snapshot_is_current(&request.handle.snapshot()) {
            return cosmic::task::message(Message::ChatUi(Action::MessageCopied(
                target,
                row,
                Box::new(request),
                Ok(text),
            )));
        }
        let text = match request.prefix.as_str() {
            "" => text,
            prefix if text.is_empty() => prefix.to_owned(),
            prefix => format!("{prefix}\n\n{text}"),
        };
        let intent = request.intent;
        let key = CopyKey::Row(row, request.part.unwrap_or(CopyPart::Text));
        write_told(intent, target, key, text)
    })
}

/// Writes `text` for `intent`, and says at the control `key` that it copied
/// once the clipboard has it.
pub(super) fn write_told(
    intent: Intent,
    target: Target,
    key: CopyKey,
    text: String,
) -> Task<Message> {
    intent.write_reported(text).map(move |result| {
        cosmic::Action::App(Message::ChatUi(Action::TextWritten(
            intent.clone(),
            target,
            key.clone(),
            result,
        )))
    })
}

/// Copies `text` for a person whose control can't itself show that it copied,
/// as in a menu that closes. Once the clipboard answers, a notice says
/// `copied`, or that it wasn't. It supersedes a chat copy still being read.
pub(in crate::app) fn copy_saying(text: String, copied: impl Into<String>) -> Task<Message> {
    let intent = Intent::begin();
    let copied = copied.into();
    intent.write_reported(text).map(move |result| {
        cosmic::Action::App(Message::ChatUi(Action::CopySaid(
            intent.clone(),
            copied.clone(),
            result,
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        answer_text_write, assert_chat_copy_task_has_no_effects, clipboard_text, copy_refusal,
        shows_copied,
    };
    use super::*;

    const CHILD: &str = "child";

    fn step(command: &str) -> Arc<chat::Item> {
        Arc::new(chat::Item {
            id: "step".into(),
            role: chat::Role::Assistant,
            content: ItemContent::Command {
                label: String::new(),
                command: command.into(),
                working_directory: String::new(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Running,
                exit_code: None,
                duration_ms: None,
                output: "excerpt".into(),
            },
            at: None,
            started_at: None,
        })
    }

    /// The source of the step at `revision`. The store keeps a conversation
    /// item's cache and token when it rewrites the item; a child item's
    /// rewrite gets a new cache.
    fn source(scope: &chat::TextCopyScope, revision: u64) -> chat::TextCopySource {
        token_source(scope, 7, revision)
    }

    fn token_source(
        scope: &chat::TextCopyScope,
        token: u64,
        revision: u64,
    ) -> chat::TextCopySource {
        chat::TextCopySource {
            cache: match scope {
                chat::TextCopyScope::Conversation => uuid::Uuid::from_u128(1),
                chat::TextCopyScope::Subagent { .. } => uuid::Uuid::new_v4(),
            },
            scope: scope.clone(),
            token,
            revision,
            bytes: 300 * 1024,
        }
    }

    /// Publishes `item` with `source` as the only item of `scope`, or none
    /// at all, as the store does when it rewrites or removes it.
    fn publish(
        handle: &ClientHandle,
        scope: &chat::TextCopyScope,
        item: Option<(Arc<chat::Item>, chat::TextCopySource)>,
    ) {
        let mut snapshot = (*handle.snapshot()).clone();
        let (items, sources) = item
            .map(|(item, source)| (vec![item], vec![Some(source)]))
            .unzip();
        let (items, sources) = (items.unwrap_or_default(), sources.unwrap_or_default());
        match scope {
            chat::TextCopyScope::Conversation => {
                snapshot.items = items;
                snapshot.text_copy_sources.conversation = sources;
                snapshot.text_copy_sources.conversation_revision += 1;
            }
            chat::TextCopyScope::Subagent { id } => {
                snapshot.subagents = vec![chat::Subagent {
                    id: id.clone(),
                    kind: "Scout".into(),
                    description: String::new(),
                    status: chat::ToolStatus::Running,
                    model: None,
                    waiting: false,
                    detail: String::new(),
                    background: true,
                    items,
                }];
                snapshot
                    .text_copy_sources
                    .children
                    .insert(id.clone(), sources);
            }
        }
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
    }

    /// A focused chat showing a running step in `scope`, and a request to
    /// copy that step with its command.
    fn copy_fixture(scope: chat::TextCopyScope) -> (Cagents, Target, Arc<ClientHandle>, Request) {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let (card, target, handle) = super::super::tests::history_fixture(&mut app);
        app.workspace.focus(card).unwrap();
        let source = source(&scope, 1);
        publish(&handle, &scope, Some((step("cargo build"), source.clone())));
        let runtime = app.chat_runtime_mut(target).unwrap();
        if let chat::TextCopyScope::Subagent { id } = &scope {
            runtime.selected_subagent = Some(id.clone());
        }
        runtime.refresh();
        let request =
            Request::for_test(handle.clone(), source).for_step(CopyPart::Text, "cargo build");
        // A read reaches no daemon here: it fails at once, and its completion
        // carries the request it read with.
        handle.disconnect_for_test();
        (app, target, handle, request)
    }

    /// The read `task` starts, which must be the only thing it does.
    fn read_by(task: Task<Message>, target: Target) -> Request {
        use iced::futures::StreamExt;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let mut effects = iced::runtime::task::into_stream(task).expect("a read");
                let effect = tokio::time::timeout(Duration::from_secs(1), effects.next())
                    .await
                    .expect("the read settles")
                    .expect("the read completes");
                let iced::runtime::Action::Output(cosmic::Action::App(Message::ChatUi(
                    Action::MessageCopied(read_target, id, request, _),
                ))) = effect
                else {
                    panic!("a changed copy reads again and writes nothing yet");
                };
                assert_eq!((read_target, id.id.as_str()), (target, "step"));
                assert!(effects.next().await.is_none());
                *request
            })
    }

    fn written(task: Task<Message>) -> Option<String> {
        use iced::futures::StreamExt;
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let mut effects = iced::runtime::task::into_stream(task)?;
                while let Some(effect) = effects.next().await {
                    if let Some(contents) = clipboard_text(effect) {
                        return Some(contents);
                    }
                }
                None
            })
    }

    fn scopes() -> [chat::TextCopyScope; 2] {
        [
            chat::TextCopyScope::Conversation,
            chat::TextCopyScope::Subagent { id: CHILD.into() },
        ]
    }

    #[test]
    fn a_copy_whose_text_changed_reads_the_step_again_as_it_is_now() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            // A child item the provider rewrites gets a new source, with a
            // new cache, so the step is found again by its ID.
            let rewritten = source(&scope, 2);
            publish(
                &handle,
                &scope,
                Some((step("cargo build --release"), rewritten.clone())),
            );
            let task = app.finish_message_copy(target, "step".into(), request, Ok("old".into()));
            let reread = read_by(task, target);
            assert_eq!(reread.source, rewritten, "{scope:?}");
            assert!(!shows_copied(app.chat_runtime_mut(target).unwrap()));
            assert!(app.chat_runtime_mut(target).unwrap().error.is_none());

            let task = app.finish_message_copy(target, "step".into(), reread, Ok("new".into()));
            assert_eq!(
                written(task).as_deref(),
                Some("cargo build --release\n\nnew"),
                "the clipboard holds the step as it is now: {scope:?}"
            );
        }
    }

    #[test]
    fn a_copy_whose_text_changes_again_while_it_reads_again_says_so() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            publish(
                &handle,
                &scope,
                Some((step("cargo build"), source(&scope, 2))),
            );
            let task = app.finish_message_copy(target, "step".into(), request, Ok("old".into()));
            let reread = read_by(task, target);
            publish(
                &handle,
                &scope,
                Some((step("cargo build"), source(&scope, 3))),
            );
            let task = app.finish_message_copy(target, "step".into(), reread, Ok("stale".into()));
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(copy_refusal(runtime), Some(chat::TEXT_COPY_CHANGED));
            assert!(!shows_copied(runtime));
            assert!(runtime.error.is_none(), "a copy is not the chat's failure");
        }
    }

    /// A copy that can't go through says why at its own control. It is the
    /// reader's action, so the conversation reports no error for it, and its
    /// outcome is never "Finished with error".
    #[test]
    fn a_refused_copy_says_why_at_its_control_not_as_the_conversation() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, _, request) = copy_fixture(scope.clone());
            let outcome = |app: &mut Cagents| {
                let runtime = app.chat_runtime_mut(target).unwrap();
                (
                    runtime.finished_outcome().label(),
                    runtime.conversation_status(false),
                )
            };
            let before = outcome(&mut app);
            let task = app.finish_message_copy(
                target,
                "step".into(),
                request,
                Err(chat::TEXT_COPY_CHANGED.to_owned()),
            );
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            // The turn keeps its own outcome, and the status its icon.
            assert_eq!(outcome(&mut app), before, "{scope:?}");
            let runtime = app.chat_runtime_mut(target).unwrap();
            // The step's own Copy says it, not its blocks'.
            assert!(matches!(
                runtime.copy_state("step", Some(&CopyPart::Text)),
                CopyState::Refused(refusal) if &*refusal == chat::TEXT_COPY_CHANGED
            ));
            assert!(runtime.copy_note_shown("step"));
            let state = runtime.copy_state("step", None);
            // The control names what happened, and says why beside itself.
            assert_eq!(state.label("Copy this message"), "Copy again");
            assert!(state.said::<Message>().is_some());
            assert!(matches!(
                runtime.copy_state("step", Some(&CopyPart::Output)),
                CopyState::Ready
            ));
            assert!(runtime.error.is_none(), "{scope:?}");
            assert_eq!(runtime.reported_errors().count(), 0, "{scope:?}");
        }
    }

    /// A block's Copy answers at that block: copying a step's output does not
    /// light the step's own Copy.
    #[test]
    fn a_copy_key_belongs_to_the_control_it_was_made_from() {
        let item = CopyKey::of("step".into(), Some(&CopyPart::Text));
        let output = CopyKey::of("step".into(), Some(&CopyPart::Output));
        assert_eq!(item, CopyKey::of("step".into(), None));
        assert!(item.is("step", None) && !item.is("step", Some(&CopyPart::Output)));
        assert!(output.is("step", Some(&CopyPart::Output)) && !output.is("step", None));
        assert!(!output.is("other", Some(&CopyPart::Output)));
        assert!(!CopyKey::Failure("step".into()).is("step", None));
    }

    /// The store can see the change before this client's snapshot does. Its
    /// refusal reads the step again once this client has the change, and
    /// says so at once while it has nothing newer to read.
    #[test]
    fn a_copy_the_store_refuses_as_changed_reads_again_only_from_a_newer_source() {
        let _context = isolated_context();
        for scope in scopes() {
            let changed = || Err(chat::TEXT_COPY_CHANGED.to_owned());
            let (mut app, target, _, request) = copy_fixture(scope.clone());
            let task = app.finish_message_copy(target, "step".into(), request, changed());
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            assert_eq!(
                copy_refusal(app.chat_runtime_mut(target).unwrap()),
                Some(chat::TEXT_COPY_CHANGED)
            );

            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            let rewritten = source(&scope, 2);
            publish(
                &handle,
                &scope,
                Some((step("cargo build"), rewritten.clone())),
            );
            let task = app.finish_message_copy(target, "step".into(), request, changed());
            let reread = read_by(task, target);
            assert_eq!(reread.source, rewritten, "{scope:?}");
            assert!(app.chat_runtime_mut(target).unwrap().error.is_none());

            // The store refuses the second read too: it says so, rather than
            // reading a third time.
            let task = app.finish_message_copy(target, "step".into(), reread, changed());
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            assert_eq!(
                copy_refusal(app.chat_runtime_mut(target).unwrap()),
                Some(chat::TEXT_COPY_CHANGED)
            );
        }
    }

    /// A step's copy starts with its command, found by its source even when
    /// an earlier row, such as a long message's part, has the step's ID.
    #[test]
    fn a_step_copy_takes_its_command_from_its_own_row_when_an_id_repeats() {
        let _context = isolated_context();
        let scope = chat::TextCopyScope::Conversation;
        let (mut app, target, handle, request) = copy_fixture(scope.clone());
        let text = Arc::new(chat::Item {
            content: ItemContent::Text {
                text: "a part of a long answer".into(),
                thinking: false,
                phase: chat::Phase::Final,
            },
            ..(*step("")).clone()
        });
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.items = vec![text, step("cargo build")];
        snapshot.text_copy_sources.conversation = vec![
            Some(token_source(&scope, 3, 1)),
            Some(request.source.clone()),
        ];
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        app.chat_runtime_mut(target).unwrap().refresh();
        let task = app.start_message_copy(
            target,
            "step".into(),
            Some(CopyPart::Text),
            Some(request.source.clone()),
        );
        let started = read_by(task, target);
        assert_eq!(started.source, request.source);
        assert_eq!(started.prefix, "cargo build");
    }

    /// A publication can be handled before a copy captured from the
    /// interface it replaced. Output appended in it leaves the copy valid.
    #[test]
    fn a_step_copy_starts_when_its_output_grew_before_the_copy_was_handled() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            let grown = chat::TextCopySource {
                bytes: request.source.bytes + 1024,
                ..request.source.clone()
            };
            publish(&handle, &scope, Some((step("cargo build"), grown)));
            app.chat_runtime_mut(target).unwrap().refresh();
            let task = app.start_message_copy(
                target,
                "step".into(),
                Some(CopyPart::Text),
                Some(request.source.clone()),
            );
            let started = read_by(task, target);
            assert_eq!(started.source, request.source, "{scope:?}");
            assert_eq!(started.prefix, "cargo build", "{scope:?}");
        }
    }

    /// A step copy captured before a rewrite it is handled after says its
    /// text is unavailable rather than doing nothing.
    #[test]
    fn a_step_copy_rewritten_before_the_copy_was_handled_says_it_is_unavailable() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            publish(
                &handle,
                &scope,
                Some((step("cargo build"), source(&scope, 2))),
            );
            app.chat_runtime_mut(target).unwrap().refresh();
            let task = app.start_message_copy(
                target,
                "step".into(),
                Some(CopyPart::Text),
                Some(request.source.clone()),
            );
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(copy_refusal(runtime), Some(UNAVAILABLE), "{scope:?}");
        }
    }

    /// A conversation item's ID can repeat in the window: a long message's
    /// parts get generated IDs, and a provider item may have one of them.
    /// Its reread follows its own source, not the first row with its ID.
    #[test]
    fn a_changed_conversation_copy_reads_its_own_item_again_when_an_id_repeats() {
        let _context = isolated_context();
        let scope = chat::TextCopyScope::Conversation;
        let (mut app, target, handle, request) = copy_fixture(scope.clone());
        let other = token_source(&scope, 3, 1);
        let rewritten = source(&scope, 2);
        let mut snapshot = (*handle.snapshot()).clone();
        snapshot.items = vec![step("cargo test"), step("cargo build --release")];
        snapshot.text_copy_sources.conversation = vec![Some(other), Some(rewritten.clone())];
        snapshot.text_copy_sources.conversation_revision += 1;
        snapshot.generation += 1;
        handle.publish_snapshot_for_test(snapshot);
        let task = app.finish_message_copy(target, "step".into(), request, Ok("old".into()));
        let reread = read_by(task, target);
        assert_eq!(reread.source, rewritten);
        assert_eq!(reread.prefix, "cargo build --release");
    }

    #[test]
    fn a_copy_whose_step_was_removed_says_its_text_is_unavailable() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            publish(&handle, &scope, None);
            let task = app.finish_message_copy(target, "step".into(), request, Ok("old".into()));
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(copy_refusal(runtime), Some(UNAVAILABLE));
            assert!(!shows_copied(runtime));
        }
    }

    /// A hidden chat drops its items and keeps their sources. A copy that
    /// ends before the transcript is read again asks to be made again.
    #[test]
    fn a_copy_whose_step_changed_while_its_chat_was_evicted_says_to_copy_again() {
        let _context = isolated_context();
        for scope in scopes() {
            let (mut app, target, handle, request) = copy_fixture(scope.clone());
            publish(
                &handle,
                &scope,
                Some((step("cargo build"), source(&scope, 2))),
            );
            let mut evicted = (*handle.snapshot()).clone();
            evicted.evict_transcript();
            evicted.generation += 1;
            handle.publish_snapshot_for_test(evicted);
            let task = app.finish_message_copy(
                target,
                "step".into(),
                request,
                Err(chat::TEXT_COPY_CHANGED.to_owned()),
            );
            assert_chat_copy_task_has_no_effects(task, &format!("{scope:?}"));
            let runtime = app.chat_runtime_mut(target).unwrap();
            assert_eq!(
                copy_refusal(runtime),
                Some(chat::TEXT_COPY_CHANGED),
                "{scope:?}"
            );
        }
    }

    /// What Git printed stays on the clipboard when a chat copy asked for
    /// before it finishes reading afterwards.
    #[test]
    fn copying_git_output_supersedes_a_chat_copy_still_being_read() {
        let _context = isolated_context();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let key = crate::app::tests::install_panel(&mut app);
        app.source_control_model_mut(&key)
            .unwrap()
            .set_error(Some(sidebar::MutationProblem {
                headline: "Couldn't push.".into(),
                cause: "rejected".into(),
                output: Some("everything Git printed".into()),
                behind: false,
            }));
        let reading = Intent::begin();
        let task = app.update(Message::Sidebar(SidebarAction::CopyGitOutput { key }));
        assert!(!reading.is_current());
        assert_eq!(written(task).as_deref(), Some("everything Git printed"));
    }

    fn last_notice(app: &Cagents) -> (NoticeSeverity, &str) {
        let notice = app
            .status
            .as_ref()
            .or_else(|| app.notices.entries.back().map(|entry| &entry.notice))
            .expect("the copy is answered");
        (notice.severity, notice.message.as_str())
    }

    /// A copy says that it worked only once the clipboard has it, and that it
    /// didn't otherwise. One that a newer copy superseded says nothing.
    #[test]
    fn a_copy_says_what_the_clipboard_answers() {
        use iced::runtime::clipboard::WriteError;
        let _context = isolated_context();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let task = copy_saying("/repo".into(), "Copied path");
        let unfocused = Err(WriteError::Unfocused);
        assert_eq!(answer_text_write(&mut app, task, unfocused), "/repo");
        assert_eq!(
            last_notice(&app),
            (
                NoticeSeverity::Error,
                "The text wasn't copied because this window lost focus first. Copy it again."
            )
        );
        let task = copy_saying("/repo".into(), "Copied path");
        assert_eq!(answer_text_write(&mut app, task, Ok(())), "/repo");
        assert_eq!(last_notice(&app), (NoticeSeverity::Success, "Copied path"));
        assert!(
            app.notices
                .entries
                .iter()
                .all(|entry| entry.notice.severity != NoticeSeverity::Error),
            "copying again withdraws the refusal"
        );

        let older = copy_saying("older".into(), "Copied older");
        let newer = copy_saying("newer".into(), "Copied newer");
        assert_eq!(written(older), None);
        assert_eq!(answer_text_write(&mut app, newer, Ok(())), "newer");
        assert_eq!(last_notice(&app).1, "Copied newer");
    }

    /// A row's menu closes as it copies, and a command's button looks the same
    /// afterwards.
    #[test]
    fn menus_and_plain_buttons_say_what_they_copied() {
        let _context = isolated_context();
        let mut app = crate::app::tests::context_inspector_test_app(false);
        crate::app::tests::install_panel(&mut app);
        let project = &app.sidebar_model.projects[0];
        let (project_id, row) = (project.id, project.worktrees[0].clone());
        let menu = |command| crate::app::project_ui::Action::Command {
            project_id,
            worktree_id: Some(row.id),
            command,
        };
        let path = row.path.display().to_string();
        let branch = row.branch.clone().unwrap();

        let task = app.handle_project_action(menu(sidebar::ProjectCommand::CopyPath));
        assert_eq!(answer_text_write(&mut app, task, Ok(())), path);
        assert_eq!(last_notice(&app).1, "Copied path");
        let task = app.handle_project_action(menu(sidebar::ProjectCommand::CopyBranch));
        assert_eq!(answer_text_write(&mut app, task, Ok(())), branch);
        assert_eq!(last_notice(&app).1, format!("Copied branch {branch}"));

        let command = crate::app::chrome_ui::Action::CopyCommand("cagents doctor".into());
        let task = app.update_chrome(command);
        assert_eq!(answer_text_write(&mut app, task, Ok(())), "cagents doctor");
        assert_eq!(last_notice(&app).1, "Copied command");
    }

    #[test]
    fn cross_surface_copy_invalidates_an_already_scheduled_chat_write() {
        use iced::futures::StreamExt;
        let _context = isolated_context();
        let task: Task<Message> = Intent::begin().write_text(
            "old logical message".into(),
            || true,
            |_| unreachable!("the source is current"),
            |_| unreachable!("a superseded copy is not written"),
        );
        let mut app = crate::app::tests::context_inspector_test_app(false);
        drop(app.update(Message::Repository(RepositoryAction::Clipboard {
            card: CardId::new(),
            op: repository_widget::ClipboardOp::Copy,
        })));
        let effects = iced::futures::executor::block_on(async {
            iced::runtime::task::into_stream(task)
                .unwrap()
                .collect::<Vec<_>>()
                .await
        });
        assert!(
            effects.is_empty(),
            "the gate must run when the clipboard task is polled"
        );
    }
}
